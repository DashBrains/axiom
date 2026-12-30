//! The list of entries at each object, and what changes it.

use abi::Handle;
use abi::conditions::Conditions;
use object_arena::ObjectId;

use crate::Store;
use crate::set::{Entry, Place, Queue, Watch};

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
}

fn entry<S: Store>(store: &mut S, link: Link) -> Option<&mut Entry> {
    store.set(link.set).entry_mut(link.place)
}

/// Adds an entry to the set `id` and returns its number. `holds` says whether one of
/// its conditions holds now. `None` if the set is full.
///
/// It visits two entries.
pub fn add<S: Store>(store: &mut S, id: ObjectId, (watch, holds): (Watch, bool)) -> Option<u64> {
    let set = store.set(id);
    let place = set.store(watch)?;
    let number = set.number_at(place);
    let link = Link { set: id, place };

    let next = store.watchers(watch.object).first.replace(link);
    if let Some(next) = next.and_then(|next| entry(store, next)) {
        next.previous = Some(link);
    }
    if let Some(entry) = entry(store, link) {
        entry.next = next;
    }

    arm(store, (link, holds));
    Some(number)
}

/// Changes what the entry `number` of the set `id` watches and reports, and arms it
/// again. The object stays the same. `false` if there is no such entry.
///
/// It visits three entries.
///
/// # Panics
///
/// If the object is another one.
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
    if let Some(entry) = set.entry_mut(place) {
        assert_eq!(
            entry.watch.object, watch.object,
            "a change keeps the object"
        );
        entry.watch = watch;
    }

    arm(store, (Link { set: id, place }, holds));
    true
}

/// Puts an entry that is in no queue into the one for its state.
fn arm<S: Store>(store: &mut S, (link, holds): (Link, bool)) {
    let set = store.set(link.set);
    let Some(watch) = set.entry(link.place).map(|entry| entry.watch) else {
        return;
    };
    let queue = match watch.conditions {
        Some(_) if holds => Queue::Ready,
        Some(_) if watch.is_polled => Queue::Polled,
        _ => return,
    };

    // A thread that waits for a signal alone would not look at a polled entry.
    set.enqueue(link.place, queue);
    store.wake(link.set);
}

/// Removes the entry `number` of the set `id`. `false` if there is none.
///
/// It visits five entries.
pub fn remove<S: Store>(store: &mut S, (id, number): (ObjectId, u64)) -> bool {
    let Some(place) = store.set(id).place_of(number) else {
        return false;
    };

    take_out(store, Link { set: id, place });
    true
}

fn take_out<S: Store>(store: &mut S, link: Link) {
    if let Some(entry) = entry(store, link) {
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
            if let Some(previous) = entry(store, previous) {
                previous.next = next;
            }
        }
        None => store.watchers(object).first = next,
    }
    if let Some(next) = next.and_then(|next| entry(store, next)) {
        next.previous = previous;
    }
}

/// Calls `each` for every entry that watches `object`. It can remove that entry.
fn walk<S: Store>(store: &mut S, object: ObjectId, mut each: impl FnMut(&mut S, Link)) {
    let mut next = store.watchers(object).first;
    while let Some(link) = next {
        next = entry(store, link).and_then(|entry| entry.next);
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
        if is_owned && entry(store, link).is_some_and(|entry| entry.watch.handle == handle) {
            take_out(store, link);
        }
    });
}

/// How many entries the sets of the process `owner` have for `object`.
///
/// It visits every entry that watches the object.
pub fn count<S: Store>(store: &mut S, owner: ObjectId, object: ObjectId) -> usize {
    let mut count = 0;
    walk(store, object, |store, link| {
        count += usize::from(store.set(link.set).owner() == owner);
    });
    count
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
                let watched = entry.watch.conditions;
                entry.queue != Queue::Ready
                    && watched.is_some_and(|watched| watched.intersects(conditions))
            });
        if is_news {
            set.unqueue(link.place);
            set.enqueue(link.place, Queue::Ready);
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
        if let Some(entry) = slot {
            unlink(store, entry.watch.object, (entry.previous, entry.next));
        }
    }
    store.set(id).is_bare()
}
