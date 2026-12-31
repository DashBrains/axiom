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
use super::{Object, ObjectArena, ThreadLife, arena_error, device, wait_set};
use crate::devices;
use crate::ipc::{self, Endpoint, Interest};
use crate::process;

/// One condition of an object, as it is in this hold.
#[derive(Clone, Copy)]
pub(crate) struct Watch {
    pub condition: Conditions,
    pub holds: bool,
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
    let mut watches = [None; Conditions::EACH.len()];
    for (condition, watch) in conditions.iter().zip(watches.iter_mut()) {
        *watch = Some(look(arena, id, condition)?);
    }
    Ok(watches)
}

/// Those of `watches` that hold.
pub(crate) fn holding(watches: &[Option<Watch>]) -> Option<Conditions> {
    watches
        .iter()
        .flatten()
        .filter(|watch| watch.holds)
        .map(|watch| watch.condition)
        .reduce(Conditions::union)
}

/// Looks at one condition of the object `id`.
///
/// # Errors
///
/// `Unsupported` if the object does not have it.
fn look(arena: &ObjectArena, id: ObjectId, condition: Conditions) -> Result<Watch, AxiomError> {
    let (holds, place) = match (arena.get(id).map_err(arena_error)?, condition) {
        (Object::Channel(end), Conditions::READABLE) => (
            end.has_message() || !ipc::peer_has_writer(arena, end),
            Some((id, Event::Channel(Interest::Message))),
        ),
        // The queue for what this end sends is at the other end.
        (Object::Channel(end), Conditions::WRITABLE) => (
            ipc::endpoint(arena, end.peer()).is_none_or(Endpoint::has_room),
            Some((end.peer(), Event::Channel(Interest::Room))),
        ),
        // An old channel has no single reader that could be lost.
        (Object::Channel(end), Conditions::CLOSED) if end.is_native() => (
            !ipc::peer_has_reader(arena, end),
            Some((end.peer(), Event::Channel(Interest::ReaderLoss))),
        ),
        (Object::Process(_), Conditions::SETTLED) => {
            (process::is_settled(arena, id), Some((id, Event::Process)))
        }
        (Object::Thread(thread), Conditions::SETTLED) => {
            let [thread] = thread.as_ref();
            (
                matches!(thread.state, ThreadLife::Stopped(_)),
                Some((id, Event::Thread)),
            )
        }
        (Object::Device(_), Conditions::SETTLED) => {
            (device::is_settled(arena, id)?, Some((id, Event::Device)))
        }
        // Only a wait set asks for this and for the next one.
        (Object::Interrupt(interrupt), Conditions::READABLE) => {
            (interrupt.news().is_some(), Some((id, Event::Interrupt)))
        }
        // `NET` comes after `OBJECTS`.
        (Object::NetDevice(_), Conditions::READABLE) => (devices::net::ready(), None),
        _ => return Err(AxiomError::Unsupported),
    };

    Ok(Watch {
        condition,
        holds,
        place,
    })
}

/// What an event of the object `id` says beside its conditions: the number of messages of
/// an interrupt, or 0.
pub(crate) fn value(arena: &ObjectArena, id: ObjectId) -> u64 {
    match arena.get(id) {
        Ok(Object::Interrupt(interrupt)) => interrupt.news().unwrap_or(0),
        _ => 0,
    }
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
        if let Ok(Watch {
            place: Some(place), ..
        }) = look(arena, id, condition)
        {
            wait::wake(arena, place);
        }
    }
    wait_set::signal(arena, id, conditions);
}
