//! Waits for a word in the memory of a program (ADR 0061, W1).
//!
//! There is no table of these waits, and nothing allocates. The record of a
//! wait is in the object of its thread. Each address space has the set of the
//! threads that wait for a word in it, and each memory object the set of those
//! that wait for a word of the object. A set has at most one thread for each
//! scheduler slot, so every walk here has a small bound.
//!
//! Everything here runs in one hold of `OBJECTS`. The hold that ends a wait
//! takes the thread out of both sets and notes the end in its record. So a
//! thread gets one wake at most, and none that was meant for another use of its
//! address.

use core::sync::atomic::{AtomicU64, Ordering};

use mapping_table::Span;
use object_arena::ObjectId;

use super::wait::{Event, with_waiters};
use super::{ObjectArena, Thread};
use crate::scheduler::{self, Member, ThreadSet};

/// What a wait and a wake have in common if they meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// The word at `address` for the threads of one program.
    Private { space: ObjectId, address: u64 },
    /// The word at `offset` in a memory object, for all its mappings.
    Object { object: ObjectId, offset: u64 },
}

impl Key {
    /// The object whose set has every thread that waits under this key.
    const fn owner(self) -> ObjectId {
        match self {
            Self::Private { space, .. } => space,
            Self::Object { object, .. } => object,
        }
    }
}

/// How a wait has ended, before its thread has run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WordEnd {
    /// A wake has chosen the thread.
    Chosen,
    /// The range of the word was unmapped or lost its read access.
    Unmapped,
}

/// The wait of a thread for a word, in its thread object.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WordWait {
    pub(crate) key: Key,
    /// The address space and the address through which the thread waits. The end
    /// of a mapping finds it by these, whatever the key is.
    pub(crate) space: ObjectId,
    pub(crate) address: u64,
    /// The lowest number has waited longest.
    pub(crate) order: u64,
    /// `None` while the thread is in the sets.
    pub(crate) end: Option<WordEnd>,
}

impl WordWait {
    /// The objects in whose sets the thread is.
    pub(super) fn owners(&self) -> [Option<ObjectId>; 2] {
        let owner = self.key.owner();
        [Some(self.space), (owner != self.space).then_some(owner)]
    }
}

/// Numbers the waits by their start. Changed only in a hold of `OBJECTS`.
static STARTS: AtomicU64 = AtomicU64::new(0);

/// The number for a wait that starts now.
pub(super) fn next_order() -> u64 {
    STARTS.fetch_add(1, Ordering::Relaxed)
}

/// Wakes at most `count` of the threads that wait under `key`, the longest wait
/// first, and returns their number. A thread that has to stop is not chosen,
/// because it would do nothing with the wake.
#[inline]
pub(crate) fn wake(
    arena: &mut ObjectArena,
    (key, count): (Key, u32),
    private: Option<&mut ThreadSet>,
) -> u32 {
    debug_assert!(
        private.is_none() || matches!(key, Key::Private { .. }),
        "private word waiters belong only to a private key"
    );
    let candidates = match private.as_deref() {
        Some(waiters) => *waiters,
        None => {
            let Some(waiters) = with_waiters(arena, (key.owner(), Event::Word), |set| *set) else {
                return 0;
            };
            waiters
        }
    };
    let members = scheduler::members(candidates);

    // One search for each thread. A sorted copy would take a large part of the
    // kernel stack.
    let mut chosen = ThreadSet::EMPTY;
    while chosen.len() < count {
        let Some(thread) = longest(arena, key, &members) else {
            break;
        };
        if private.is_some() {
            if let Some((slot, _)) = mark_end(arena, (thread, WordEnd::Chosen)) {
                chosen.insert(slot);
            }
        } else {
            end(arena, (thread, WordEnd::Chosen), &mut chosen);
        }
    }
    if let Some(waiters) = private {
        *waiters = waiters.without(chosen);
    }
    scheduler::wake(chosen);
    chosen.len()
}

/// The thread of `members` that has waited longest under `key`.
fn longest(arena: &ObjectArena, key: Key, members: &[Option<Member>]) -> Option<ObjectId> {
    let mut longest = None;
    for member in members.iter().flatten().filter(|member| !member.is_marked) {
        let Some(wait) = record(arena, member.thread) else {
            continue;
        };
        let is_waiting = wait.key == key && wait.end.is_none();
        if is_waiting && longest.is_none_or(|(order, _)| wait.order < order) {
            longest = Some((wait.order, member.thread));
        }
    }

    longest.map(|(_, thread)| thread)
}

/// Ends the waits for the words of `span` in the address space `space`, whose
/// mapping is gone or can not be read any more.
pub(super) fn end_in(arena: &mut ObjectArena, space: ObjectId, span: Span) {
    let Some(candidates) = with_waiters(arena, (space, Event::Word), |set| *set) else {
        return;
    };

    let mut ended = ThreadSet::EMPTY;
    for member in scheduler::members(candidates).into_iter().flatten() {
        let is_inside = record(arena, member.thread)
            .is_some_and(|wait| span.start() <= wait.address && wait.address < span.end());
        if is_inside {
            end(arena, (member.thread, WordEnd::Unmapped), &mut ended);
        }
    }
    scheduler::wake(ended);
}

/// Takes `thread` out of the sets, notes `reason`, and adds its slot to `ended`.
fn end(arena: &mut ObjectArena, wait: (ObjectId, WordEnd), ended: &mut ThreadSet) {
    let Some((slot, owners)) = mark_end(arena, wait) else {
        return;
    };
    for owner in owners.into_iter().flatten() {
        // The object can be gone: an unmap gives it back before its last step.
        with_waiters(arena, (owner, Event::Word), |waiters| waiters.remove(slot));
    }
    ended.insert(slot);
}

fn mark_end(
    arena: &mut ObjectArena,
    (thread, reason): (ObjectId, WordEnd),
) -> Option<(usize, [Option<ObjectId>; 2])> {
    let thread = thread_mut(arena, thread)?;
    let wait = thread.word.as_mut()?;
    wait.end = Some(reason);
    Some((thread.slot, wait.owners()))
}

fn record(arena: &ObjectArena, thread: ObjectId) -> Option<WordWait> {
    arena.get(thread).ok()?.as_thread().ok()?.word
}

fn thread_mut(arena: &mut ObjectArena, thread: ObjectId) -> Option<&mut Thread> {
    arena.get_mut(thread).ok()?.as_thread_mut().ok()
}

/// Stores the record of the running thread, which its wait has registered.
pub(super) fn store(arena: &mut ObjectArena, wait: WordWait) {
    let Some(thread) = thread_mut(arena, scheduler::current_thread()) else {
        panic!("a running thread has no object (O8)");
    };
    thread.word = Some(wait);
}

/// Takes the record of the running thread back.
pub(super) fn take(arena: &mut ObjectArena) -> Option<WordWait> {
    thread_mut(arena, scheduler::current_thread())?.word.take()
}
