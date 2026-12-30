//! How a wait looks at the ready list.

use abi::conditions::Conditions;
use object_arena::ObjectId;

use crate::Store;
use crate::set::{Place, Queue, Set, Watch};

/// The most entries that one scan looks at.
pub const SCAN_LOOKS: usize = 128;

/// An entry that is ready, at the front of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub key: u64,
    /// The number of the entry.
    pub entry: u64,
    /// The watched conditions that hold.
    pub conditions: Conditions,
}

/// One walk over the ready list, in one hold.
///
/// It ends behind the entry that was the last one at its start. Those that it has
/// reported go behind that one, so each is reported once at most, and the next scan
/// starts with the others.
pub struct Scan {
    set: ObjectId,
    /// Where the scan ends. `None` once it is there.
    last: Option<Place>,
    looks: usize,
}

impl Scan {
    /// Starts a scan of the set `id`. The polled entries join the end of the list.
    pub fn start<S: Store>(store: &mut S, id: ObjectId) -> Self {
        let set = store.set(id);
        while let Some(place) = set.first_polled() {
            set.unqueue(place);
            set.enqueue(place, Queue::Ready);
        }

        Self {
            set: id,
            last: set.last_ready(),
            looks: 0,
        }
    }

    /// The next entry for which `look` finds a condition that holds. It stays at the
    /// front until [`report`](Self::report). The entries before it leave the list.
    /// `None` at the end of the scan.
    pub fn find<S: Store>(
        &mut self,
        store: &mut S,
        mut look: impl FnMut(&mut S, Watch) -> Option<Conditions>,
    ) -> Option<Found> {
        while self.last.is_some() && self.looks < SCAN_LOOKS {
            let set = store.set(self.set);
            let place = set.first_ready()?;
            let entry = set.number_at(place);
            let watch = set.entry(place)?.watch;
            self.looks += 1;
            if let Some(conditions) = look(store, watch) {
                return Some(Found {
                    key: watch.key,
                    entry,
                    conditions,
                });
            }

            let set = store.set(self.set);
            self.leave(set, place);
            if watch.is_polled {
                set.enqueue(place, Queue::Polled);
            }
        }
        None
    }

    /// Takes the entry that [`find`](Self::find) has returned off the front. One that
    /// reports only once is paused, and any other joins the end of the list.
    pub fn report<S: Store>(&mut self, store: &mut S) {
        let set = store.set(self.set);
        let Some(place) = set.first_ready() else {
            return;
        };

        self.leave(set, place);
        let is_once = set.entry_mut(place).is_some_and(|entry| {
            if entry.watch.is_once {
                entry.watch.conditions = None;
            }
            entry.watch.is_once
        });
        if !is_once {
            set.enqueue(place, Queue::Ready);
        }
    }

    fn leave(&mut self, set: &mut Set, place: Place) {
        set.unqueue(place);
        if self.last == Some(place) {
            self.last = None;
        }
    }
}
