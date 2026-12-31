//! The entries of wait sets for interrupts (ADR 0061, W2 and W3).
//!
//! A handler cannot touch a set (I3). It sets the bit of its source in the backend, and
//! this module brings the message from there to the entry:
//!
//! - **The sources of a set** are those of its entries for interrupts of running devices,
//!   paused entries included. A thread that waits on the set looks at their bits
//!   ([`Block::Set`]). Whoever changes the sources wakes the threads of the set, so that
//!   they wait with the new ones.
//! - **A round** takes the bits ([`take_signals`]), signals the entries behind them, and then
//!   looks at the ready list. The signal wakes the other threads of the set, because the bit
//!   no longer does, and this round can still fail.
//! - **One entry** for each interrupt, so a source belongs to one set, and a bit that one
//!   round takes is missing in no other set.
//! - **The end of a use:** the source leaves the set in the hold that stops the device or
//!   takes the handle, so before another device can have it.
//!
//! [`Block::Set`]: crate::scheduler::Block::Set

use core::sync::atomic::{AtomicU32, Ordering};

use abi::AxiomError;
use abi::conditions::Conditions;
use object_arena::ObjectId;

use super::wait::{self, Event};
use super::wait_set::{self, set_at};
use super::{Object, ObjectArena, arena_error};
use crate::arch::InterruptSource;

/// The raw `ObjectId` of the last interrupt object that each source was given to. Changes
/// and is read only in a hold of `OBJECTS`.
static USERS: [AtomicU32; InterruptSource::COUNT] =
    [const { AtomicU32::new(0) }; InterruptSource::COUNT];

/// Takes note that `source` is that of the new object `interrupt`.
pub(super) fn assign(source: InterruptSource, interrupt: ObjectId) {
    if let Some(user) = USERS.get(source.index()) {
        user.store(interrupt.to_raw(), Ordering::Relaxed);
    }
}

pub(super) fn user(source: InterruptSource) -> Option<ObjectId> {
    let user = USERS.get(source.index())?;
    Some(ObjectId::from_raw(user.load(Ordering::Relaxed)))
}

/// Checks that the object `id` can have one more entry, as far as interrupts go.
///
/// # Errors
///
/// `Busy` for an interrupt that has an entry already, or for which a thread waits.
pub(crate) fn check_free(arena: &ObjectArena, id: ObjectId) -> Result<(), AxiomError> {
    let Object::Interrupt(interrupt) = arena.get(id).map_err(arena_error)? else {
        return Ok(());
    };
    if !interrupt.watchers.is_empty() || !interrupt.waiters.is_empty() {
        return Err(AxiomError::Busy);
    }

    Ok(())
}

/// Adds the source of the object `id` to its set, which has just got the entry. Does
/// nothing for any other object, and for an interrupt whose device is not running any more.
pub(super) fn watch(arena: &mut ObjectArena, id: ObjectId) {
    let Some((set, source)) = place(arena, id) else {
        return;
    };
    let Ok(Object::Interrupt(interrupt)) = arena.get(id) else {
        return;
    };

    if interrupt.is_running() && set_at(arena, set).sources.insert(source) {
        wait::wake(arena, (set, Event::Set));
    }
}

/// Takes the source of the object `id` out of its set. The entry goes in this hold, or the
/// device has stopped in it. Does nothing for any other object.
pub(super) fn unwatch(arena: &mut ObjectArena, id: ObjectId) {
    let Some((set, source)) = place(arena, id) else {
        return;
    };

    // After the end of its device another interrupt can have the source, also in this set.
    if user(source) == Some(id) && set_at(arena, set).sources.remove(source) {
        wait::wake(arena, (set, Event::Set));
    }
}

/// The set and the source of an interrupt that has an entry.
fn place(arena: &ObjectArena, id: ObjectId) -> Option<(ObjectId, InterruptSource)> {
    let Ok(Object::Interrupt(interrupt)) = arena.get(id) else {
        return None;
    };
    Some((interrupt.watchers.first_set()?, interrupt.source))
}

/// Takes the messages that have come for the set `id` since the last round, and puts their
/// entries on its ready list. An entry that is paused stays off it, and its change looks at
/// the count.
///
/// It visits at most one entry for each source of a device.
pub(crate) fn take_signals(arena: &mut ObjectArena, id: ObjectId) {
    let signals = set_at(arena, id).sources.take_signals();
    for interrupt in signals.iter().filter_map(user) {
        wait_set::signal(arena, interrupt, Conditions::READABLE);
    }
}
