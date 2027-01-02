//! The conditions of objects (ADR 0061): which object has which, whether one
//! holds, where a thread waits for it, and the right that it needs.
//!
//! `object_wait` and wait sets both use this one table. A call that changes an
//! object names the conditions that can have become true to [`changed`], in the
//! hold of the change.

use abi::conditions::Conditions;
use abi::{AxiomError, Rights};
use object_arena::ObjectId;

use super::wait::{self, Event};
use super::{Object, ObjectArena, ThreadLife, arena_error, device, fault_port, wait_set};
use crate::devices;
use crate::ipc::{self, Interest, LockedEnd};
use crate::process;

/// One condition of an object, as it is in this hold.
#[derive(Clone, Copy)]
pub(crate) struct Watch {
    pub condition: Conditions,
    pub holds: bool,
    /// What the event of a wait set says beside its conditions: the number of messages of
    /// an interrupt, or 0.
    pub value: u64,
    /// Where a thread registers for it. `None` for the network device, which has to
    /// be looked at again.
    pub place: Option<(ObjectId, Event)>,
}

/// The rights that a wait for `conditions` needs.
pub(crate) fn needed(conditions: Conditions) -> Rights {
    const RIGHTS: [(Conditions, Rights); Conditions::EACH.len()] = [
        (Conditions::READABLE, Rights::READ),
        (Conditions::WRITABLE, Rights::WRITE),
        (Conditions::CLOSED, Rights::WRITE),
        (Conditions::SETTLED, Rights::READ),
    ];

    RIGHTS
        .into_iter()
        .filter(|&(condition, _)| conditions.contains(condition))
        .map(|(_, right)| right)
        .fold(Rights::NONE, Rights::union)
}

/// Looks at each of the `conditions` of the object `id`.
///
/// # Errors
///
/// `Unsupported` if the object does not have one of them.
pub(crate) fn watches(
    arena: &ObjectArena,
    id: ObjectId,
    conditions: Conditions,
) -> Result<[Option<Watch>; Conditions::EACH.len()], AxiomError> {
    watches_in(arena, (id, conditions), None)
}

pub(crate) fn watches_in(
    arena: &ObjectArena,
    (id, conditions): (ObjectId, Conditions),
    pair: Option<&LockedEnd<'_>>,
) -> Result<[Option<Watch>; Conditions::EACH.len()], AxiomError> {
    let mut watches = [None; Conditions::EACH.len()];
    for (condition, watch) in conditions.iter().zip(watches.iter_mut()) {
        *watch = Some(look(arena, (id, condition), pair)?);
    }
    Ok(watches)
}

/// Those of `watches` that hold, and the value of an event for them. Only an interrupt has a
/// value, and it has one condition.
pub(crate) fn holding(watches: &[Option<Watch>]) -> Option<(Conditions, u64)> {
    watches
        .iter()
        .flatten()
        .filter(|watch| watch.holds)
        .map(|watch| (watch.condition, watch.value))
        .reduce(|(all, value), (condition, other)| (all.union(condition), value.max(other)))
}

/// Where a thread waits for `condition` on `object`, without taking any inner lock.
fn place(object: &Object, id: ObjectId, condition: Conditions) -> Option<(ObjectId, Event)> {
    match (object, condition) {
        (Object::Channel(_), Conditions::READABLE) => Some((id, Event::Channel(Interest::Message))),
        // The queue for what this end sends is at the other end.
        (Object::Channel(end), Conditions::WRITABLE) => {
            Some((end.peer(), Event::Channel(Interest::Room)))
        }
        // An old channel has no single reader that could be lost.
        (Object::Channel(end), Conditions::CLOSED) if end.is_native() => {
            Some((end.peer(), Event::Channel(Interest::ReaderLoss)))
        }
        (Object::Process(_), Conditions::SETTLED) => Some((id, Event::Process)),
        (Object::Thread(_), Conditions::SETTLED) => Some((id, Event::Thread)),
        (Object::FaultPort(_), Conditions::READABLE) => Some((id, Event::FaultReadable)),
        (Object::FaultPort(_), Conditions::CLOSED) => Some((id, Event::FaultClosed)),
        (Object::Device(_), Conditions::SETTLED) => Some((id, Event::Device)),
        (Object::Interrupt(_), Conditions::READABLE) => Some((id, Event::Interrupt)),
        _ => None,
    }
}

/// Looks at one condition of the object `id`.
///
/// # Errors
///
/// `Unsupported` if the object does not have it.
fn look(
    arena: &ObjectArena,
    (id, condition): (ObjectId, Conditions),
    pair: Option<&LockedEnd<'_>>,
) -> Result<Watch, AxiomError> {
    let object = arena.get(id).map_err(arena_error)?;
    let mut value = 0;
    let holds = match (object, condition, pair) {
        (Object::Channel(_), condition, Some(pair)) => pair
            .condition_holds(condition)
            .ok_or(AxiomError::Unsupported)?,
        (Object::Channel(end), Conditions::READABLE, None) => ipc::readable(arena, end),
        (Object::Channel(end), Conditions::WRITABLE, None) => ipc::writable(arena, end),
        // An old channel has no single reader that could be lost.
        (Object::Channel(end), Conditions::CLOSED, _) if end.is_native() => {
            !ipc::peer_has_reader(arena, end)
        }
        (Object::Process(_), Conditions::SETTLED, _) => process::is_settled(arena, id),
        (Object::Thread(thread), Conditions::SETTLED, _) => {
            let [thread] = thread.as_ref();
            matches!(thread.state, ThreadLife::Stopped(_))
        }
        (Object::FaultPort(_), Conditions::READABLE, _) => fault_port::is_readable(arena, id),
        (Object::FaultPort(port), Conditions::CLOSED, _) => port.is_drained(),
        (Object::Device(_), Conditions::SETTLED, _) => device::is_settled(arena, id)?,
        // Only a wait set asks for this and for the next one.
        (Object::Interrupt(interrupt), Conditions::READABLE, _) => {
            let news = interrupt.news();
            value = news.unwrap_or(0);
            news.is_some()
        }
        // `NET` comes after `OBJECTS`.
        (Object::NetDevice(_), Conditions::READABLE, _) => devices::net::ready(),
        _ => return Err(AxiomError::Unsupported),
    };

    Ok(Watch {
        condition,
        holds,
        value,
        place: place(object, id, condition),
    })
}

/// Tells everyone who watches the object `id` that the `conditions` can have become
/// true: the threads that wait for them, and the entries of wait sets (W3). Does
/// nothing if the object is gone, because a watcher has a handle to it.
///
/// For a channel, `id` is the end whose handle has the condition. So room in a
/// queue is a change of the other end.
pub(crate) fn changed(arena: &mut ObjectArena, id: ObjectId, conditions: Conditions) {
    for condition in conditions.iter() {
        // An object without the condition has nobody who waits for it.
        if let Ok(object) = arena.get(id)
            && let Some(waiter_place) = place(object, id, condition)
        {
            wait::wake(arena, waiter_place);
        }
    }
    wait_set::signal(arena, id, conditions);
}
