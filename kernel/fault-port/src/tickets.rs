//! The ticket sequence and the index of delivered reports.

use core::num::NonZeroU64;

use crate::operations::open_port;
use crate::records::{
    PortId, Records, Report, Stand, ThreadId, ThreadRecord, port_mut, stand_mut, thread, thread_mut,
};

const TICKET_BITS: u32 = 54;
const LAST_TICKET: u64 = (1 << TICKET_BITS) - 1;

/// Gives out tickets. The system has one, because a ticket is never used again
/// until it restarts.
#[derive(Debug)]
pub struct Tickets {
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

    #[cfg(test)]
    pub(crate) const fn starting_at(next: u64) -> Self {
        Self { next }
    }

    /// Delivers the first report that waits at a port. One that is not open is empty.
    ///
    /// # Panics
    ///
    /// If a number has no record.
    pub fn receive<R: Records>(&mut self, records: &mut R, port_id: PortId) -> Delivery {
        let Some(port) = open_port(records, port_id) else {
            return Delivery::Empty;
        };
        let Some(id) = port.first_waiting else {
            return Delivery::Empty;
        };
        let Some(ticket) = self.take() else {
            return Delivery::NoTicket;
        };

        let stand = stand_mut(records, id);
        stand.report = Report::Delivered(ticket);
        let next = stand.at_port.next;
        let port = port_mut(records, port_id);
        port.first_waiting = next;
        if let Some(root) = port.ticket_root {
            let (edge, present) = search(records, Some(root), ticket.get());
            debug_assert!(present.is_none());
            edge.replace(records, (port_id, Some(id)));
        } else {
            port.ticket_root = Some(id);
        }

        Delivery::Deliver { thread: id, ticket }
    }

    fn take(&mut self) -> Option<NonZeroU64> {
        if self.next > LAST_TICKET {
            return None;
        }
        let ticket = NonZeroU64::new(self.next)?;
        self.next += 1;

        Some(ticket)
    }
}

impl Default for Tickets {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Children {
    zero: Option<ThreadId>,
    one: Option<ThreadId>,
}

impl Children {
    pub(crate) const EMPTY: Self = Self {
        zero: None,
        one: None,
    };

    #[cfg(test)]
    pub(crate) const fn branches(self) -> [Option<ThreadId>; 2] {
        [self.zero, self.one]
    }

    fn get(self, bit: Bit) -> Option<ThreadId> {
        match bit {
            Bit::Zero => self.zero,
            Bit::One => self.one,
        }
    }

    fn replace(&mut self, bit: Bit, id: Option<ThreadId>) {
        match bit {
            Bit::Zero => self.zero = id,
            Bit::One => self.one = id,
        }
    }

    const fn is_empty(self) -> bool {
        self.zero.is_none() && self.one.is_none()
    }

    fn first(self) -> Option<(ThreadId, Bit)> {
        self.zero
            .map(|id| (id, Bit::Zero))
            .or_else(|| self.one.map(|id| (id, Bit::One)))
    }
}

#[derive(Clone, Copy)]
enum Bit {
    Zero,
    One,
}

enum Edge {
    Root,
    Child(ThreadId, Bit),
}

impl Edge {
    fn replace<R: Records>(self, records: &mut R, (port, id): (PortId, Option<ThreadId>)) {
        match self {
            Self::Root => port_mut(records, port).ticket_root = id,
            Self::Child(parent, bit) => {
                thread_mut(records, parent).ticket_children.replace(bit, id)
            }
        }
    }
}

/// At depth n each node's ticket shares its first n low bits with that path.
/// Consecutive numbers divide across both branches. Even sparse live tickets
/// take at most 55 node visits, regardless of the number or places of threads.
#[inline]
fn search<R: Records>(
    records: &R,
    root: Option<ThreadId>,
    ticket: u64,
) -> (Edge, Option<(ThreadId, &ThreadRecord)>) {
    let mut path = ticket;
    let mut edge = Edge::Root;
    let mut next = root;

    while let Some(id) = next {
        let node = thread(records, id);
        if node.ticket().is_some_and(|live| live.get() == ticket) {
            return (edge, Some((id, node)));
        }

        let bit = if path & 1 == 0 { Bit::Zero } else { Bit::One };
        edge = Edge::Child(id, bit);
        next = node.ticket_children.get(bit);
        path >>= 1;
    }

    (edge, None)
}

#[inline]
pub(crate) fn find<R: Records>(
    records: &R,
    root: Option<ThreadId>,
    ticket: u64,
) -> Option<(ThreadId, &ThreadRecord)> {
    search(records, root, ticket).1
}

/// Advances the receive cursor and removes a live ticket before the thread
/// leaves the port. A lone delivery needs only the port record's one write.
#[inline]
pub(crate) fn leave<R: Records>(
    records: &mut R,
    id: ThreadId,
    (stand, children): (Stand, Children),
) {
    let port = port_mut(records, stand.port);
    let Report::Delivered(ticket) = stand.report else {
        if port.first_waiting == Some(id) {
            port.first_waiting = stand.at_port.next;
        }
        return;
    };

    if port.ticket_root == Some(id) && children.is_empty() {
        port.ticket_root = None;
        return;
    }

    let root = port.ticket_root;
    unlink(records, (stand.port, id), (root, ticket));
}

fn unlink<R: Records>(
    records: &mut R,
    (port_id, id): (PortId, ThreadId),
    (root, ticket): (Option<ThreadId>, NonZeroU64),
) {
    let (edge, found) = search(records, root, ticket.get());
    let Some((found_id, node)) = found else {
        panic!("a delivered ticket must be indexed");
    };
    assert_eq!(
        found_id, id,
        "the ticket must name the thread leaving the port"
    );

    // A descendant leaf shares the removed node's prefix. Detach that leaf
    // first and then give it the rest of the subtree.
    let mut leaf = id;
    let mut leaf_edge = None;
    let mut child = node.ticket_children.first();
    while let Some((next, bit)) = child {
        leaf_edge = Some(Edge::Child(leaf, bit));
        leaf = next;
        child = thread(records, leaf).ticket_children.first();
    }
    if let Some(leaf_edge) = leaf_edge {
        leaf_edge.replace(records, (port_id, None));
        let children = core::mem::take(&mut thread_mut(records, id).ticket_children);
        thread_mut(records, leaf).ticket_children = children;
        edge.replace(records, (port_id, Some(leaf)));
    } else {
        edge.replace(records, (port_id, None));
    }
}
