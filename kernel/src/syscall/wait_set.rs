//! Wait sets: one wait for many objects and timers (ADR 0061, W2 to W4). They are
//! provisional.
//!
//! An add and a change look at the conditions in the hold in which they arm the
//! entry, and a wait looks again in the hold in which it reports. In between, the
//! ready list says where something has happened.
//!
//! A thread parks at the latest until the first timer of the set, and moves the
//! timers that are due to the ready list itself. The interrupt handler knows no timer. It
//! knows no set either: each round asks which sources of the set have counted a message.

use abi::clock::{tick_of_deadline, tick_start};
use abi::conditions::Conditions;
use abi::wait_set::{MAX_CAPACITY, MAX_EVENTS, OBJECT_ENTRIES, ONCE, SetEntry, SetEvent, TIMER};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;
use wait_set::{Found, News, Scan, Source, Store, Timer, Watch};

use super::user_memory::{Read, Record, Round, Stop, UserBuffer, Write, complete, copy_in};
use super::{user_handle, with_own_handles};
use crate::devices::net::POLL_TICKS;
use crate::objects::conditions::{holding, needed, watches};
use crate::objects::interrupt_entries;
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::wait_set::{self as sets, Sets};
use crate::objects::{Object, ObjectArena, ProcessHandles, arena_error};
use crate::scheduler::{self, Block, clock};

const CHANGE: Access = Access::new(ObjectKind::WaitSet, Rights::WRITE);
const WAIT: Access = Access::new(ObjectKind::WaitSet, Rights::READ);

/// `wait_set_create(capacity, flags)`: a handle to a new set.
pub(super) fn create(caller: ObjectId, capacity: u64, flags: u64) -> Result<u64, AxiomError> {
    let capacity = u16::try_from(capacity)
        .ok()
        .filter(|capacity| (1..=MAX_CAPACITY).contains(capacity) && flags == 0)
        .ok_or(AxiomError::InvalidArgument)?;

    with_own_handles(caller, |arena, handles| {
        let set = sets::create(arena, handles, (caller, capacity))?;
        Ok(set.to_raw().into())
    })
}

/// `wait_set_add(set, pointer)`: the number of the new entry.
pub(super) fn add(caller: ObjectId, set: u64, pointer: u64) -> Result<u64, CallError> {
    let set = user_handle(set)?;
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::peer_before_objects();
    let request = Request::read(caller, set, pointer)?;

    let entry = with_own_handles(caller, |arena, handles| {
        let set = handles.get(set, CHANGE)?;
        let entry = match request {
            Request::Timer(timer) => wait_set::add_timer(&mut Sets(arena), set, timer),
            Request::Object(request) => {
                let armed = request.resolve(arena, (handles, Arming::Add))?;
                let object = armed.0.object;
                interrupt_entries::check_free(arena, object)?;
                let counts = wait_set::count(&mut Sets(arena), caller, object);
                if counts.owner >= OBJECT_ENTRIES || counts.total >= wait_set::MAX_OBJECT_WATCHERS {
                    return Err(AxiomError::OutOfMemory);
                }
                sets::add(arena, set, armed)
            }
        };
        entry.ok_or(AxiomError::OutOfMemory)
    })?;
    Ok(entry)
}

/// `wait_set_change(set, entry, pointer)`.
pub(super) fn change(
    caller: ObjectId,
    (set, entry): (u64, u64),
    pointer: u64,
) -> Result<u64, CallError> {
    let set = user_handle(set)?;
    let request = Request::read(caller, set, pointer)?;

    with_own_handles(caller, |arena, handles| {
        let set = handles.get(set, CHANGE)?;
        let old = Sets(arena).set(set).source(entry);
        match (old.ok_or(AxiomError::NotFound)?, request) {
            (Source::Timer(_), Request::Timer(timer)) => {
                wait_set::change_timer(&mut Sets(arena), (set, entry), timer);
            }
            (Source::Object(old), Request::Object(request))
                if u64::from(old.handle.to_raw()) == request.handle =>
            {
                let armed = request.resolve(arena, (handles, Arming::Change))?;
                wait_set::change(&mut Sets(arena), (set, entry), armed);
            }
            // An entry keeps its form and its object.
            _ => return Err(AxiomError::InvalidArgument),
        }
        Ok(())
    })?;
    Ok(0)
}

/// `wait_set_remove(set, entry)`.
pub(super) fn remove(caller: ObjectId, set: u64, entry: u64) -> Result<u64, AxiomError> {
    let set = user_handle(set)?;

    with_own_handles(caller, |arena, handles| {
        let set = handles.get(set, CHANGE)?;
        if !sets::remove(arena, (set, entry)) {
            return Err(AxiomError::NotFound);
        }
        Ok(0)
    })
}

/// A [`SetEntry`] whose values its table accepts.
enum Request {
    Object(ObjectRequest),
    Timer(Timer),
}

/// An entry for an object. Its handle is not checked.
struct ObjectRequest {
    handle: u64,
    key: u64,
    conditions: Option<Conditions>,
    is_once: bool,
}

impl Request {
    /// Copies the record at `pointer` for the set `set` of the process `caller`.
    fn read(caller: ObjectId, set: Handle, pointer: u64) -> Result<Self, CallError> {
        let check = |handles: &ProcessHandles| handles.get(set, CHANGE).map(|_| ());
        with_own_handles(caller, |_, handles| check(handles))?;

        let mut bytes = [0; SetEntry::SIZE];
        let record = Record {
            source: UserBuffer::<Read>::new(pointer, SetEntry::SIZE as u64)?,
            destination: &mut bytes,
            deadline: NEVER,
        };
        copy_in(caller, record, check)?;
        Ok(Self::decode(SetEntry::decode(&bytes))?)
    }

    fn decode(record: SetEntry) -> Result<Self, AxiomError> {
        let SetEntry {
            handle,
            key,
            conditions,
            flags,
            deadline,
            period,
            reserved,
        } = record;
        if conditions == TIMER {
            if (handle, flags, reserved) != (0, 0, 0) {
                return Err(AxiomError::InvalidArgument);
            }
            return Ok(Self::Timer(Timer {
                key,
                due: deadline,
                period,
            }));
        }

        let watched = Conditions::from_bits(conditions);
        let is_known = watched.is_some() || conditions == 0;
        if !is_known || flags & !ONCE != 0 || (deadline, period, reserved) != (0, 0, 0) {
            return Err(AxiomError::InvalidArgument);
        }
        Ok(Self::Object(ObjectRequest {
            handle,
            key,
            conditions: watched,
            is_once: flags & ONCE != 0,
        }))
    }
}

enum Arming {
    Add,
    Change,
}

impl ObjectRequest {
    /// What the entry watches, and whether one of the conditions holds now.
    fn resolve(
        &self,
        arena: &ObjectArena,
        (handles, arming): (&ProcessHandles, Arming),
    ) -> Result<(Watch, bool), AxiomError> {
        let handle = user_handle(self.handle)?;
        let (_, held, object) = handles.resolve(handle)?;
        let source = arena.get(object).map_err(arena_error)?;
        let is_polled = is_polled(source)?;
        let holding = if matches!(arming, Arming::Add)
            && source
                .as_channel()
                .is_ok_and(crate::ipc::Endpoint::is_native)
        {
            // A native add snapshots readiness under Pair after checking set room.
            if self
                .conditions
                .is_some_and(|mask| mask.contains(Conditions::SETTLED))
            {
                return Err(AxiomError::Unsupported);
            }
            None
        } else {
            holding_now(arena, object, self.conditions)?
        };
        if !held.contains(self.conditions.map_or(Rights::NONE, needed)) {
            return Err(AxiomError::AccessDenied);
        }
        if object == scheduler::current_thread() {
            return Err(AxiomError::InvalidArgument);
        }

        let watch = Watch {
            handle,
            object,
            key: self.key,
            conditions: self.conditions,
            is_once: self.is_once,
            is_polled,
        };
        Ok((watch, holding.is_some()))
    }
}

/// Whether a set has to look at `object` in every round, because it gives no signal.
///
/// # Errors
///
/// `WrongKind` for an object without conditions.
const fn is_polled(object: &Object) -> Result<bool, AxiomError> {
    match object {
        Object::Channel(_)
        | Object::Process(_)
        | Object::Thread(_)
        | Object::Device(_)
        | Object::Interrupt(_)
        | Object::FaultPort(_) => Ok(false),
        Object::NetDevice(_) => Ok(true),
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::AddressSpace(_)
        | Object::Memory(_)
        | Object::File(_)
        | Object::Directory(_)
        | Object::Job(_)
        | Object::WaitSet(_)
        | Object::MediatedPorts
        | Object::DevicesRoot => Err(AxiomError::WrongKind),
    }
}

/// Those of the watched conditions that hold now, with the value of an event for them. A
/// paused entry has none.
fn holding_now(
    arena: &ObjectArena,
    object: ObjectId,
    conditions: Option<Conditions>,
) -> Result<Option<(Conditions, u64)>, AxiomError> {
    let Some(conditions) = conditions else {
        return Ok(None);
    };
    Ok(holding(&watches(arena, object, conditions)?))
}

/// `wait_set_wait(set, pointer, count, deadline)`: how many events it has written.
/// Events that are there count also after the deadline.
pub(super) fn wait(caller: ObjectId, args: [u64; 4]) -> Result<u64, CallError> {
    let [set, pointer, count, deadline] = args;
    let set = user_handle(set)?;
    with_own_handles(caller, |_, handles| handles.get(set, WAIT).map(|_| ()))?;
    let count = usize::try_from(count)
        .ok()
        .filter(|count| (1..=MAX_EVENTS).contains(count))
        .ok_or(AxiomError::InvalidArgument)?;
    let length = (count * SetEvent::SIZE) as u64;
    let buffer = UserBuffer::<Write>::with_limit(pointer, length, length)?;
    let deadline = tick_of_deadline(deadline);

    // An event that is there waits for its page also after the deadline.
    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            memory,
            ..
        } = round;
        let set = handles.get(set, WAIT)?;
        let events = memory.check(arena, &buffer)?;
        // A look has an effect on the list, and this array may turn out to be a wrong one.
        memory.settled()?;

        // Before any look at a count, so a message after that look has its bit again.
        interrupt_entries::take_signals(arena, set);
        let mut sets = Sets(arena);
        // One reading for the whole round, so a timer and the deadline that pass at the
        // same tick are both seen, or neither is.
        let now = clock::ticks();
        let mut scan = Scan::start(&mut sets, (set, tick_start(now)));
        let mut next = scan.find(&mut sets, look);
        if next.is_none() {
            let block = nothing_ready(&mut sets, set, (now, deadline))?;
            // A round that goes on at once waits for no wake.
            if !sets.set(set).has_ready() {
                wait.register(arena, (set, Event::Set));
            }
            return Err(Stop::Event(block));
        }

        // No ready event leaves the list before all pages of the event array are there.
        let present = memory.ready()?;
        let mut written = 0;
        while let Some(found) = next {
            let event = event(found).encode();
            events.write_part(&present, (written * SetEvent::SIZE, &event));
            scan.report(&mut sets);
            written += 1;
            next = if written < count {
                scan.find(&mut sets, look)
            } else {
                None
            };
        }
        Ok(written as u64)
    })
}

fn event(Found { key, entry, news }: Found) -> SetEvent {
    let (conditions, value) = match news {
        News::Holds { conditions, value } => (conditions.bits(), value),
        News::Due(times) => (TIMER, times),
    };
    SetEvent {
        key,
        entry,
        conditions,
        flags: 0,
        value,
    }
}

/// Looks at a ready entry of an object again. The event has what this one look finds.
fn look(sets: &mut Sets<'_>, watch: Watch) -> Option<(Conditions, u64)> {
    #[cfg(feature = "test-waitset")]
    crate::tests::waitset::count_look();

    let holding = holding_now(sets.0, watch.object, watch.conditions);
    #[cfg(feature = "test-udev-set")]
    crate::tests::hooks::after_look();
    match holding {
        Ok(holding) => holding,
        Err(_) => panic!("an entry watches an object that does not have its condition (W2)"),
    }
}

/// How a thread goes on after a round at the tick `now` without an event.
///
/// # Errors
///
/// `TimedOut` if the deadline has passed and no entry is left to look at.
fn nothing_ready(
    sets: &mut Sets<'_>,
    set: ObjectId,
    (now, deadline): (u64, u64),
) -> Result<Block, AxiomError> {
    let sources = sets.sources(set);
    let set = sets.set(set);
    if set.has_ready() {
        // The rest gets its turn in another hold, without a park.
        return Ok(Block::Set {
            deadline: now,
            sources,
        });
    }
    if deadline != NEVER && now >= deadline {
        return Err(AxiomError::TimedOut);
    }

    let first_timer = set.first_deadline().map_or(NEVER, tick_of_deadline);
    let next_poll = if set.has_polled() {
        now.saturating_add(POLL_TICKS)
    } else {
        NEVER
    };
    Ok(Block::Set {
        deadline: deadline.min(first_timer).min(next_poll),
        sources,
    })
}
