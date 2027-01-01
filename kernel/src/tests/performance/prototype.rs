//! Disposable local IPC for the performance fixture's single-threaded pairs.

use abi::channel::{CallRequest, FOREVER, MESSAGE_HANDLES, MessageInfo};
use abi::conditions::Conditions;
use abi::wait_set::SetEvent;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicU32, Ordering};
use handle_table::Access;
use object_arena::ObjectId;

use crate::ipc::{Payload, calls};
use crate::memory::FixtureSpace;
use crate::objects::wait::CallError;
use crate::scheduler::{self, Block, ThreadSet};
use crate::synchronization::{Lock, LockGuard, LockName};
use crate::{objects, process};

const MESSAGE_BYTES: u32 = 32;
const BYTES: usize = MESSAGE_BYTES as usize;
const READABLE: u64 = Conditions::READABLE.bits() as u64;
const CLOSED: u64 = Conditions::CLOSED.bits() as u64;
static PAIRS: [Pair; 4] = [const { Pair::new() }; 4];

struct Pair {
    ends: [End; 2],
    state: Lock<State>,
    set: Lock<Option<Registration>>,
    pins: AtomicU32,
}

struct End {
    published: AtomicU32,
    space_id: AtomicU32,
    process: Lock<Option<Identity>>,
    space: Lock<()>,
}

#[derive(Clone, Copy)]
struct Identity {
    caller: ObjectId,
    space: FixtureSpace,
    handle: Handle,
    label: u64,
}

struct State {
    closed: [bool; 2],
    waiters: [ThreadSet; 2],
    ids: Option<Box<[calls::Entries; 1]>>,
    request: Option<(Payload, u64)>,
    call: Option<Box<[calls::Call; 1]>>,
    reply: Option<u64>,
    watches: bool,
}

struct Registration {
    handle: u64,
    entry: u64,
    ready: u64,
    waiters: ThreadSet,
}

impl Pair {
    const fn new() -> Self {
        Self {
            ends: [const {
                End {
                    published: AtomicU32::new(0),
                    space_id: AtomicU32::new(0),
                    process: Lock::new(LockName::PrototypeProcess, None),
                    space: Lock::new(LockName::PrototypeSpace, ()),
                }
            }; 2],
            state: Lock::new(LockName::PrototypePair, State::new()),
            set: Lock::new(LockName::PrototypeSet, None),
            pins: AtomicU32::new(0),
        }
    }

    // Called while holding the pair lock by the publisher. The handler has
    // no backing pointer to withdraw because the fixture owns these records.
    fn publish_ready(&self, state: &State) {
        if state.watches
            && let Some(set) = self.set.lock().as_mut()
        {
            set.ready = state.server_ready();
            if set.ready != 0 {
                scheduler::wake(set.waiters);
            }
        }
    }
}

impl State {
    const fn new() -> Self {
        Self {
            closed: [false; 2],
            waiters: [ThreadSet::EMPTY; 2],
            ids: None,
            request: None,
            call: None,
            reply: None,
            watches: false,
        }
    }

    fn server_ready(&self) -> u64 {
        (u64::from(self.request.is_some()) * READABLE) | (u64::from(self.closed[0]) * CLOSED)
    }
}

fn pair(index: usize) -> &'static Pair {
    PAIRS.get(index).expect("prototype pair index")
}

/// The fixture publishes both identities before starting either process.
pub(super) fn publish(index: usize, owners: [Handle; 2], mode: u8) {
    let pair = pair(index);
    pair.state.lock().watches = mode == b'w';
    for (end, owner) in pair.ends.iter().zip(owners) {
        let (id, space, identity) = objects::with_objects(|arena, kernel| {
            let access = Access::new(ObjectKind::Process, Rights::READ);
            let id = kernel.get(owner, access).expect("prototype process");
            let space = process::address_space_id(arena, id).expect("prototype space");
            let root = process::address_space(arena, id)
                .expect("prototype space")
                .root();
            let label = arena
                .get(id)
                .expect("prototype process")
                .as_process()
                .expect("prototype process")
                .label;
            let handle = process::with_handles_taken(arena, id, |_, handles| {
                let access = Access::new(ObjectKind::Channel, Rights::READ | Rights::WRITE);
                (0..8)
                    .map(|slot| Handle::new(slot, 1))
                    .find(|&handle| handles.get(handle, access).is_ok())
                    .ok_or(AxiomError::InvalidHandle)
            })
            .expect("prototype endpoint");
            (
                id,
                space,
                Identity {
                    caller: id,
                    space: FixtureSpace::new(root).expect("fixture page tables"),
                    handle,
                    label,
                },
            )
        });
        *end.process.lock() = Some(identity);
        end.space_id.store(space.to_raw(), Ordering::Relaxed);
        end.published.store(id.to_raw(), Ordering::Release);
    }
}

pub(super) fn withdraw(index: usize) {
    let pair = pair(index);
    for end in &pair.ends {
        end.published.store(0, Ordering::Release);
        end.space_id.store(0, Ordering::Relaxed);
        *end.process.lock() = None;
    }
    assert_eq!(pair.pins.load(Ordering::Acquire), 0);
    *pair.set.lock() = None;
    let previous = core::mem::replace(&mut *pair.state.lock(), State::new());
    assert!(previous.call.is_none() && previous.request.is_none());
}

struct Owner {
    pair: &'static Pair,
    end: &'static End,
    side: usize,
}

fn owner(caller: ObjectId) -> Option<Owner> {
    PAIRS.iter().find_map(|pair| {
        pair.ends.iter().enumerate().find_map(|(side, end)| {
            (end.published.load(Ordering::Acquire) == caller.to_raw()).then_some(Owner {
                pair,
                end,
                side,
            })
        })
    })
}

pub(crate) enum HandleChange {
    Close,
    Duplicate,
}

pub(crate) struct HandleTurn {
    _pair: Option<LockGuard<'static, State>>,
    _process: LockGuard<'static, Option<Identity>>,
}

/// Acquired inside OBJECTS by the original handle operations.
pub(crate) fn handle_change(
    caller: ObjectId,
    handle: Handle,
    change: HandleChange,
) -> Option<HandleTurn> {
    let owner = owner(caller)?;
    let process = owner.end.process.lock();
    let pair = if matches!(change, HandleChange::Close) {
        let closing_endpoint = process.is_some_and(|identity| identity.handle == handle);
        if closing_endpoint {
            let mut pair = owner.pair.state.lock();
            *pair.closed.get_mut(owner.side).expect("prototype side") = true;
            owner.pair.publish_ready(&pair);
            scheduler::wake(*pair.waiters.get(1 - owner.side).expect("prototype peer"));
            Some(pair)
        } else if owner.side == 1 {
            let mut pair = owner.pair.state.lock();
            let mut set = owner.pair.set.lock();
            if set
                .as_ref()
                .is_some_and(|set| set.handle == u64::from(handle.to_raw()))
            {
                *set = None;
                pair.watches = false;
            }
            drop(set);
            Some(pair)
        } else {
            None
        }
    } else {
        None
    };
    Some(HandleTurn {
        _pair: pair,
        _process: process,
    })
}

pub(crate) struct CopyTurn {
    _space: LockGuard<'static, ()>,
    _process: LockGuard<'static, Option<Identity>>,
}

/// Acquired inside OBJECTS by copies and mapping setup for the calling process.
pub(crate) fn process_space(caller: ObjectId) -> Option<CopyTurn> {
    let owner = owner(caller)?;
    let process = owner.end.process.lock();
    let space = owner.end.space.lock();
    Some(CopyTurn {
        _space: space,
        _process: process,
    })
}

/// Acquired inside OBJECTS by a mapping pass after its initiator may have parked.
pub(crate) fn space_change(id: ObjectId) -> Option<LockGuard<'static, ()>> {
    PAIRS
        .iter()
        .flat_map(|pair| &pair.ends)
        .find(|end| {
            end.published.load(Ordering::Acquire) != 0
                && end.space_id.load(Ordering::Relaxed) == id.to_raw()
        })
        .map(|end| end.space.lock())
}

/// The ordinary setup adds a real set entry before the local path mirrors it.
pub(crate) fn attach_set(caller: ObjectId, handle: u64, entry: u64) {
    let Some(owner) = owner(caller) else {
        return;
    };
    let _process = owner.end.process.lock();
    let state = owner.pair.state.lock();
    if state.watches {
        assert_eq!(owner.side, 1, "the mixed server owns the wait set");
        let old = owner.pair.set.lock().replace(Registration {
            handle,
            entry,
            ready: state.server_ready(),
            waiters: ThreadSet::EMPTY,
        });
        assert!(old.is_none(), "the fixture registers one entry");
    }
}

struct Pin(&'static AtomicU32);

impl Drop for Pin {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn dispatch(
    caller: ObjectId,
    number: u64,
    args: [u64; 6],
) -> Option<Result<u64, CallError>> {
    let [handle, first, ..] = args;
    if !matches!(
        number,
        syscall::CHANNEL_CALL
            | syscall::CHANNEL_SEND
            | syscall::CHANNEL_RECEIVE
            | syscall::WAIT_SET_WAIT
    ) && !(number == syscall::OBJECT_WAIT && first == (READABLE | CLOSED))
    {
        return None;
    }

    let owner = owner(caller)?;
    let identity = (*owner.end.process.lock())?;
    if number == syscall::WAIT_SET_WAIT {
        if !owner
            .pair
            .set
            .lock()
            .as_ref()
            .is_some_and(|set| set.handle == handle)
        {
            return None;
        }
    } else if handle != u64::from(identity.handle.to_raw()) {
        return None;
    }

    owner.pair.pins.fetch_add(1, Ordering::AcqRel);
    let _pin = Pin(&owner.pair.pins);
    Some(match number {
        syscall::CHANNEL_CALL => owner.call(identity, args),
        syscall::CHANNEL_SEND => owner.send(identity, args),
        syscall::CHANNEL_RECEIVE => owner.receive(identity, args),
        syscall::WAIT_SET_WAIT => owner.wait_set(identity, args),
        syscall::OBJECT_WAIT => owner.wait(WaitMode::Event, |pair| {
            let peer_closed = *pair.closed.get(1 - owner.side).expect("prototype peer");
            let ready =
                (u64::from(pair.request.is_some()) * READABLE) | (u64::from(peer_closed) * CLOSED);
            (ready != 0).then_some(Ok(ready))
        }),
        _ => unreachable!(),
    })
}

enum WaitMode {
    Event,
    Copy,
}

enum Direction {
    Read,
    Write,
}

impl Owner {
    fn wait_set(&self, identity: Identity, args: [u64; 6]) -> Result<u64, CallError> {
        let [handle, pointer, count, deadline, ..] = args;
        assert_eq!((self.side, count, deadline), (1, 1, FOREVER));

        loop {
            {
                let _process = self.end.process.lock();
                let _space = self.end.space.lock();
                let pair = self.pair.state.lock();
                let mut set = self.pair.set.lock();
                let set = set.as_mut().expect("prototype wait set");
                assert_eq!(set.handle, handle);
                assert!(!scheduler::is_marked(), "prototype process stopped");

                scheduler::clear_wake();
                set.waiters = ThreadSet::EMPTY;
                if set.ready != 0 {
                    let ready = pair.server_ready();
                    assert_eq!(ready, set.ready, "wait set publication and recheck");
                    let event = SetEvent {
                        key: 1,
                        entry: set.entry,
                        conditions: u32::try_from(ready).expect("conditions"),
                        ..SetEvent::default()
                    };
                    write(identity.space, pointer, &event.encode());
                    return Ok(1);
                }
                set.waiters = ThreadSet::only(scheduler::current_slot());
            }
            scheduler::park(Block::Message { deadline: FOREVER });
        }
    }

    fn wait<T>(
        &self,
        mode: WaitMode,
        mut round: impl FnMut(&mut State) -> Option<Result<T, CallError>>,
    ) -> Result<T, CallError> {
        loop {
            {
                let _process = self.end.process.lock();
                let _space = matches!(mode, WaitMode::Copy).then(|| self.end.space.lock());
                let mut pair = self.pair.state.lock();
                assert!(!scheduler::is_marked(), "prototype process stopped");
                scheduler::clear_wake();
                *pair.waiters.get_mut(self.side).expect("prototype side") = ThreadSet::EMPTY;
                if let Some(value) = round(&mut pair) {
                    return value;
                }
                *pair.waiters.get_mut(self.side).expect("prototype side") =
                    ThreadSet::only(scheduler::current_slot());
            }
            scheduler::park(Block::Message { deadline: FOREVER });
        }
    }

    fn call(&self, identity: Identity, args: [u64; 6]) -> Result<u64, CallError> {
        let [_, pointer, deadline, ..] = args;
        assert_eq!((self.side, deadline), (0, FOREVER));
        let shape = {
            let _process = self.end.process.lock();
            let _space = self.end.space.lock();
            let mut raw = [0; CallRequest::SIZE];
            read(identity.space, pointer, &mut raw);
            CallRequest::decode(&raw)
        };
        assert_eq!(
            (
                shape.flags,
                shape.reserved,
                shape.request_count,
                shape.reply_count
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(shape.request_length, MESSAGE_BYTES);
        assert_eq!(shape.reply_capacity, MESSAGE_BYTES);

        {
            let _process = self.end.process.lock();
            let _space = self.end.space.lock();
            let mut pair = self.pair.state.lock();
            assert!(!scheduler::is_marked(), "prototype process stopped");
            if pair.closed[1] {
                return Err(AxiomError::PeerClosed.into());
            }
            check(identity.space, (shape.reply_bytes, BYTES), Direction::Write);
            check(
                identity.space,
                (shape.info, MessageInfo::SIZE),
                Direction::Write,
            );
            let mut request = Payload::allocate(BYTES)?;
            read(identity.space, shape.request_bytes, request.as_mut_slice());
            let (prefix, _) = request
                .as_mut_slice()
                .split_first_chunk_mut::<2>()
                .expect("32-byte request");
            let mut active = calls::allocate_one(calls::Call {
                caller: identity.caller,
                handle: identity.handle,
                end: identity.caller,
                peer: identity.caller,
                id: 0,
                deadline,
                original: *prefix,
                payload: Payload::allocate(BYTES)?,
                capacity: 0,
                slots: [None; MESSAGE_HANDLES],
                phase: calls::Phase::Waiting,
            })?;
            if pair.ids.is_none() {
                pair.ids = Some(calls::Entries::allocate()?);
            }
            let [call] = active.as_mut();
            let [ids] = pair.ids.as_deref_mut().expect("call table");
            call.id = ids.register(scheduler::current_thread());
            *prefix = call.id.to_le_bytes();
            assert!(pair.call.replace(active).is_none());
            assert!(pair.request.replace((request, identity.label)).is_none());
            self.pair.publish_ready(&pair);
            scheduler::wake(pair.waiters[1]);
        }

        let finished = self.wait(WaitMode::Copy, |pair| {
            let label = pair.reply.take()?;
            let active = pair.call.take().expect("prototype call");
            let [call] = active.as_ref();
            write(identity.space, shape.reply_bytes, call.payload.as_slice());
            write_info(identity.space, shape.info, label);
            let [ids] = pair.ids.as_deref_mut().expect("call table");
            ids.remove(call.id);
            Some(Ok(active))
        })?;
        drop(finished);
        Ok(0)
    }

    fn send(&self, identity: Identity, args: [u64; 6]) -> Result<u64, CallError> {
        let [_, pointer, size, _, handles, _] = args;
        assert_eq!((self.side, size, handles), (1, u64::from(MESSAGE_BYTES), 0));
        let _process = self.end.process.lock();
        let _space = self.end.space.lock();
        let mut pair = self.pair.state.lock();
        assert!(!scheduler::is_marked(), "prototype process stopped");
        let mut bytes = [0; BYTES];
        read(identity.space, pointer, &mut bytes);
        let (prefix, _) = bytes.split_first_chunk_mut::<2>().expect("32-byte reply");
        let tag = u16::from_le_bytes(*prefix);
        assert!(
            pair.ids
                .as_deref()
                .and_then(|[ids]| ids.thread(tag))
                .is_some()
        );
        let [call] = pair.call.as_deref_mut().expect("prototype call");
        assert_eq!(tag, call.id);
        *prefix = call.original;
        call.payload.as_mut_slice().copy_from_slice(&bytes);
        assert!(pair.reply.replace(identity.label).is_none());
        scheduler::wake(pair.waiters[0]);
        Ok(0)
    }

    fn receive(&self, identity: Identity, args: [u64; 6]) -> Result<u64, CallError> {
        let [_, pointer, size, _, handles, info] = args;
        assert_eq!((self.side, size, handles), (1, u64::from(MESSAGE_BYTES), 0));
        let request = self.wait(WaitMode::Copy, |pair| {
            let (request, label) = pair.request.take()?;
            self.pair.publish_ready(pair);
            write(identity.space, pointer, request.as_slice());
            write_info(identity.space, info, label);
            Some(Ok(request))
        })?;
        drop(request);
        Ok(0)
    }
}

fn check(space: FixtureSpace, (mut virt, length): (u64, usize), direction: Direction) {
    let end = virt.checked_add(length as u64).expect("prototype range");
    while virt < end {
        // SAFETY: the calling round holds this space's lock. The fixture runs
        // one thread per process and keeps the address space until it exits.
        let leaf = unsafe { space.leaf(virt) }.expect("prototype page");
        assert!(
            leaf.is_present
                && !leaf.has_registers
                && (matches!(direction, Direction::Read) || leaf.access.writable)
        );
        virt = (virt & !(user::PAGE_SIZE - 1)) + user::PAGE_SIZE;
    }
}

fn read(space: FixtureSpace, virt: u64, bytes: &mut [u8]) {
    check(space, (virt, bytes.len()), Direction::Read);
    // SAFETY: the space lock stays held from validation through the copy.
    unsafe { space.read(virt, bytes) }.expect("prototype read");
}

fn write(space: FixtureSpace, virt: u64, bytes: &[u8]) {
    check(space, (virt, bytes.len()), Direction::Write);
    // SAFETY: the space lock stays held from validation through the copy.
    unsafe { space.write(virt, bytes) }.expect("prototype write");
}

fn write_info(space: FixtureSpace, virt: u64, label: u64) {
    let info = MessageInfo {
        byte_count: MESSAGE_BYTES,
        sender_label: label,
        ..MessageInfo::default()
    };
    write(space, virt, &info.encode());
}
