//! How a wait looks at the ready list.

use abi::conditions::Conditions;
use object_arena::ObjectId;

use crate::Store;
use crate::set::{Form, List, Place, Set, Source, Watch};

/// The most entries that one scan looks at. A timer that it moves to the ready list
/// counts as one look, and again when its turn on the list comes.
pub const SCAN_LOOKS: usize = 128;

/// An entry that is ready, at the front of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub key: u64,
    /// The number of the entry.
    pub entry: u64,
    pub news: News,
}

/// Why an entry is ready.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum News {
    /// The watched conditions of the object that hold.
    Holds {
        object: ObjectId,
        conditions: Conditions,
    },
    /// How many times a timer was due since its last report.
    Due(u64),
}

/// One walk over the ready list, in one hold.
///
/// It ends behind the entry that was the last one at its start. Those that it has
/// reported go behind that one, so each is reported once at most, and the next scan
/// starts with the others.
pub struct Scan {
    set: ObjectId,
    /// The time of the whole scan, in nanoseconds of the monotonic clock.
    now: u64,
    /// Where the scan ends. `None` once it is there.
    last: Option<Place>,
    pub(crate) looks: usize,
}

impl Scan {
    /// Starts a scan of the set `id` at the time `now`. The polled entries join the
    /// end of the list, and then the timers that are due, by deadline. Those that are
    /// too many for one scan come first in the next one.
    pub fn start<S: Store>(store: &mut S, (id, now): (ObjectId, u64)) -> Self {
        let set = store.set(id);
        while let Some(place) = set.first_polled() {
            set.unqueue(place);
            set.enqueue(place, List::Ready);
        }
        let mut looks = 0;
        while looks < SCAN_LOOKS && set.ready_next_timer(now) {
            looks += 1;
        }

        Self {
            set: id,
            now,
            last: set.last_ready(),
            looks,
        }
    }

    /// The next entry that has something to report. For an object, `look` finds the
    /// conditions that hold. The entry stays at the front until
    /// [`report`](Self::report). The entries before it leave the list. `None` at the
    /// end of the scan.
    pub fn find<S: Store>(
        &mut self,
        store: &mut S,
        mut look: impl FnMut(&mut S, Watch) -> Option<Conditions>,
    ) -> Option<Found> {
        while self.last.is_some() && self.looks < SCAN_LOOKS {
            let set = store.set(self.set);
            let place = set.first_ready()?;
            let entry = set.number_at(place);
            let source = set.entry(place)?.source();
            self.looks += 1;
            let watch = match source {
                Source::Object(watch) => watch,
                // The time of a timer on the list has passed, and stays so.
                Source::Timer(timer) => {
                    return Some(Found {
                        key: timer.key,
                        entry,
                        news: News::Due(timer.times(self.now)),
                    });
                }
            };
            if let Some(conditions) = look(store, watch) {
                return Some(Found {
                    key: watch.key,
                    entry,
                    news: News::Holds {
                        object: watch.object,
                        conditions,
                    },
                });
            }

            let set = store.set(self.set);
            self.leave(set, place);
            if watch.is_polled {
                set.enqueue(place, List::Polled);
            }
        }
        None
    }

    /// Takes the entry that [`find`](Self::find) has returned off the front. An object
    /// joins the end of the list, or is paused if it reports only once. A timer waits
    /// for its next time.
    pub fn report<S: Store>(&mut self, store: &mut S) {
        let set = store.set(self.set);
        let Some(place) = set.first_ready() else {
            return;
        };

        self.leave(set, place);
        match set.entry_mut(place).map(|entry| &mut entry.form) {
            Some(Form::Object(entry)) if entry.watch.is_once => entry.watch.conditions = None,
            Some(Form::Object(_)) => set.enqueue(place, List::Ready),
            Some(Form::Timer(timer)) => {
                *timer = timer.after_report(self.now);
                set.start_timer(place);
            }
            None => {}
        }
    }

    fn leave(&mut self, set: &mut Set, place: Place) {
        set.unqueue(place);
        if self.last == Some(place) {
            self.last = None;
        }
    }
}
