//! Private registrations and walks owned by one Space.

use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

use mapping_table::Span;
use object_arena::ObjectId;

use super::{Key, PART_LIMIT, UNSET_CURSOR, WakeBatch, WakeWalk, Walk, WordEnd};
use crate::scheduler::{self, ThreadPlace, WaitList};

const WAITING: u64 = 1;
const CHOSEN: u64 = 2;
const UNMAPPED: u64 = 3;
const STATE_MASK: u64 = 3;

/// The address and end of one private wait in a nonmoving scheduler slot.
/// Space owns both fields.
pub(crate) struct PrivateWord {
    address_and_state: AtomicU64,
    order: AtomicU64,
}

impl PrivateWord {
    pub(crate) const fn new() -> Self {
        Self {
            address_and_state: AtomicU64::new(0),
            order: AtomicU64::new(0),
        }
    }
}

pub(crate) struct PrivateWords {
    list: WaitList,
    next: u64,
}

impl PrivateWords {
    pub(crate) const EMPTY: Self = Self {
        list: WaitList::EMPTY,
        next: 1,
    };

    pub(in crate::objects) const fn has_links(&self) -> bool {
        self.list.head_link().is_some()
    }

    #[cfg(any(feature = "test-user-copy", feature = "thread-hooks"))]
    pub(in crate::objects) const fn len(&self) -> u32 {
        self.list.len()
    }

    pub(crate) fn register(&mut self, place: ThreadPlace, address: u64) {
        let record = scheduler::private_word(place);
        debug_assert_eq!(address & STATE_MASK, 0);
        debug_assert_eq!(record.address_and_state.load(Relaxed), 0);
        record.order.store(self.next, Relaxed);
        record.address_and_state.store(address | WAITING, Relaxed);
        self.next += 1;
        self.list.push_back((place, 0, scheduler::current_thread()));
    }

    pub(crate) fn take(&mut self, place: ThreadPlace) -> Option<WordEnd> {
        let record = scheduler::private_word(place);
        let state = record.address_and_state.load(Relaxed);
        if state == 0 {
            return None;
        }
        record.address_and_state.store(0, Relaxed);
        match state & STATE_MASK {
            WAITING => {
                self.list.remove(place, 0);
                None
            }
            CHOSEN => Some(WordEnd::Chosen),
            UNMAPPED => Some(WordEnd::Unmapped),
            _ => panic!("invalid private word wait"),
        }
    }

    pub(crate) fn cancel_wake(&mut self, wake: &WakeWalk) {
        self.cancel(&wake.walk, wake.key.owner());
    }

    pub(in crate::objects) fn cancel(&mut self, walk: &Walk, space: ObjectId) {
        let cursor = walk.cursor_id;
        if cursor != UNSET_CURSOR {
            self.list.take_cursor(cursor, space);
        }
    }

    pub(crate) fn wake_step(&mut self, wake: &mut WakeWalk) -> bool {
        let Key::Private { space, address } = wake.key else {
            panic!("shared wake on a private list");
        };
        self.step((&mut wake.walk, space, CHOSEN), |place, word| {
            let chosen = word == address && !scheduler::is_waiter_marked(place);
            if chosen {
                wake.remaining -= 1;
                wake.woken += 1;
            }
            (chosen, wake.remaining > 0)
        })
    }

    pub(in crate::objects) fn end_step(
        &mut self,
        walk: &mut Walk,
        (space, span): (ObjectId, Span),
    ) -> bool {
        self.step((walk, space, UNMAPPED), |_, address| {
            (span.start() <= address && address < span.end(), true)
        })
    }

    fn step(
        &mut self,
        (walk, space, end): (&mut Walk, ObjectId, u64),
        mut select: impl FnMut(ThreadPlace, u64) -> (bool, bool),
    ) -> bool {
        let mut cursor = if walk.cutoff == 0 {
            walk.cutoff = self.next;
            self.list.head_link()
        } else {
            self.list.take_cursor(walk.cursor_id, space)
        };
        let mut batch = WakeBatch::EMPTY;
        let mut keep_going = true;
        for _ in 0..PART_LIMIT {
            let Some(id) = cursor else { break };
            let (place, _, next) = self.list.entry(id);
            cursor = next;
            if !place.is_user() {
                continue;
            }
            let record = scheduler::private_word(place);
            let address_and_state = record.address_and_state.load(Relaxed);
            debug_assert_eq!(address_and_state & STATE_MASK, WAITING);
            if record.order.load(Relaxed) >= walk.cutoff {
                cursor = None;
                break;
            }
            let (selected, more) = select(place, address_and_state & !STATE_MASK);
            if selected {
                self.list.unlink_id(id);
                record.address_and_state.store(end, Relaxed);
                batch.push(place);
            }
            keep_going = more;
            if !more {
                break;
            }
        }
        let more = if keep_going && let Some(before) = cursor {
            if walk.cursor_id == UNSET_CURSOR {
                walk.cursor_id = WaitList::cursor_id(scheduler::current_place());
            }
            self.list
                .insert_cursor_before((walk.cursor_id, before), space);
            true
        } else {
            false
        };
        batch.flush();
        more
    }
}
