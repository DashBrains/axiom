//! The numbers and the records of threads, processes, and ports.

use core::num::{NonZeroU32, NonZeroU64};

use crate::lists::{Ends, Links};
use crate::tickets::Children;

macro_rules! number {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        pub struct $name(NonZeroU32);

        impl $name {
            pub const fn new(number: NonZeroU32) -> Self {
                Self(number)
            }

            pub const fn get(self) -> NonZeroU32 {
                self.0
            }
        }
    };
}

number! {
    /// The number of a thread. The kernel gives it to no other thread as long as
    /// anything can name this one.
    ThreadId
}
number! {
    /// The number of a process, with the rule of [`ThreadId`].
    ProcessId
}
number! {
    /// The number of a port, with the rule of [`ThreadId`].
    PortId
}

/// Finds the records by their numbers.
pub trait Records {
    fn thread(&self, thread: ThreadId) -> Option<&ThreadRecord>;
    fn thread_mut(&mut self, thread: ThreadId) -> Option<&mut ThreadRecord>;
    fn process(&self, process: ProcessId) -> Option<&ProcessRecord>;
    fn process_mut(&mut self, process: ProcessId) -> Option<&mut ProcessRecord>;
    fn port(&self, port: PortId) -> Option<&PortRecord>;
    fn port_mut(&mut self, port: PortId) -> Option<&mut PortRecord>;

    /// Whether the process that holds the receiver of this port has ended, or is
    /// gone. This is so from the hold that ends it, and the mark of
    /// [`PortRecord::close`] comes later. The answer must not need a search.
    fn receiver_has_ended(&self, port: PortId) -> bool;
}

/// Whether a process runs a program of its own or one that a service serves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Native,
    Foreign,
}

/// How far outward a port is bound. The number is an index into
/// [`Way::ports`](crate::Way::ports).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Level(u8);

impl Level {
    pub const THREAD: Self = Self(0);
    pub const PROCESS: Self = Self(1);

    /// # Panics
    ///
    /// If a thread had more than 256 levels.
    pub(crate) fn from_index(index: usize) -> Self {
        let Ok(level) = u8::try_from(index) else {
            panic!("a thread has more levels than a record can name (ADR 0050)");
        };

        Self(level)
    }

    pub(crate) fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// How far a report has come.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Report {
    /// It waits for a handler.
    Waiting,
    /// A handler has it, with this ticket.
    Delivered(NonZeroU64),
}

/// A thread that has stopped, and the port at which it stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Stand {
    pub port: PortId,
    pub level: Level,
    pub report: Report,
    /// Somebody asked for a new report after this one was made.
    pub requested: bool,
    pub at_port: Links<ThreadId>,
    pub of_process: Links<ThreadId>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThreadState {
    Created,
    Running {
        /// Somebody asked for a new report.
        requested: bool,
    },
    Standing(Stand),
    /// It was ended alone, or it stood at a port when its process ended. The other
    /// threads of an ended process have ended too, which its record says.
    Ended,
}

/// What the library keeps for a thread. The kernel stores it in its own record
/// of the thread, beside the report and the registers.
#[derive(Debug)]
pub struct ThreadRecord {
    pub(crate) process: ProcessId,
    pub(crate) state: ThreadState,
    pub(crate) ticket_children: Children,
}

impl ThreadRecord {
    /// A thread of `process` that has not started.
    pub const fn new(process: ProcessId) -> Self {
        Self {
            process,
            state: ThreadState::Created,
            ticket_children: Children::EMPTY,
        }
    }

    pub const fn process(&self) -> ProcessId {
        self.process
    }

    pub(crate) const fn ticket(&self) -> Option<NonZeroU64> {
        match self.state {
            ThreadState::Standing(Stand {
                report: Report::Delivered(ticket),
                ..
            }) => Some(ticket),
            ThreadState::Standing(_)
            | ThreadState::Created
            | ThreadState::Running { .. }
            | ThreadState::Ended => None,
        }
    }

    /// The port at which the thread stands, and the level of its binding.
    pub const fn standing_at(&self) -> Option<(PortId, Level)> {
        match self.state {
            ThreadState::Standing(stand) => Some((stand.port, stand.level)),
            ThreadState::Created | ThreadState::Running { .. } | ThreadState::Ended => None,
        }
    }
}

/// The port of a foreign process and its place on the list there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Foreign {
    pub port: PortId,
    pub at_port: Links<ProcessId>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ProcessState {
    Native,
    Foreign(Foreign),
    /// Neither the process nor one of its threads is on a list.
    Ended,
}

/// What the library keeps for a process.
#[derive(Debug)]
pub struct ProcessRecord {
    pub(crate) state: ProcessState,
    pub(crate) standing: Ends<ThreadId>,
}

impl ProcessRecord {
    /// A native process. [`create_foreign`](crate::create_foreign) makes it a
    /// foreign one before it has a thread.
    pub const fn new() -> Self {
        Self {
            state: ProcessState::Native,
            standing: Ends::EMPTY,
        }
    }
}

impl Default for ProcessRecord {
    fn default() -> Self {
        Self::new()
    }
}

/// What the library keeps for a port.
///
/// The threads whose report was delivered are at the front of the list, because
/// the first one that waits is always the next to be delivered.
#[derive(Debug)]
pub struct PortRecord {
    /// The mark. A port without it is not always open, see
    /// [`is_open`](crate::is_open).
    pub(crate) closed: bool,
    pub(crate) threads: Ends<ThreadId>,
    pub(crate) first_waiting: Option<ThreadId>,
    pub(crate) ticket_root: Option<ThreadId>,
    pub(crate) foreign: Ends<ProcessId>,
}

impl PortRecord {
    /// An open port at which nobody stands.
    pub const fn new() -> Self {
        Self {
            closed: false,
            threads: Ends::EMPTY,
            first_waiting: None,
            ticket_root: None,
            foreign: Ends::EMPTY,
        }
    }

    /// Whether the live-ticket index contains a delivery.
    pub const fn has_delivered(&self) -> bool {
        self.ticket_root.is_some()
    }

    /// Marks the port as closed for good. From now on every ticket and every binding of it
    /// is void. The threads and processes stay on its lists until
    /// [`reaper_step`](crate::reaper_step) takes them. Closing it again changes
    /// nothing.
    pub const fn close(&mut self) {
        self.closed = true;
    }
}

impl Default for PortRecord {
    fn default() -> Self {
        Self::new()
    }
}

// The library follows only numbers that the kernel gave it or that a live record
// has. So a number without a record is a broken rule of the kernel.

pub(crate) fn thread<R: Records>(records: &R, thread: ThreadId) -> &ThreadRecord {
    let Some(record) = records.thread(thread) else {
        panic!("{thread:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn thread_mut<R: Records>(records: &mut R, thread: ThreadId) -> &mut ThreadRecord {
    let Some(record) = records.thread_mut(thread) else {
        panic!("{thread:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn process<R: Records>(records: &R, process: ProcessId) -> &ProcessRecord {
    let Some(record) = records.process(process) else {
        panic!("{process:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn process_mut<R: Records>(records: &mut R, process: ProcessId) -> &mut ProcessRecord {
    let Some(record) = records.process_mut(process) else {
        panic!("{process:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn port<R: Records>(records: &R, port: PortId) -> &PortRecord {
    let Some(record) = records.port(port) else {
        panic!("{port:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn port_mut<R: Records>(records: &mut R, port: PortId) -> &mut PortRecord {
    let Some(record) = records.port_mut(port) else {
        panic!("{port:?} has no record (ADR 0050)");
    };

    record
}

pub(crate) fn stand<R: Records>(records: &R, id: ThreadId) -> Stand {
    let ThreadState::Standing(stand) = thread(records, id).state else {
        panic!("{id:?} does not stand at a port (ADR 0050)");
    };

    stand
}

pub(crate) fn stand_mut<R: Records>(records: &mut R, id: ThreadId) -> &mut Stand {
    let ThreadState::Standing(stand) = &mut thread_mut(records, id).state else {
        panic!("{id:?} does not stand at a port (ADR 0050)");
    };

    stand
}

pub(crate) fn foreign_mut<R: Records>(records: &mut R, id: ProcessId) -> &mut Foreign {
    let ProcessState::Foreign(foreign) = &mut process_mut(records, id).state else {
        panic!("{id:?} is not a live foreign process (ADR 0050)");
    };

    foreign
}
