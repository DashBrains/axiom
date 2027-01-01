//! Waits for a word in the memory of a program (ADR 0061, W1).
//!
//! There is no table of these waits, and nothing allocates. The record of a
//! wait is in the object of its thread. Each address space has a FIFO `WaitList`
//! of word waiters under its `Space` lock, and each memory object a FIFO
//! `WaitList` of shared word waiters under `OBJECTS`.
//!
//! Everything here runs under `OBJECTS`, taking `Space` locks after `OBJECTS`
//! (one space at a time) and `SCHEDULER` last for batched wakes. Ending a wait
//! unlinks the thread from both lists and notes the end in its record, so a
//! thread gets one wake at most and is never double-counted.

use mapping_table::Span;
use object_arena::ObjectId;

use super::{Object, ObjectArena, Thread};
use crate::scheduler::{self, ThreadPlace, WaitList};

/// What a wait and a wake have in common if they meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// The word at `address` for the threads of one program.
    Private { space: ObjectId, address: u64 },
    /// The word at `offset` in a memory object, for all its mappings.
    Object { object: ObjectId, offset: u64 },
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
    /// Link indices in the space's and (for shared waits) memory object's lists.
    pub(crate) space_link: u8,
    pub(crate) object_link: Option<u8>,
    /// `None` while the thread is in the lists.
    pub(crate) end: Option<WordEnd>,
}

struct WakeBatch {
    places: [ThreadPlace; 16],
    len: usize,
}

impl WakeBatch {
    const EMPTY: Self = Self {
        places: [ThreadPlace::NONE; 16],
        len: 0,
    };

    fn push(&mut self, place: ThreadPlace) {
        if let Some(slot) = self.places.get_mut(self.len) {
            *slot = place;
            self.len += 1;
        }
        if self.len == self.places.len() {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(slice) = self.places.get(..self.len).filter(|s| !s.is_empty()) {
            scheduler::wake_places(slice);
            self.len = 0;
        }
    }
}

/// Wakes at most `count` of the threads that wait under `key`, the longest wait
/// first, and returns their number. A thread that has to stop is not chosen,
/// because it would do nothing with the wake.
#[inline(never)]
pub(crate) fn wake(
    arena: &mut ObjectArena,
    (key, count): (Key, u32),
    private: Option<&mut WaitList>,
) -> u32 {
    debug_assert!(
        private.is_none() || matches!(key, Key::Private { .. }),
        "private word waiters belong only to a private key"
    );
    if let Some(waiters) = private {
        return wake_private(arena, (key, count), waiters);
    }
    match key {
        Key::Private { space, .. } => {
            let Ok(Object::AddressSpace(owner)) = arena.get(space) else {
                return 0;
            };
            let control = owner.control();
            let mut state = control.lock();
            wake_private(arena, (key, count), state.word_waiters_mut())
        }
        Key::Object { object, .. } => wake_shared(arena, (object, key, count)),
    }
}

fn wake_private(arena: &mut ObjectArena, (key, count): (Key, u32), waiters: &mut WaitList) -> u32 {
    let mut batch = WakeBatch::EMPTY;
    let mut woken = 0;
    let mut cursor = waiters.head_link();
    while woken < count
        && let Some(id) = cursor
    {
        let (place, thread, next) = waiters.entry(id);
        cursor = next;
        if !scheduler::is_place_marked(place)
            && record(arena, thread).is_some_and(|w| w.key == key && w.end.is_none())
            && mark_end(arena, (thread, WordEnd::Chosen)).is_some()
        {
            let _ = waiters.unlink_id(id);
            batch.push(place);
            woken += 1;
        }
    }
    batch.flush();
    woken
}

fn wake_shared(arena: &mut ObjectArena, (object, key, count): (ObjectId, Key, u32)) -> u32 {
    let mut cursor = match arena.get(object) {
        Ok(Object::Memory(memory)) => memory.word_waiters.head_link(),
        _ => return 0,
    };
    let mut batch = WakeBatch::EMPTY;
    let mut woken = 0;
    while woken < count
        && let Some(id) = cursor
    {
        let Ok(Object::Memory(memory)) = arena.get(object) else {
            break;
        };
        let (place, thread, next) = memory.word_waiters.entry(id);
        cursor = next;
        if scheduler::is_place_marked(place)
            || !record(arena, thread).is_some_and(|w| w.key == key && w.end.is_none())
        {
            continue;
        }
        let Some(wait) = mark_end(arena, (thread, WordEnd::Chosen)) else {
            continue;
        };
        if let Ok(Object::Memory(memory)) = arena.get_mut(object) {
            let _ = memory.word_waiters.unlink_id(id);
        }
        if let Ok(Object::AddressSpace(space)) = arena.get(wait.space) {
            space
                .lock()
                .word_waiters_mut()
                .remove(place, usize::from(wait.space_link));
        }
        batch.push(place);
        woken += 1;
    }
    batch.flush();
    woken
}

/// Ends the waits for the words of `span` in the address space `space`, whose
/// mapping is gone or can not be read any more.
#[inline(never)]
pub(super) fn end_in(arena: &mut ObjectArena, space: ObjectId, span: Span) {
    let Ok(Object::AddressSpace(owner)) = arena.get(space) else {
        return;
    };
    let control = owner.control();
    let mut state = control.lock();
    let mut batch = WakeBatch::EMPTY;
    let mut cursor = state.word_waiters().head_link();
    while let Some(id) = cursor {
        let (place, thread, next) = state.word_waiters().entry(id);
        cursor = next;
        let inside = record(arena, thread)
            .is_some_and(|w| span.start() <= w.address && w.address < span.end());
        if !inside {
            continue;
        }
        let Some(wait) = mark_end(arena, (thread, WordEnd::Unmapped)) else {
            continue;
        };
        let _ = state.word_waiters_mut().unlink_id(id);
        if let (Key::Object { object, .. }, Some(link)) = (wait.key, wait.object_link)
            && let Ok(Object::Memory(memory)) = arena.get_mut(object)
        {
            memory.word_waiters.remove(place, usize::from(link));
        }
        batch.push(place);
    }
    drop(state);
    batch.flush();
}

fn mark_end(arena: &mut ObjectArena, (thread, reason): (ObjectId, WordEnd)) -> Option<WordWait> {
    let thread = thread_mut(arena, thread)?;
    let wait = thread.word.as_mut()?;
    wait.end = Some(reason);
    Some(*wait)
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
