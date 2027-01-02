//! The list of entries at each object, and the calls that change an entry.

use abi::Handle;
use abi::conditions::Conditions;
use object_arena::ObjectId;

use crate::Store;
use crate::set::{Entry, Form, List, Place, Queue, Set, Watch, Watched};
use crate::timer::Timer;

/// Maximum wait-set entries watching one object across all processes (including
/// paused and closed entries), preserving bounded `signal`, `count`, and `forget`.
pub const MAX_OBJECT_WATCHERS: usize = 128;

/// Entry counts observed while walking one object's watcher list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatcherCount {
    pub owner: usize,
    pub total: usize,
}

/// An entry, from outside its set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Link {
    set: ObjectId,
    place: Place,
}

/// The entries that watch one object. Each entry has a handle to it, and goes with
/// that handle, so the object outlives them all.
#[derive(Debug, Default)]
pub struct Watchers {
    first: Option<Link>,
}

const _: () = assert!(size_of::<Watchers>() == 8);

impl Watchers {
    pub const EMPTY: Self = Self { first: None };

    pub const fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    /// The set of the first entry. An object that the kernel gives only one entry has it
    /// there.
    pub fn first_set(&self) -> Option<ObjectId> {
        self.first.map(|link| link.set)
    }
}

/// An entry in the list of an object, which no timer is in.
fn watched<S: Store>(store: &mut S, link: Link) -> Option<&mut Watched> {
    let entry = store.set(link.set).entry_mut(link.place);
    entry.and_then(Entry::watched_mut)
}

/// Adds an entry for an object to the set `id` and returns its number. `holds` says
/// whether one of its conditions holds now. `None` if the set is full.
///
/// It visits two entries.
pub fn add<S: Store>(store: &mut S, id: ObjectId, (watch, holds): (Watch, bool)) -> Option<u64> {
    let set = store.set(id);
    let place = set.store(Form::Object(Watched {
        watch,
        previous: None,
        next: None,
    }))?;
    let number = set.number_at(place);
    let link = Link { set: id, place };

    let next = store.watchers(watch.object).first.replace(link);
    if let Some(next) = next.and_then(|next| watched(store, next)) {
        next.previous = Some(link);
    }
    if let Some(entry) = watched(store, link) {
        entry.next = next;
    }

    arm(store, (link, holds));
    Some(number)
}

/// Adds a timer to the set `id` and returns its number. `None` if the set is full.
///
/// It visits the timers on one way through the heap, which has at most 11 levels.
pub fn add_timer<S: Store>(store: &mut S, id: ObjectId, timer: Timer) -> Option<u64> {
    let set = store.set(id);
    let before = set.first_deadline();
    let place = set.store(Form::Timer(timer))?;
    let number = set.number_at(place);

    if start(set, place, before) {
        store.wake(id);
    }
    Some(number)
}

/// Changes what the entry `number` of the set `id` watches and reports, and arms it
/// again. The object stays the same. `false` if there is no such entry.
///
/// It visits three entries.
///
/// # Panics
///
/// If the object is another one, or the entry is a timer.
pub fn change<S: Store>(
    store: &mut S,
    (id, number): (ObjectId, u64),
    (watch, holds): (Watch, bool),
) -> bool {
    let set = store.set(id);
    let Some(place) = set.place_of(number) else {
        return false;
    };
    set.unqueue(place);
    match set.entry_mut(place).and_then(Entry::watched_mut) {
        Some(entry) if entry.watch.object == watch.object => entry.watch = watch,
        _ => panic!("a change keeps the object of an entry"),
    }

    arm(store, (Link { set: id, place }, holds));
    true
}

/// Gives the timer `number` of the set `id` another key and other times. What was due
/// and is not reported is dropped. `false` if there is no such entry.
///
/// It visits the timers on two ways through the heap, which has at most 11 levels.
///
/// # Panics
///
/// If the entry is one of an object.
pub fn change_timer<S: Store>(store: &mut S, (id, number): (ObjectId, u64), timer: Timer) -> bool {
    let set = store.set(id);
    let Some(place) = set.place_of(number) else {
        return false;
    };
    let before = set.first_deadline();
    set.unqueue(place);
    match set.entry_mut(place).map(|entry| &mut entry.form) {
        Some(Form::Timer(old)) => *old = timer,
        _ => panic!("a change keeps a timer a timer"),
    }

    if start(set, place, before) {
        store.wake(id);
    }
    true
}

/// Starts the timer at `place`, which waits nowhere. Returns whether it is the first
/// one now, and earlier than the first one `before` the call.
///
/// Only then a waiting thread has to look again. No thread waits longer than to the
/// first deadline of its round. The first one can become earlier only here: a timer
/// that a scan has reported had passed that deadline before, and the wait had ended.
fn start(set: &mut Set, place: Place, before: Option<u64>) -> bool {
    set.start_timer(place);
    let first = set.first_deadline();
    first.is_some_and(|first| before.is_none_or(|before| first < before))
}

/// Puts an entry of an object that is on no list on the one for its state.
fn arm<S: Store>(store: &mut S, (link, holds): (Link, bool)) {
    let Some(watch) = watched(store, link).map(|entry| entry.watch) else {
        return;
    };
    let list = match watch.conditions {
        Some(_) if holds => List::Ready,
        Some(_) if watch.is_polled => List::Polled,
        _ => return,
    };

    // A thread that waits for a signal alone would not look at a polled entry.
    store.set(link.set).enqueue(link.place, list);
    store.wake(link.set);
}

/// Removes the entry `number` of the set `id`. `false` if there is none.
///
/// It visits five entries, or the timers on one way through the heap.
pub fn remove<S: Store>(store: &mut S, (id, number): (ObjectId, u64)) -> bool {
    let Some(place) = store.set(id).place_of(number) else {
        return false;
    };

    take_out(store, Link { set: id, place });
    true
}

fn take_out<S: Store>(store: &mut S, link: Link) {
    if let Some(entry) = watched(store, link) {
        let ends = (entry.previous, entry.next);
        let object = entry.watch.object;
        unlink(store, object, ends);
    }
    store.set(link.set).clear(link.place);
}

/// Closes the gap that an entry leaves between its neighbors in the list of `object`.
fn unlink<S: Store>(
    store: &mut S,
    object: ObjectId,
    (previous, next): (Option<Link>, Option<Link>),
) {
    match previous {
        Some(previous) => {
            if let Some(previous) = watched(store, previous) {
                previous.next = next;
            }
        }
        None => {
            store.watchers(object).first = next;
            if next.is_none() {
                store.last_unlinked(object);
            }
        }
    }
    if let Some(next) = next.and_then(|next| watched(store, next)) {
        next.previous = previous;
    }
}

/// Calls `each` for every entry that watches `object`. It can remove that entry.
fn walk<S: Store>(store: &mut S, object: ObjectId, mut each: impl FnMut(&mut S, Link)) {
    let mut next = store.watchers(object).first;
    while let Some(link) = next {
        next = watched(store, link).and_then(|entry| entry.next);
        each(store, link);
    }
}

/// Removes the entries of the process `owner` that watch `object` through `handle`,
/// which leaves its table in this hold. Also from closed sets.
///
/// It visits every entry that watches the object.
pub fn forget<S: Store>(store: &mut S, owner: ObjectId, (handle, object): (Handle, ObjectId)) {
    walk(store, object, |store, link| {
        let is_owned = store.set(link.set).owner() == owner;
        if is_owned && watched(store, link).is_some_and(|entry| entry.watch.handle == handle) {
            take_out(store, link);
        }
    });
}

/// Counts entries of `owner` and all entries watching `object` (including
/// paused and closed sets) in one walk.
pub fn count<S: Store>(store: &mut S, owner: ObjectId, object: ObjectId) -> WatcherCount {
    let mut counts = WatcherCount { owner: 0, total: 0 };
    walk(store, object, |store, link| {
        counts.owner += usize::from(store.set(link.set).owner() == owner);
        counts.total += 1;
    });
    counts
}

/// One of `conditions` of `object` can have become true. Puts the entries that watch
/// it on the ready lists of their sets, and wakes those sets. An entry that is on
/// the list has woken them before.
///
/// It visits every entry that watches the object.
pub fn signal<S: Store>(store: &mut S, object: ObjectId, conditions: Conditions) {
    walk(store, object, |store, link| {
        let set = store.set(link.set);
        let is_news = !set.is_closed()
            && set.entry(link.place).is_some_and(|entry| {
                let watched = entry.watched().and_then(|entry| entry.watch.conditions);
                entry.queue != Queue::In(List::Ready)
                    && watched.is_some_and(|watched| watched.intersects(conditions))
            });
        if is_news {
            set.unqueue(link.place);
            set.enqueue(link.place, List::Ready);
            store.wake(link.set);
        }
    });
}

/// Takes at most `slots` slots off the closed set `id`, with the entries in them.
/// Returns whether none is left.
///
/// # Panics
///
/// If the set is not closed.
pub fn take_apart<S: Store>(store: &mut S, id: ObjectId, slots: usize) -> bool {
    assert!(store.set(id).is_closed(), "an open set is taken apart");

    for _ in 0..slots {
        let Some(slot) = store.set(id).pop() else {
            return true;
        };
        if let Some(Form::Object(entry)) = slot.map(|entry| entry.form) {
            unlink(store, entry.watch.object, (entry.previous, entry.next));
        }
    }
    store.set(id).is_bare()
}
