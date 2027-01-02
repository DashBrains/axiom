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

use core::sync::atomic::{AtomicU64, Ordering};

use mapping_table::Span;
use object_arena::ObjectId;

use super::wait::CallError;
use super::{Object, ObjectArena, Thread, with_objects};
use crate::scheduler::{self, ThreadPlace, WaitList};

#[cfg(feature = "test-futex")]
const PART_LIMIT: usize = 2;
#[cfg(not(feature = "test-futex"))]
const PART_LIMIT: usize = 64;
const UNSET_CURSOR: u16 = u16::MAX;
static NEXT_ORDER: AtomicU64 = AtomicU64::new(1);

/// What a wait and a wake have in common if they meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    /// The word at `address` for the threads of one program.
    Private { space: ObjectId, address: u64 },
    /// The word at `offset` in a memory object, for all its mappings.
    Object { object: ObjectId, offset: u64 },
}

impl Key {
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
    /// Monotonic registration order assigned under `OBJECTS`.
    pub(crate) order: u64,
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

#[derive(Clone, Copy)]
pub(crate) struct Walk {
    cutoff: u64,
    cursor_id: u16,
}

impl Walk {
    pub(crate) const EMPTY: Self = Self {
        cutoff: 0,
        cursor_id: UNSET_CURSOR,
    };

    /// Walks at most `PART_LIMIT` nodes of `waiters`, skipping foreign markers
    /// and stopping at `cutoff`. Places a marker and returns `true` if more
    /// nodes remain and `want_more` still holds.
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn step(
        &mut self,
        ((arena, waiters, mut batch), (owner, reason)): (
            (&mut ObjectArena, &mut WaitList, Option<&mut WakeBatch>),
            (ObjectId, WordEnd),
        ),
        mut select: impl FnMut(ThreadPlace, &WordWait) -> (bool, bool),
    ) -> bool {
        let mut cursor = if self.cutoff != 0 {
            waiters.take_cursor(self.cursor_id, owner)
        } else {
            let Some(head) = waiters.head_link() else {
                return false;
            };
            self.cutoff = NEXT_ORDER.load(Ordering::Relaxed);
            Some(head)
        };
        let mut single = ThreadPlace::NONE;
        let mut visited = 0;
        let mut want_more = true;

        while want_more
            && visited < PART_LIMIT
            && let Some(id) = cursor
        {
            visited += 1;
            let (place, thread, next) = waiters.entry(id);
            cursor = next;
            if place == ThreadPlace::NONE {
                continue;
            }
            let Some(wait) = thread_mut(arena, thread).and_then(|t| t.word.as_mut()) else {
                continue;
            };
            if wait.order >= self.cutoff {
                cursor = None;
                break;
            }
            let (matched, keep_going) = select(place, wait);
            if matched {
                wait.end = Some(reason);
                let peer = if matches!(wait.key, Key::Object { .. }) {
                    Some((wait.space, wait.space_link, wait.key, wait.object_link))
                } else {
                    None
                };
                let _ = waiters.unlink_id(id);
                if let Some(peer) = peer {
                    unlink_secondary(arena, (place, reason), peer);
                }
                if let Some(batch) = batch.as_deref_mut() {
                    batch.push(place);
                } else {
                    single = place;
                }
            }
            want_more = keep_going;
        }

        let more = if want_more && let Some(before) = cursor {
            if self.cursor_id == UNSET_CURSOR {
                self.cursor_id = WaitList::cursor_id(scheduler::current_place());
            }
            waiters.insert_cursor_before((self.cursor_id, before), owner);
            true
        } else {
            false
        };
        if let Some(batch) = batch {
            batch.flush();
        } else if single != ThreadPlace::NONE {
            scheduler::wake_place(single);
        }
        more
    }
}

/// Removes the matching peer list entry (space list on shared wake, memory list on `end_in`).
#[inline(never)]
fn unlink_secondary(
    arena: &mut ObjectArena,
    (place, reason): (ThreadPlace, WordEnd),
    (space, space_link, key, object_link): (ObjectId, u8, Key, Option<u8>),
) {
    match (reason, key, object_link) {
        (WordEnd::Chosen, Key::Object { .. }, _) => {
            if let Ok(Object::AddressSpace(owner)) = arena.get(space) {
                owner
                    .lock()
                    .word_waiters_mut()
                    .remove(place, usize::from(space_link));
            }
        }
        (WordEnd::Unmapped, Key::Object { object, .. }, Some(link)) => {
            if let Ok(Object::Memory(memory)) = arena.get_mut(object) {
                memory.word_waiters.remove(place, usize::from(link));
            }
        }
        _ => {}
    }
}

/// Runs `f` with the owning `WaitList` of `key` under `OBJECTS`. For shared keys
/// the list is moved out during `f` so `arena` stays freely borrowable for threads
/// and address spaces, then put back before returning.
fn with_key_list<R>(
    arena: &mut ObjectArena,
    key: Key,
    f: impl FnOnce(&mut ObjectArena, &mut WaitList) -> R,
) -> Option<R> {
    match key {
        Key::Private { space, .. } => {
            let Ok(Object::AddressSpace(owner)) = arena.get(space) else {
                return None;
            };
            Some(f(arena, owner.control().lock().word_waiters_mut()))
        }
        Key::Object { object, .. } => {
            let Ok(Object::Memory(memory)) = arena.get_mut(object) else {
                return None;
            };
            let mut list = core::mem::replace(&mut memory.word_waiters, WaitList::EMPTY);
            let result = f(arena, &mut list);
            if let Ok(Object::Memory(memory)) = arena.get_mut(object) {
                memory.word_waiters = list;
            }
            Some(result)
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WakeWalk {
    key: Key,
    remaining: u32,
    pub(crate) woken: u32,
    walk: Walk,
}

impl WakeWalk {
    pub(crate) const fn new(key: Key, count: u32) -> Self {
        Self {
            key,
            remaining: count,
            woken: 0,
            walk: Walk::EMPTY,
        }
    }
}

/// Runs one bounded part of a wake under `OBJECTS`. Returns `true` if a marker
/// was placed in the list and more holds remain.
#[inline(never)]
pub(crate) fn wake_step(
    arena: &mut ObjectArena,
    state: &mut WakeWalk,
    private: Option<&mut WaitList>,
) -> bool {
    debug_assert!(
        private.is_none() || matches!(state.key, Key::Private { .. }),
        "private word waiters belong only to a private key"
    );
    if state.remaining == 0 {
        return false;
    }
    if state.remaining == 1 {
        return wake_part(arena, state, (private, None));
    }
    wake_many_part(arena, state, private)
}

#[inline(never)]
fn wake_many_part(
    arena: &mut ObjectArena,
    state: &mut WakeWalk,
    private: Option<&mut WaitList>,
) -> bool {
    let mut batch = WakeBatch::EMPTY;
    wake_part(arena, state, (private, Some(&mut batch)))
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn wake_part(
    arena: &mut ObjectArena,
    state: &mut WakeWalk,
    (private, batch): (Option<&mut WaitList>, Option<&mut WakeBatch>),
) -> bool {
    let key = state.key;
    let run = |arena: &mut ObjectArena, waiters: &mut WaitList| {
        state.walk.step(
            ((arena, waiters, batch), (key.owner(), WordEnd::Chosen)),
            |place, wait| {
                let chosen =
                    !scheduler::is_place_marked(place) && wait.key == key && wait.end.is_none();
                if chosen {
                    state.woken += 1;
                    state.remaining -= 1;
                }
                (chosen, state.remaining > 0)
            },
        )
    };
    if let Some(waiters) = private {
        return run(arena, waiters);
    }
    with_key_list(arena, key, run).unwrap_or(false)
}

/// Finishes the remaining parts of a wake outside `OBJECTS`.
#[cold]
#[inline(never)]
pub(crate) fn finish_wake(mut state: WakeWalk) -> Result<u32, CallError> {
    loop {
        #[cfg(feature = "test-futex")]
        crate::tests::futex::between_word_wake_parts();
        if scheduler::is_marked() {
            let (cursor, owner) = (state.walk.cursor_id, state.key.owner());
            if cursor != UNSET_CURSOR {
                with_objects(|arena, _| {
                    let _ = with_key_list(arena, state.key, |_, w| w.take_cursor(cursor, owner));
                });
            }
            return Err(CallError::Ended);
        }
        if !with_objects(|arena, _| wake_step(arena, &mut state, None)) {
            return Ok(state.woken);
        }
    }
}

/// Passes a chosen wake on from a marked thread in bounded parts outside `OBJECTS`.
#[cold]
#[inline(never)]
pub(crate) fn wake_unmarked(key: Key, count: u32) {
    let mut state = WakeWalk::new(key, count);
    while with_objects(|arena, _| wake_step(arena, &mut state, None)) {
        #[cfg(feature = "test-futex")]
        crate::tests::futex::between_word_wake_parts();
    }
}

/// Ends one bounded part of the waits for words inside `span` in `waiters`.
#[inline(never)]
pub(super) fn end_in_step(
    arena: &mut ObjectArena,
    (space, span): (ObjectId, Span),
    (waiters, walk): (&mut WaitList, &mut Walk),
) -> bool {
    let mut batch = WakeBatch::EMPTY;
    !walk.step(
        (
            (arena, waiters, Some(&mut batch)),
            (space, WordEnd::Unmapped),
        ),
        |_, w| (span.start() <= w.address && w.address < span.end(), true),
    )
}

fn thread_mut(arena: &mut ObjectArena, thread: ObjectId) -> Option<&mut Thread> {
    arena.get_mut(thread).ok()?.as_thread_mut().ok()
}

/// Stores the record of the running thread, which its wait has registered.
pub(super) fn store(arena: &mut ObjectArena, mut wait: WordWait) {
    let Some(thread) = thread_mut(arena, scheduler::current_thread()) else {
        panic!("a running thread has no object (O8)");
    };
    wait.order = NEXT_ORDER.fetch_add(1, Ordering::Relaxed);
    thread.word = Some(wait);
}

/// Takes the record of the running thread back.
pub(super) fn take(arena: &mut ObjectArena) -> Option<WordWait> {
    thread_mut(arena, scheduler::current_thread())?.word.take()
}
