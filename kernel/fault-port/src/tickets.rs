//! The count of tickets.

use core::num::NonZeroU64;

use crate::operations::is_open;
use crate::records::{PortId, Records, Report, ThreadId, port, port_mut, stand_mut};

/// Gives out tickets. The system has one, because a ticket is never used again
/// until it restarts.
///
/// A ticket is a count with the place of the thread below it. So the thread of a
/// ticket is found without a search, and tickets rise.
#[derive(Debug)]
pub struct Tickets {
    /// The count of the next ticket, from 1.
    next: u64,
}

/// What a port has for a handler.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Delivery {
    /// The report of this thread, which was the first in line.
    Deliver {
        thread: ThreadId,
        ticket: NonZeroU64,
    },
    /// No report waits.
    Empty,
    /// The last ticket was given out. The report stays at the port.
    NoTicket,
}

impl Tickets {
    pub const fn new() -> Self {
        Self { next: 1 }
    }

    /// The tests say where the count is, and compute its end themselves.
    #[cfg(test)]
    pub(crate) const fn starting_at(next: u64) -> Self {
        Self { next }
    }

    /// Delivers the first report that waits at a port. One that is not open is empty.
    ///
    /// # Panics
    ///
    /// If a number has no record, or the place of a thread needs more bits than
    /// [`Records::PLACE_BITS`].
    pub fn receive<R: Records>(&mut self, records: &mut R, port_id: PortId) -> Delivery {
        if !is_open(records, port_id) {
            return Delivery::Empty;
        }
        let Some(thread) = port(records, port_id).first_waiting else {
            return Delivery::Empty;
        };
        let Some(ticket) = self.take::<R>(thread) else {
            return Delivery::NoTicket;
        };

        let stand = stand_mut(records, thread);
        stand.report = Report::Delivered(ticket);
        let next = stand.at_port.next;
        port_mut(records, port_id).first_waiting = next;

        Delivery::Deliver { thread, ticket }
    }

    fn take<R: Records>(&mut self, thread: ThreadId) -> Option<NonZeroU64> {
        if self.next > last_count::<R>() {
            return None;
        }
        let place = R::place(thread);
        assert!(
            place >> place_bits::<R>() == 0,
            "the place of {thread:?} does not fit into a ticket (ADR 0050)"
        );

        let ticket = NonZeroU64::new(self.next << place_bits::<R>() | u64::from(place))?;
        // At most one above the last count, which is below 2^63.
        self.next += 1;

        Some(ticket)
    }
}

impl Default for Tickets {
    fn default() -> Self {
        Self::new()
    }
}

/// The highest count that leaves room for the place of a thread.
const fn last_count<R: Records>() -> u64 {
    u64::MAX >> place_bits::<R>()
}

/// [`Records::PLACE_BITS`], checked when the kernel is compiled.
const fn place_bits<R: Records>() -> u32 {
    const { assert!(R::PLACE_BITS > 0 && R::PLACE_BITS < 32) }

    R::PLACE_BITS
}

/// The place in a ticket, which can be any number from a program.
pub(crate) fn place_of<R: Records>(ticket: u64) -> u32 {
    let [a, b, c, d, ..] = ticket.to_le_bytes();

    u32::from_le_bytes([a, b, c, d]) & ((1 << place_bits::<R>()) - 1)
}
