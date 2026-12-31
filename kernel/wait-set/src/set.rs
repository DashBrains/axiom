//! One set: its slots, and the lists that are linked through them.

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::num::NonZeroU16;

use abi::Handle;
use abi::conditions::Conditions;
use object_arena::ObjectId;

use crate::watchers::Link;

/// The most entries of one set.
pub const MAX_CAPACITY: u16 = abi::wait_set::MAX_CAPACITY;
/// The bits of an entry number that name its slot.
const SLOT_BITS: u32 = MAX_CAPACITY.trailing_zeros();

const _: () = assert!(MAX_CAPACITY.is_power_of_two());

/// What an entry watches, and what it reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watch {
    /// The handle through which the process of the set names the object.
    pub handle: Handle,
    pub object: ObjectId,
    pub key: u64,
    /// `None` pauses the entry.
    pub conditions: Option<Conditions>,
    /// Pauses the entry with its first report.
    pub is_once: bool,
    /// The object gives no signal, so every scan looks at it.
    pub is_polled: bool,
}

/// A slot of a set, by its index plus one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Place(NonZeroU16);

impl Place {
    fn at(index: usize) -> Option<Self> {
        let number = u16::try_from(index).ok()?.checked_add(1)?;
        NonZeroU16::new(number).map(Self)
    }

    fn index(self) -> usize {
        usize::from(self.0.get()) - 1
    }
}

/// The list in which an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Queue {
    /// None. It is paused, or nothing has happened for it.
    Nowhere,
    Ready,
    Polled,
}

pub(crate) struct Entry {
    number: u64,
    pub(crate) watch: Watch,
    pub(crate) queue: Queue,
    /// The neighbors in its queue.
    pub(crate) before: Option<Place>,
    after: Option<Place>,
    /// The neighbors in the list of its object.
    pub(crate) previous: Option<Link>,
    pub(crate) next: Option<Link>,
}

enum Slot {
    Free { next: Option<Place> },
    Used(Entry),
}

// 8,192 entries are the most that the kernel allows, and 512 KiB of its heap is
// their share.
const _: () = assert!(size_of::<Slot>() <= 64);

/// A list of entries of one set, linked through them.
#[derive(Clone, Copy, Debug, Default)]
struct Ends {
    first: Option<Place>,
    last: Option<Place>,
}

/// The entries of a wait set.
pub struct Set {
    slots: Vec<Slot>,
    capacity: u16,
    /// The first of the slots whose entry was removed.
    free: Option<Place>,
    /// Adds so far.
    adds: u64,
    ready: Ends,
    polled: Ends,
    owner: ObjectId,
    is_closed: bool,
}

impl Set {
    /// A set of the process `owner` with the memory for `capacity` entries, which is
    /// at most [`MAX_CAPACITY`].
    ///
    /// # Errors
    ///
    /// Without room for them on the heap.
    pub fn new(owner: ObjectId, capacity: u16) -> Result<Self, TryReserveError> {
        let capacity = capacity.min(MAX_CAPACITY);
        let mut slots = Vec::new();
        slots.try_reserve_exact(usize::from(capacity))?;
        Ok(Self {
            slots,
            capacity,
            free: None,
            adds: 0,
            ready: Ends::default(),
            polled: Ends::default(),
            owner,
            is_closed: false,
        })
    }

    pub const fn owner(&self) -> ObjectId {
        self.owner
    }

    pub const fn capacity(&self) -> u16 {
        self.capacity
    }

    /// Whether [`add`](crate::add) would find no slot.
    pub fn is_full(&self) -> bool {
        self.free.is_none() && self.slots.len() >= usize::from(self.capacity)
    }

    /// Whether an entry is on the ready list.
    pub const fn has_ready(&self) -> bool {
        self.ready.first.is_some()
    }

    /// Whether an armed entry gives no signal, so that a thread cannot wait for one.
    pub const fn has_polled(&self) -> bool {
        self.polled.first.is_some()
    }

    /// Closes the set: no signal reaches its entries any more, and nothing is added.
    /// [`take_apart`](crate::take_apart) removes them.
    pub const fn close(&mut self) {
        self.is_closed = true;
    }

    pub const fn is_closed(&self) -> bool {
        self.is_closed
    }

    /// What the entry `number` watches. `None` if it does not exist any more.
    pub fn watch(&self, number: u64) -> Option<Watch> {
        self.entry(self.place_of(number)?).map(|entry| entry.watch)
    }

    /// The place of the entry `number`.
    pub(crate) fn place_of(&self, number: u64) -> Option<Place> {
        let slot = number & (u64::from(MAX_CAPACITY) - 1);
        let place = Place::at(usize::try_from(slot).ok()?)?;
        (self.entry(place)?.number == number).then_some(place)
    }

    pub(crate) fn number_at(&self, place: Place) -> u64 {
        self.entry(place).map_or(0, |entry| entry.number)
    }

    pub(crate) fn entry(&self, place: Place) -> Option<&Entry> {
        match self.slots.get(place.index())? {
            Slot::Used(entry) => Some(entry),
            Slot::Free { .. } => None,
        }
    }

    pub(crate) fn entry_mut(&mut self, place: Place) -> Option<&mut Entry> {
        match self.slots.get_mut(place.index())? {
            Slot::Used(entry) => Some(entry),
            Slot::Free { .. } => None,
        }
    }

    /// Stores a new entry, which is in no list. `None` if the set is full or closed.
    pub(crate) fn store(&mut self, watch: Watch) -> Option<Place> {
        if self.is_closed || self.is_full() {
            return None;
        }

        let place = self.free.or_else(|| Place::at(self.slots.len()))?;
        self.adds += 1;
        let slot = Slot::Used(Entry {
            number: (self.adds << SLOT_BITS) | place.index() as u64,
            watch,
            queue: Queue::Nowhere,
            before: None,
            after: None,
            previous: None,
            next: None,
        });
        match self.slots.get_mut(place.index()) {
            Some(free) => {
                if let Slot::Free { next } = *free {
                    self.free = next;
                }
                *free = slot;
            }
            // Within the reserved memory.
            None => self.slots.push(slot),
        }
        Some(place)
    }

    /// Frees the slot at `place`. The entry is in no list of an object any more.
    pub(crate) fn clear(&mut self, place: Place) {
        self.unqueue(place);
        let next = self.free;
        if let Some(slot) = self.slots.get_mut(place.index()) {
            *slot = Slot::Free { next };
            self.free = Some(place);
        }
    }

    /// Takes the last slot off a closed set: `None` if there is none, and otherwise
    /// the entry in it. The lists through the slots are not used any more.
    pub(crate) fn pop(&mut self) -> Option<Option<Entry>> {
        Some(match self.slots.pop()? {
            Slot::Used(entry) => Some(entry),
            Slot::Free { .. } => None,
        })
    }

    /// Whether no slot is left.
    pub(crate) fn is_bare(&self) -> bool {
        self.slots.is_empty()
    }

    pub(crate) const fn first_ready(&self) -> Option<Place> {
        self.ready.first
    }

    pub(crate) const fn last_ready(&self) -> Option<Place> {
        self.ready.last
    }

    pub(crate) const fn first_polled(&self) -> Option<Place> {
        self.polled.first
    }

    fn ends(&mut self, queue: Queue) -> Option<&mut Ends> {
        match queue {
            Queue::Nowhere => None,
            Queue::Ready => Some(&mut self.ready),
            Queue::Polled => Some(&mut self.polled),
        }
    }

    /// Puts the entry at `place`, which is in no queue, at the end of `queue`.
    pub(crate) fn enqueue(&mut self, place: Place, queue: Queue) {
        let Some(ends) = self.ends(queue) else {
            return;
        };
        let last = ends.last.replace(place);
        if last.is_none() {
            ends.first = Some(place);
        }

        if let Some(last) = last.and_then(|last| self.entry_mut(last)) {
            last.after = Some(place);
        }
        if let Some(entry) = self.entry_mut(place) {
            entry.queue = queue;
            entry.before = last;
            entry.after = None;
        }
    }

    /// Takes the entry at `place` out of its queue, if it is in one.
    pub(crate) fn unqueue(&mut self, place: Place) {
        // The slots of a closed set go one by one, and nobody reads its queues.
        if self.is_closed {
            return;
        }
        let Some(entry) = self.entry_mut(place) else {
            return;
        };
        let (queue, before, after) = (entry.queue, entry.before.take(), entry.after.take());
        entry.queue = Queue::Nowhere;
        let Some(ends) = self.ends(queue) else {
            return;
        };

        if before.is_none() {
            ends.first = after;
        }
        if after.is_none() {
            ends.last = before;
        }
        if let Some(before) = before.and_then(|before| self.entry_mut(before)) {
            before.after = after;
        }
        if let Some(after) = after.and_then(|after| self.entry_mut(after)) {
            after.before = before;
        }
    }
}
