//! Endpoint reply IDs and the resources owned by a calling thread.

use abi::channel::{FOREVER, MESSAGE_HANDLES};
use abi::{AxiomError, Handle, Rights};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use object_arena::ObjectId;

use super::pair::{Control, Pair, Side};
use super::{LockedEnd, PairOwner, Transfer, count_endpoints, endpoint_mut};
use crate::objects::jobs::{IpcCharge, IpcRecord};
use crate::objects::{HandleRef, HandleState, ObjectArena, ProcessLocal};
use crate::process;
use crate::scheduler::{self, WaitList, clock};
use crate::synchronization::LockGuard;

/// Allocates one value and keeps a thin pointer to it.
pub(crate) fn allocate_one<T>(value: T) -> Result<Box<[T; 1]>, AxiomError> {
    Ok(Box::write(crate::memory::heap::allocate_uninit()?, [value]))
}

pub(crate) const MAX_CALLS: usize = 16;
pub(crate) const FIRST_ID: u16 = 0x8000;

#[derive(Clone, Copy)]
struct Entry {
    id: u16,
    thread: Option<ObjectId>,
}

pub(crate) struct Entries {
    next: u16,
    occupied: [Option<Entry>; MAX_CALLS],
}

impl Entries {
    pub(crate) fn allocate(charge: IpcCharge) -> Result<IpcRecord<Self>, AxiomError> {
        IpcRecord::allocate(
            Self {
                next: FIRST_ID,
                occupied: [None; MAX_CALLS],
            },
            charge,
        )
    }

    pub(crate) fn is_full(&self) -> bool {
        self.occupied.iter().all(Option::is_some)
    }

    pub(crate) fn register(&mut self, thread: ObjectId) -> u16 {
        // A free entry means at most 15 IDs can be skipped.
        let id = loop {
            let id = self.next;
            self.next = self.next.wrapping_add(1) | FIRST_ID;
            if self.occupied.iter().flatten().all(|entry| entry.id != id) {
                break id;
            }
        };
        let Some(slot) = self.occupied.iter_mut().find(|slot| slot.is_none()) else {
            panic!("validated call entry did not fit");
        };
        *slot = Some(Entry {
            id,
            thread: Some(thread),
        });
        id
    }

    pub(crate) fn thread(&self, id: u16) -> Option<ObjectId> {
        self.occupied
            .iter()
            .flatten()
            .find(|entry| entry.id == id)?
            .thread
    }

    pub(crate) fn remove(&mut self, id: u16) {
        if let Some(slot) = self
            .occupied
            .iter_mut()
            .find(|slot| slot.is_some_and(|entry| entry.id == id))
        {
            *slot = None;
        }
    }

    fn abandon(&mut self, id: u16, thread: ObjectId) {
        if let Some(entry) = self
            .occupied
            .iter_mut()
            .flatten()
            .find(|entry| entry.id == id && entry.thread == Some(thread))
        {
            entry.thread = None;
        }
    }

    #[cfg(any(feature = "test-msg-call", feature = "test-stop"))]
    pub(crate) fn count(&self) -> usize {
        self.occupied.iter().flatten().count()
    }

    #[cfg(feature = "test-msg-call")]
    pub(crate) fn set_next(&mut self, next: u16) {
        assert!(next >= FIRST_ID);
        self.next = next;
    }
}

pub(crate) enum Phase {
    Waiting,
    Arrived(Reply),
    Failed,
    Delivered,
}

pub(crate) struct Reply {
    pub len: usize,
    pub count: usize,
    pub label: u64,
    pub transfers: [Transfer; MESSAGE_HANDLES],
}

impl Reply {
    pub(crate) fn handles(&self) -> &[Transfer] {
        let Some(handles) = self.transfers.get(..self.count) else {
            panic!("reply exceeds the handle limit");
        };
        handles
    }
}

/// The thread owns this object after the request commits. Its endpoint
/// reference keeps the cycle counts valid if its handle is closed or moved.
pub(crate) struct Call {
    /// Set under the pair when the exact handle leaves the caller's table.
    pub revoked: bool,
    pub end: ObjectId,
    pub peer: ObjectId,
    pub deadline: u64,
    pub id: u16,
    pub original: [u8; 2],
    pub payload: Vec<u8>,
    pub capacity: usize,
    pub phase: Phase,
}

impl Call {
    pub(crate) fn expired(&self) -> bool {
        self.expired_at(clock::ticks())
    }

    pub(crate) fn expired_at(&self, now: u64) -> bool {
        self.deadline != FOREVER && now >= self.deadline
    }

    pub(crate) fn references(&self) -> impl Iterator<Item = HandleRef> {
        let handles = match &self.phase {
            Phase::Arrived(reply) => reply.handles(),
            Phase::Waiting | Phase::Failed | Phase::Delivered => &[],
        };
        core::iter::once(HandleRef::new(self.end, Rights::NONE))
            .chain(handles.iter().map(|transfer| transfer.queued_reference()))
    }
}

/// A thread keeps the allocation for cleanup. The pair protects its live state.
#[repr(transparent)]
pub(crate) struct Active(IpcRecord<Backing>);

pub(crate) struct Backing {
    control: Control,
    side: Side,
    handle: Handle,
    pub call: Call,
}

impl Backing {
    pub(crate) fn allocate(
        end: &PairOwner,
        (handle, call): (Handle, Call),
        charge: IpcCharge,
    ) -> Result<IpcRecord<Self>, AxiomError> {
        IpcRecord::allocate(
            Self {
                control: Arc::clone(&end.control),
                side: end.side,
                handle,
                call,
            },
            charge,
        )
    }
}

pub(crate) struct Guard<'a, Record> {
    pair: LockGuard<'a, Pair>,
    side: Side,
    record: Record,
}

impl<Record: Deref<Target = Call>> Guard<'_, Record> {
    pub(crate) fn peer_open(&self) -> bool {
        self.pair.end(self.side.other()).is_open()
    }

    pub(crate) fn peer_waiters(&mut self) -> &mut WaitList {
        self.pair
            .end_mut(self.side.other())
            .waiters(super::Interest::CallPeer)
    }
}

impl<Record: Deref<Target = Call>> Deref for Guard<'_, Record> {
    type Target = Call;

    fn deref(&self) -> &Call {
        &self.record
    }
}

impl<Record: DerefMut<Target = Call>> DerefMut for Guard<'_, Record> {
    fn deref_mut(&mut self) -> &mut Call {
        &mut self.record
    }
}

impl Guard<'_, &mut Call> {
    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn ticket(&self) -> u64 {
        self.pair.ticket
    }

    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn check_commit(&self, ticket: u64) {
        assert_eq!(
            self.ticket(),
            ticket,
            "reply delivery released Pair before commit"
        );
    }

    pub(crate) fn deliver(&mut self) -> Reply {
        let Phase::Arrived(reply) = core::mem::replace(&mut self.record.phase, Phase::Delivered)
        else {
            panic!("delivered reply disappeared");
        };
        super::remove_holds(
            &mut self.pair.end_mut(self.side).carries,
            count_endpoints(reply.handles()),
        );
        reply
    }
}

impl Active {
    fn lock(&self) -> Guard<'_, &Call> {
        let [record] = self.0.as_ref();
        Guard {
            pair: record.control.lock(),
            side: record.side,
            record: &record.call,
        }
    }

    pub(crate) fn lock_mut(&mut self) -> Guard<'_, &mut Call> {
        let [record] = self.0.as_mut();
        Guard {
            pair: record.control.lock(),
            side: record.side,
            record: &mut record.call,
        }
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn usage(&self) -> (usize, usize) {
        let call = self.lock();
        (size_of::<Backing>(), call.payload.capacity())
    }
}

pub(crate) fn publish(
    arena: &mut ObjectArena,
    (thread, pair): (ObjectId, &mut LockedEnd<'_>),
    (mut record, entries): (IpcRecord<Backing>, Option<IpcRecord<Entries>>),
) -> u16 {
    let [stored] = record.as_mut();
    debug_assert!(
        core::ptr::eq(Arc::as_ptr(&stored.control), pair.control) && stored.side == pair.side
    );
    let ids = &mut pair.here_mut().calls;
    if let Some(entries) = entries {
        assert!(ids.is_none(), "endpoint already has call IDs");
        *ids = Some(entries);
    }
    let Some(ids) = ids else {
        panic!("validated call IDs disappeared");
    };
    let [ids] = ids.as_mut();
    let id = ids.register(thread);
    stored.call.id = id;

    let Ok(thread) = process::thread_mut(arena, thread) else {
        panic!("committing call lost its thread");
    };
    assert!(thread.reply.is_none(), "thread already owns a reply");
    thread.reply = Some(Active(record));
    id
}

pub(crate) fn reply_mut_in<'a>(
    arena: &'a mut ObjectArena,
    thread: ObjectId,
    pair: &'a LockedEnd<'_>,
) -> &'a mut Call {
    let active = process::thread_mut(arena, thread)
        .ok()
        .and_then(|thread| thread.reply.as_mut())
        .unwrap_or_else(|| panic!("reply route lost its call"));
    let [stored] = active.0.as_mut();
    assert_reply_pair(stored, pair);
    &mut stored.call
}

fn assert_reply_pair(stored: &Backing, pair: &LockedEnd<'_>) {
    debug_assert!(
        core::ptr::eq(Arc::as_ptr(&stored.control), pair.control)
            && stored.side == pair.side.other()
    );
}

pub(crate) fn receive(
    arena: &mut ObjectArena,
    pair: &mut LockedEnd<'_>,
    (id, recipient): (u16, Option<(ObjectId, Phase)>),
) {
    if let Some((thread, phase)) = recipient {
        reply_mut_in(arena, thread, pair).phase = phase;
    }
    let Some([entries]) = pair.peer_mut().calls.as_deref_mut() else {
        panic!("classified reply lost its call table");
    };
    entries.remove(id);
}

/// Revokes the binding of every call on the removed handle while OBJECTS
/// still protects the caller's table and the calls of its threads.
pub(crate) fn revoke(
    arena: &mut ObjectArena,
    pair: &LockedEnd<'_>,
    (local, handle): (&ProcessLocal, Handle),
) {
    for &thread in local.threads.iter().flatten() {
        if let Ok(thread) = process::thread_mut(arena, thread)
            && let Some(active) = &mut thread.reply
        {
            let [stored] = active.0.as_mut();
            if stored.handle == handle {
                debug_assert!(
                    core::ptr::eq(Arc::as_ptr(&stored.control), pair.control)
                        && stored.side == pair.side
                );
                stored.call.revoked = true;
            }
        }
    }
}

pub(crate) fn get(arena: &ObjectArena, thread: ObjectId) -> Guard<'_, &Call> {
    let Some(call) = arena
        .get(thread)
        .ok()
        .and_then(|object| object.as_thread().ok())
        .and_then(|thread| thread.reply.as_ref())
    else {
        panic!("thread lost its committed call");
    };
    call.lock()
}

pub(crate) fn get_mut(arena: &mut ObjectArena, thread: ObjectId) -> Guard<'_, &mut Call> {
    let Some(call) = arena
        .get_mut(thread)
        .ok()
        .and_then(|object| object.as_thread_mut().ok())
        .and_then(|thread| thread.reply.as_mut())
    else {
        panic!("thread lost its committed call");
    };
    call.lock_mut()
}

/// Takes the call from its thread, whether it has a reply or not. A reply that
/// comes later finds an abandoned entry. The returned owner frees the payload,
/// and gives the references to release, after the hold of `OBJECTS`. The endpoints in a
/// reply count as queued until then.
pub(crate) fn take(
    arena: &mut ObjectArena,
    thread_id: ObjectId,
    state: &mut HandleState,
) -> Option<IpcRecord<Backing>> {
    let slots = state.local.reply_slots(thread_id).take()?;
    let thread = arena.get_mut(thread_id).ok()?.as_thread_mut().ok()?;
    let active = thread.reply.as_ref()?;
    {
        let [stored] = active.0.as_ref();
        let mut pair = stored.control.lock();
        let call = &stored.call;
        match &call.phase {
            Phase::Waiting => {
                if let Some(entries) = &mut pair.end_mut(stored.side).calls {
                    let [entries] = entries.as_mut();
                    entries.abandon(call.id, thread_id);
                }
            }
            Phase::Arrived(reply) => {
                let count = count_endpoints(reply.handles());
                if count != 0 {
                    super::remove_holds(&mut pair.end_mut(stored.side).carries, count);
                }
            }
            Phase::Failed | Phase::Delivered => {}
        }
    }
    let Active(record) = thread.reply.take()?;

    for token in slots.into_iter().flatten() {
        state.handles.cancel_reserved(token);
    }
    Some(record)
}

/// The endpoints in a reply that is delivered are in the table of the caller now.
pub(crate) fn leave_reply(arena: &mut ObjectArena, reply: &Reply) {
    for transfer in reply.handles() {
        if let Some(carried) = endpoint_mut(arena, transfer.id) {
            carried.leave_queue();
        }
    }
}

#[cfg(feature = "test-msg-call")]
pub(crate) fn replace_test_handle(
    arena: &mut ObjectArena,
    (thread, handle): (ObjectId, Handle),
    pair: &LockedEnd<'_>,
) {
    let active = process::thread_mut(arena, thread)
        .ok()
        .and_then(|thread| thread.reply.as_mut())
        .unwrap_or_else(|| panic!("the fixture needs a committed call"));
    let [record] = active.0.as_mut();
    assert!(core::ptr::eq(Arc::as_ptr(&record.control), pair.control));
    assert!(record.side == pair.side);
    record.handle = handle;
}

pub(crate) fn wake(arena: &ObjectArena, thread: ObjectId) {
    let Some(thread) = arena
        .get(thread)
        .ok()
        .and_then(|object| object.as_thread().ok())
    else {
        panic!("committed reply lost its thread");
    };
    scheduler::wake_place(thread.place);
}

#[cfg(feature = "test-msg-call")]
static ARRIVAL_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(FOREVER);

#[cfg(feature = "test-msg-call")]
pub(crate) fn next_arrival_at(tick: u64) {
    ARRIVAL_TICK.store(tick, core::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn arrival_ticks() -> u64 {
    #[cfg(feature = "test-msg-call")]
    {
        let tick = ARRIVAL_TICK.swap(FOREVER, core::sync::atomic::Ordering::Relaxed);
        if tick != FOREVER {
            return tick;
        }
    }
    clock::ticks()
}
