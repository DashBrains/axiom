//! Lists whose links lie in the records.
//!
//! There are three: the threads at a port, the threads of a process that stand
//! at any port, and the foreign processes of a port.

use crate::records::{
    PortId, ProcessId, Records, ThreadId, foreign_mut, port_mut, process_mut, stand_mut,
};

/// The first and the last item of a list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Ends<T> {
    pub first: Option<T>,
    pub last: Option<T>,
}

impl<T> Ends<T> {
    pub(crate) const EMPTY: Self = Self {
        first: None,
        last: None,
    };
}

/// The neighbors of an item.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Links<T> {
    pub previous: Option<T>,
    pub next: Option<T>,
}

impl<T> Links<T> {
    pub(crate) const NONE: Self = Self {
        previous: None,
        next: None,
    };
}

/// Where one list keeps its ends and its links.
pub(crate) trait List<R>: Copy {
    type Item: Copy;

    fn ends(self, records: &mut R) -> &mut Ends<Self::Item>;
    fn links(self, records: &mut R, item: Self::Item) -> &mut Links<Self::Item>;
}

/// The threads that stand at a port.
#[derive(Clone, Copy)]
pub(crate) struct AtPort(pub PortId);

impl<R: Records> List<R> for AtPort {
    type Item = ThreadId;

    fn ends(self, records: &mut R) -> &mut Ends<ThreadId> {
        &mut port_mut(records, self.0).threads
    }

    fn links(self, records: &mut R, thread: ThreadId) -> &mut Links<ThreadId> {
        &mut stand_mut(records, thread).at_port
    }
}

/// The threads of a process that stand at a port, whichever it is. They are in
/// the order in which they came there, so those at one port have its order.
#[derive(Clone, Copy)]
pub(crate) struct OfProcess(pub ProcessId);

impl<R: Records> List<R> for OfProcess {
    type Item = ThreadId;

    fn ends(self, records: &mut R) -> &mut Ends<ThreadId> {
        &mut process_mut(records, self.0).standing
    }

    fn links(self, records: &mut R, thread: ThreadId) -> &mut Links<ThreadId> {
        &mut stand_mut(records, thread).of_process
    }
}

/// The foreign processes that were created on a port and have not ended.
#[derive(Clone, Copy)]
pub(crate) struct ForeignAt(pub PortId);

impl<R: Records> List<R> for ForeignAt {
    type Item = ProcessId;

    fn ends(self, records: &mut R) -> &mut Ends<ProcessId> {
        &mut port_mut(records, self.0).foreign
    }

    fn links(self, records: &mut R, process: ProcessId) -> &mut Links<ProcessId> {
        &mut foreign_mut(records, process).at_port
    }
}

/// Puts `item`, which is not on the list, at its end.
pub(crate) fn append<R, L: List<R>>(records: &mut R, list: L, item: L::Item) {
    let previous = list.ends(records).last.replace(item);
    match previous {
        Some(previous) => list.links(records, previous).next = Some(item),
        None => list.ends(records).first = Some(item),
    }

    *list.links(records, item) = Links {
        previous,
        next: None,
    };
}

/// Takes `item` off the list.
pub(crate) fn remove<R, L: List<R>>(records: &mut R, list: L, item: L::Item) {
    let Links { previous, next } = core::mem::replace(list.links(records, item), Links::NONE);

    match previous {
        Some(previous) => list.links(records, previous).next = next,
        None => list.ends(records).first = next,
    }
    match next {
        Some(next) => list.links(records, next).previous = previous,
        None => list.ends(records).last = previous,
    }
}
