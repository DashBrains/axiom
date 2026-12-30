//! One wait for many objects (ADR 0061). The calls are provisional: a program
//! that uses them runs only on a kernel of the ABI version it was built for.

use abi::conditions::Conditions;
use abi::wait_set::{ONCE, SetEntry, SetEvent};
use abi::{AxiomError, Handle, syscall as numbers};

use crate::{Deadline, OwnedHandle, address, address_mut, count_from, handle_from, raw, syscall};

/// A set of entries, each of which watches one object of this program. Dropping it
/// removes them all. Several threads can use one set at the same time.
#[derive(Debug)]
pub struct WaitSet {
    handle: OwnedHandle,
}

/// An entry of a set: the set, its number there, and the handle that it was added
/// with. It is of no use for another set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WaitEntry {
    set: Handle,
    number: u64,
    object: Handle,
}

impl WaitEntry {
    /// A set never gives out the same number twice, so an old event never looks like
    /// one of a new entry. Two sets can have the same numbers.
    pub const fn number(&self) -> u64 {
        self.number
    }
}

/// What an entry watches and reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Interest {
    /// Any value. Each event of the entry has it.
    pub key: u64,
    /// `None` pauses the entry: it reports nothing before a change.
    pub conditions: Option<Conditions>,
    /// Pauses the entry after one event, until [`WaitSet::change`] arms it again. So
    /// one of several threads handles what has happened.
    pub is_once: bool,
}

/// One entry for which a watched condition holds. [`WaitSet::wait`] fills an array of
/// them, which starts out with the default.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Event(SetEvent);

impl Event {
    /// The key of the entry, as in [`Interest::key`].
    pub const fn key(&self) -> u64 {
        self.0.key
    }

    /// The number of the entry, as in [`WaitEntry::number`].
    pub const fn entry(&self) -> u64 {
        self.0.entry
    }

    /// Whether the entry watches this condition and it held at the wait. As for
    /// [`object_wait`](crate::object_wait), this is a hint.
    pub const fn holds(&self, condition: Conditions) -> bool {
        self.0.conditions & condition.bits() == condition.bits()
    }
}

impl WaitSet {
    /// Creates a set with room for `capacity` entries, from 1 to
    /// [`MAX_CAPACITY`](abi::wait_set::MAX_CAPACITY).
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for another capacity, and `OutOfMemory` if the sets of this
    /// program or of all programs have no room left for so many entries.
    pub fn new(capacity: u16) -> Result<Self, AxiomError> {
        let handle = syscall(numbers::WAIT_SET_CREATE, [capacity.into(), 0, 0, 0, 0])
            .and_then(handle_from)?;
        Ok(Self {
            handle: OwnedHandle::adopt(handle),
        })
    }

    /// Watches the object. If a condition holds already, the next wait reports it.
    /// Each condition needs its own right, see [`Conditions`].
    ///
    /// The entry goes without an event when the program closes or moves `object`,
    /// also if it has another handle to the same object.
    ///
    /// # Errors
    ///
    /// `OutOfMemory` if the set is full, or if this program has
    /// [`OBJECT_ENTRIES`](abi::wait_set::OBJECT_ENTRIES) entries for the object
    /// already. `WrongKind` for an object without conditions, `Unsupported` for a
    /// condition that the object does not have, and `InvalidArgument` for the calling
    /// thread itself.
    pub fn add(&self, object: Handle, interest: Interest) -> Result<WaitEntry, AxiomError> {
        let set = self.handle.as_handle()?;

        syscall(
            numbers::WAIT_SET_ADD,
            [raw(set), address(&[record(object, interest)]), 0, 0, 0],
        )
        .map(|number| WaitEntry {
            set,
            number,
            object,
        })
    }

    /// Changes what the entry watches and reports, and arms it again. If a condition
    /// holds already, the next wait reports it.
    ///
    /// # Errors
    ///
    /// The errors of [`add`](Self::add) except `OutOfMemory`, `InvalidArgument` for an
    /// entry of another set, and `NotFound` if the entry is gone.
    pub fn change(&self, entry: WaitEntry, interest: Interest) -> Result<(), AxiomError> {
        let record = [record(entry.object, interest)];
        syscall(
            numbers::WAIT_SET_CHANGE,
            [self.raw_of(entry)?, entry.number, address(&record), 0, 0],
        )
        .map(|_| ())
    }

    /// Removes an entry. No later wait reports it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for an entry of another set, and `NotFound` if the entry is
    /// gone.
    pub fn remove(&self, entry: WaitEntry) -> Result<(), AxiomError> {
        syscall(
            numbers::WAIT_SET_REMOVE,
            [self.raw_of(entry)?, entry.number, 0, 0, 0],
        )
        .map(|_| ())
    }

    /// Blocks until an entry has something to report, and returns as many events as
    /// there are and fit in `events`, which has from 1 to
    /// [`MAX_EVENTS`](abi::wait_set::MAX_EVENTS) places. The events that do not fit
    /// come first in the next wait.
    ///
    /// # Errors
    ///
    /// `TimedOut` if there is no event at the deadline, `InvalidHandle` if another
    /// thread closes the set, and `InvalidArgument` for an array of another length.
    pub fn wait<'a>(
        &self,
        events: &'a mut [Event],
        deadline: Deadline,
    ) -> Result<&'a [Event], AxiomError> {
        let places = crate::word(events.len());
        let count = syscall(
            numbers::WAIT_SET_WAIT,
            [
                self.raw()?,
                address_mut(events),
                places,
                deadline.to_raw(),
                0,
            ],
        )
        .and_then(count_from)?;

        events.get(..count).ok_or(AxiomError::InvalidArgument)
    }

    fn raw(&self) -> Result<u64, AxiomError> {
        self.handle.as_handle().map(raw)
    }

    /// The set, for a call about its `entry`.
    fn raw_of(&self, entry: WaitEntry) -> Result<u64, AxiomError> {
        let set = self.handle.as_handle()?;
        if entry.set != set {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(raw(set))
    }
}

fn record(object: Handle, interest: Interest) -> SetEntry {
    let Interest {
        key,
        conditions,
        is_once,
    } = interest;
    SetEntry {
        handle: raw(object),
        key,
        conditions: conditions.map_or(0, Conditions::bits),
        flags: if is_once { ONCE } else { 0 },
        ..SetEntry::default()
    }
}
