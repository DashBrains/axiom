//! One wait for many objects and timers (ADR 0061). The calls are provisional: a program
//! that uses them runs only on a kernel of the ABI version it was built for.

use core::time::Duration;

use abi::conditions::Conditions;
use abi::wait_set::{ONCE, SetEntry, SetEvent, TIMER};
use abi::{AxiomError, Handle, syscall as numbers};

use crate::{Deadline, OwnedHandle, address, address_mut, count_from, handle_from, raw, syscall};

/// A set of entries, each of which watches one object of this program or is a timer.
/// Dropping it removes them all. Several threads can use one set at the same time.
#[derive(Debug)]
pub struct WaitSet {
    handle: OwnedHandle,
}

/// An entry for an object: the set, its number there, and the handle that it was added
/// with. It is of no use for another set. A timer is a [`TimerEntry`], so neither can
/// take the place of the other.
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

/// A timer in a set: the set, and the number of the timer there. It is of no use for
/// another set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimerEntry {
    set: Handle,
    number: u64,
}

impl TimerEntry {
    /// As [`WaitEntry::number`]. No two entries of a set have the same number, also
    /// not a timer and one of an object. Two sets can have the same numbers.
    pub const fn number(&self) -> u64 {
        self.number
    }
}

/// When a timer is due. It has one event for all the times since the last one, however
/// late the program is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timer {
    /// Any value. Each event of the timer has it.
    pub key: u64,
    /// The first time. With [`Deadline::PASSED`] it is due at once, and with
    /// [`Deadline::NEVER`] only after a change. The times of a period count from here, so
    /// with [`Deadline::PASSED`] they count from the start of the clock. Use
    /// [`Deadline::after`] for one that starts now.
    pub first: Deadline,
    /// The time from one to the next. They stay on this grid, so an event that comes
    /// late does not move those after it. [`Duration::ZERO`] is a timer that is due
    /// once, until [`WaitSet::change_timer`] starts it again. A time that the clock
    /// cannot reach never comes.
    pub period: Duration,
}

/// What an entry for an object watches and reports.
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

/// One entry for which a watched condition holds, or a timer that was due.
/// [`WaitSet::wait`] fills an array of them, which starts out with the default.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Event(SetEvent);

impl Event {
    /// The key of the entry, as in [`Interest::key`] and [`Timer::key`].
    pub const fn key(&self) -> u64 {
        self.0.key
    }

    /// The number of the entry, as in [`WaitEntry::number`] and
    /// [`TimerEntry::number`].
    pub const fn entry(&self) -> u64 {
        self.0.entry
    }

    /// Whether the entry watches this condition and it held at the wait. As for
    /// [`object_wait`](crate::object_wait), this is a hint.
    pub const fn holds(&self, condition: Conditions) -> bool {
        self.0.conditions & condition.bits() == condition.bits()
    }

    /// How many times a timer was due since its last event: at least 1. `None` for an
    /// entry of an object.
    pub const fn times_due(&self) -> Option<u64> {
        if self.0.conditions == TIMER {
            Some(self.0.value)
        } else {
            None
        }
    }

    /// How many deliveries an interrupt has counted. Give the number to
    /// [`interrupt_wait`](crate::interrupt_wait) after the work. 0 for a timer, for every
    /// other object, and for an interrupt whose device is not running any more. The next
    /// `interrupt_wait` returns `NotFound` then. Remove the entry or close the interrupt,
    /// because from then on every wait reports it and returns at once.
    pub const fn deliveries(&self) -> u64 {
        if self.0.conditions == TIMER {
            0
        } else {
            self.0.value
        }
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
    /// An interrupt of a device has one entry at most. While it has one, only
    /// [`interrupt_wait`](crate::interrupt_wait) with [`Deadline::PASSED`] works, which
    /// acknowledges the deliveries of the last event.
    ///
    /// # Errors
    ///
    /// `OutOfMemory` if the set is full, or if this program has
    /// [`OBJECT_ENTRIES`](abi::wait_set::OBJECT_ENTRIES) entries for the object
    /// already. `WrongKind` for an object without conditions, `Unsupported` for a
    /// condition that the object does not have, and `InvalidArgument` for the calling
    /// thread itself. `Busy` for an interrupt that has an entry, or for which a thread
    /// waits.
    pub fn add(&self, object: Handle, interest: Interest) -> Result<WaitEntry, AxiomError> {
        let set = self.handle.as_handle()?;

        self.add_record(record(object, interest))
            .map(|number| WaitEntry {
                set,
                number,
                object,
            })
    }

    /// Adds a timer. It needs no object and no handle.
    ///
    /// # Errors
    ///
    /// `OutOfMemory` if the set is full.
    pub fn add_timer(&self, timer: Timer) -> Result<TimerEntry, AxiomError> {
        let set = self.handle.as_handle()?;

        self.add_record(timer_record(timer))
            .map(|number| TimerEntry { set, number })
    }

    /// Changes what the entry watches and reports, and arms it again. If a condition
    /// holds already, the next wait reports it.
    ///
    /// # Errors
    ///
    /// The errors of [`add`](Self::add) except `OutOfMemory` and `Busy`, `InvalidArgument` for an
    /// entry of another set, and `NotFound` if the entry is gone.
    pub fn change(&self, entry: WaitEntry, interest: Interest) -> Result<(), AxiomError> {
        change_record(
            self.raw_of(entry.set)?,
            entry.number,
            record(entry.object, interest),
        )
    }

    /// Gives a timer another key and other times. No later wait reports a time from
    /// before, also not one that has passed without an event.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a timer of another set, and `NotFound` if the timer is
    /// gone.
    pub fn change_timer(&self, entry: TimerEntry, timer: Timer) -> Result<(), AxiomError> {
        change_record(self.raw_of(entry.set)?, entry.number, timer_record(timer))
    }

    /// Removes an entry. No later wait reports it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for an entry of another set, and `NotFound` if the entry is
    /// gone.
    pub fn remove(&self, entry: WaitEntry) -> Result<(), AxiomError> {
        remove_number(self.raw_of(entry.set)?, entry.number)
    }

    /// Removes a timer. No later wait reports it, also not if it was due before.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a timer of another set, and `NotFound` if the timer is
    /// gone.
    pub fn remove_timer(&self, entry: TimerEntry) -> Result<(), AxiomError> {
        remove_number(self.raw_of(entry.set)?, entry.number)
    }

    /// Blocks until an entry has something to report, and returns as many events as
    /// there are and fit in `events`, which has from 1 to
    /// [`MAX_EVENTS`](abi::wait_set::MAX_EVENTS) places. The events that do not fit
    /// come first in the next wait.
    ///
    /// # Errors
    ///
    /// `TimedOut` if there is no event at the deadline, and `InvalidArgument` for an array
    /// of another length.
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

    fn add_record(&self, record: SetEntry) -> Result<u64, AxiomError> {
        syscall(
            numbers::WAIT_SET_ADD,
            [self.raw()?, address(&[record]), 0, 0, 0],
        )
    }

    fn raw(&self) -> Result<u64, AxiomError> {
        self.handle.as_handle().map(raw)
    }

    /// The set, for a call about an entry that is in the set `owner`.
    fn raw_of(&self, owner: Handle) -> Result<u64, AxiomError> {
        let set = self.handle.as_handle()?;
        if owner != set {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(raw(set))
    }
}

fn change_record(set: u64, number: u64, record: SetEntry) -> Result<(), AxiomError> {
    syscall(
        numbers::WAIT_SET_CHANGE,
        [set, number, address(&[record]), 0, 0],
    )
    .map(|_| ())
}

fn remove_number(set: u64, number: u64) -> Result<(), AxiomError> {
    syscall(numbers::WAIT_SET_REMOVE, [set, number, 0, 0, 0]).map(|_| ())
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

fn timer_record(timer: Timer) -> SetEntry {
    let Timer { key, first, period } = timer;
    SetEntry {
        key,
        conditions: TIMER,
        deadline: first.to_raw(),
        // The next time after a longer period does not fit the clock either.
        period: u64::try_from(period.as_nanos()).unwrap_or(u64::MAX),
        ..SetEntry::default()
    }
}
