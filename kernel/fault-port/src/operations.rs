//! What can happen to a stopped thread, and what the kernel then does.

use crate::lists::{AtPort, ForeignAt, Links, OfProcess, append, remove};
use crate::records::{
    Foreign, Level, Mode, PortId, PortRecord, ProcessId, ProcessRecord, ProcessState, Records,
    Report, Stand, ThreadId, ThreadState, port, port_mut, process, process_mut, stand, thread,
    thread_mut,
};
use crate::tickets::{self, Children};

/// The ports that a fault of one thread can reach.
#[derive(Clone, Copy, Debug)]
pub struct Way<'a> {
    /// The port of each level, from the inside out: the thread, its process, and
    /// what comes to be around it. `None` for a level without a binding, or with
    /// one to a port that is gone and has no record. A port that is not open can be
    /// here, and the thread passes it by.
    ///
    /// Of a foreign process only the level of the process counts, with the port
    /// that it was created on.
    pub ports: &'a [Option<PortId>],
    /// The port that a fault of this thread skips, at every level.
    pub skip: Option<PortId>,
}

/// Why a process ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EndReason {
    /// Nobody answered the fault of a native process, reason 2.
    Faulted,
    /// A foreign process has no open port, reason 5.
    PortClosed,
}

/// Where a thread went that stopped or moved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stopped {
    /// It stands at the end of the line at `port`.
    Wait {
        port: PortId,
        /// No report waited there before, so the kernel wakes those who wait for
        /// one.
        became_readable: bool,
        /// The report is the first one after a request. The kernel sets flag 4 and
        /// clears its copy of the request.
        satisfies_request: bool,
    },
    /// No open port was left. The process and all its threads have ended here, and
    /// the kernel ends them too.
    End(EndReason),
}

/// What a ticket is good for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Look {
    /// The port has delivered the report of this thread with the ticket, and
    /// nobody has answered it.
    Held { thread: ThreadId, mode: Mode },
    /// Nothing.
    Void,
}

/// What became of a request for a new report.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Request {
    /// The next report of the thread satisfies it.
    Asked {
        /// The thread stands at a port. One that does not can be in a wait that
        /// the kernel ends, or run on a CPU that the kernel asks.
        stands_at_port: bool,
    },
    /// The port is not open, or the thread is not a started and live one of a
    /// foreign process on this port.
    Void,
}

/// Which threads of a process are meant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum At {
    /// Those that stand at this port.
    Port(PortId),
    /// Those that stand at a binding of this level, whichever port it named. At
    /// [`Level::THREAD`] these are threads with different bindings. For the binding
    /// of one thread, look at [`ThreadRecord::standing_at`](crate::ThreadRecord::standing_at).
    Level(Level),
}

/// One step of the work for a closed port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// This foreign process and all its threads have ended here, and the kernel
    /// ends them too, with [`EndReason::PortClosed`].
    EndProcess(ProcessId),
    /// Threads of this native process stand at the port. The kernel takes them one
    /// by one with [`next_standing`] and [`move_outward`].
    Move(ProcessId),
    /// Nobody is left. The kernel tells those who wait for closed.
    Done,
}

/// Whether a port is open: nobody has closed it, and the process of its receiver
/// has not ended. Every operation here asks this.
///
/// # Panics
///
/// If the port has no record.
pub fn is_open<R: Records>(records: &R, port_id: PortId) -> bool {
    open_port(records, port_id).is_some()
}

pub(crate) fn open_port<R: Records>(records: &R, port_id: PortId) -> Option<&PortRecord> {
    let port = port(records, port_id);
    (!port.closed && !records.receiver_has_ended(port_id)).then_some(port)
}

/// Whether a port is open and a report waits there.
///
/// # Panics
///
/// If the port has no record.
pub fn is_readable<R: Records>(records: &R, port_id: PortId) -> bool {
    is_open(records, port_id) && port(records, port_id).first_waiting.is_some()
}

/// Lets a created thread run for the first time.
///
/// What `thread_start` refuses is not decided here. The kernel looks at its own
/// state of the thread first, in the same hold, because the library does not know
/// a native thread that left with `thread_exit`.
///
/// # Panics
///
/// If the thread was started before, it or its process has ended, or it has no
/// record.
pub fn start<R: Records>(records: &mut R, id: ThreadId) {
    assert!(
        thread(records, id).state == ThreadState::Created,
        "{id:?} is started and is not new (ADR 0050)"
    );
    assert!(
        !has_ended(records, id),
        "{id:?} is started after the end of its process (ADR 0050)"
    );

    thread_mut(records, id).state = ThreadState::Running { requested: false };
}

/// Stops a running thread, and puts it at the first open port of its way. The
/// cause is a fault, a system call or the start of a foreign thread, or its return
/// to user mode with a request.
///
/// # Panics
///
/// If the thread does not run, its process has ended, or a number has no record.
pub fn stop<R: Records>(records: &mut R, id: ThreadId, way: Way<'_>) -> Stopped {
    let ThreadState::Running { requested } = thread(records, id).state else {
        panic!("{id:?} stopped and does not run (ADR 0050)");
    };
    assert!(
        !has_ended(records, id),
        "{id:?} stopped after the end of its process (ADR 0050)"
    );

    let owner = thread(records, id).process;
    let rest = Rest {
        way,
        from: Level::THREAD.index(),
    };
    let Some(found) = next_port(records, owner, rest) else {
        return end_without_port(records, owner);
    };

    let became_readable = !is_readable(records, found.port);
    join(records, id, found);

    Stopped::Wait {
        port: found.port,
        became_readable,
        satisfies_request: requested,
    }
}

/// Moves a native thread from the port at which it stands to the next open one
/// outward, with the same report. Its ticket is void. The cause is an answer that
/// passes the fault on, or the end of the binding.
///
/// # Panics
///
/// If the thread does not stand at a port, its process is foreign, or a number has
/// no record.
pub fn move_outward<R: Records>(records: &mut R, id: ThreadId, way: Way<'_>) -> Stopped {
    let standing = standing(records, id);
    let (owner, from, _) = standing;
    assert!(
        mode(records, owner) == Mode::Native,
        "{id:?} is foreign and has no way outward (ADR 0050)"
    );

    let rest = Rest {
        way,
        from: from.level.index() + 1,
    };
    let Some(found) = next_port(records, owner, rest) else {
        return end_without_port(records, owner);
    };

    // It can be the port that the thread leaves, bound at two levels.
    let became_readable = !is_readable(records, found.port);
    leave(records, id, standing);
    join(records, id, found);

    Stopped::Wait {
        port: found.port,
        became_readable,
        satisfies_request: false,
    }
}

/// Looks at a ticket that a program gave, which can be any number.
///
/// # Panics
///
/// If a number of the kernel has no record.
pub fn look<R: Records>(records: &R, port_id: PortId, ticket: u64) -> Look {
    let Some(port) = open_port(records, port_id) else {
        return Look::Void;
    };
    let Some((id, record)) = tickets::find(records, port.ticket_root, ticket) else {
        return Look::Void;
    };
    let ThreadState::Standing(stand) = record.state else {
        return Look::Void;
    };
    if stand.port != port_id {
        return Look::Void;
    }

    Look::Held {
        thread: id,
        mode: mode(records, record.process),
    }
}

/// Lets a thread run whose ticket was [`Look::Held`]. The kernel wakes it. A
/// request made since its report stays with it.
///
/// # Panics
///
/// If no report of the thread is delivered, or a number has no record.
pub fn resume<R: Records>(records: &mut R, id: ThreadId) {
    let standing = delivered(records, id);
    let (_, stand, _) = standing;

    leave(records, id, standing);
    thread_mut(records, id).state = ThreadState::Running {
        requested: stand.requested,
    };
}

/// Ends a foreign thread whose ticket was [`Look::Held`]. The kernel stops it.
/// If it was the last live one, the kernel calls [`end_process`] in the same hold.
/// Until then the process is on the list of its port, and a close would give it
/// [`EndReason::PortClosed`].
///
/// # Panics
///
/// If no report of the thread is delivered, its process is native, or a number has
/// no record.
pub fn end_thread<R: Records>(records: &mut R, id: ThreadId) {
    let standing = delivered(records, id);
    let (owner, _, _) = standing;
    assert!(
        mode(records, owner) == Mode::Foreign,
        "{id:?} is native and cannot be ended alone (ADR 0050)"
    );

    leave(records, id, standing);
    thread_mut(records, id).state = ThreadState::Ended;
}

/// Asks a foreign thread of this port for a new report.
///
/// This is no question, because each call asks for one more report. To find out
/// later whether the port or the thread has ended, the kernel asks [`is_open`] and
/// looks at its own state of the thread and the process.
///
/// # Panics
///
/// If a number has no record.
pub fn request<R: Records>(records: &mut R, port_id: PortId, id: ThreadId) -> Request {
    if !is_open(records, port_id) || has_ended(records, id) {
        return Request::Void;
    }
    let owner = thread(records, id).process;
    match process(records, owner).state {
        ProcessState::Foreign(foreign) if foreign.port == port_id => {}
        ProcessState::Foreign(_) | ProcessState::Native | ProcessState::Ended => {
            return Request::Void;
        }
    }

    match &mut thread_mut(records, id).state {
        ThreadState::Created | ThreadState::Ended => Request::Void,
        ThreadState::Running { requested } => {
            *requested = true;
            Request::Asked {
                stands_at_port: false,
            }
        }
        ThreadState::Standing(stand) => {
            stand.requested = true;
            Request::Asked {
                stands_at_port: true,
            }
        }
    }
}

/// The next thread of a process that stands at `at`, in the order of its port.
/// Between two ports at one level there is no promise.
///
/// The kernel moves the thread and asks again. After [`Stopped::End`] nobody is
/// left.
///
/// # Panics
///
/// If a number has no record.
pub fn next_standing<R: Records>(records: &R, id: ProcessId, at: At) -> Option<ThreadId> {
    let mut next = process(records, id).standing.first;

    while let Some(candidate) = next {
        let stand = stand(records, candidate);
        let matches = match at {
            At::Port(port) => stand.port == port,
            At::Level(level) => stand.level == level,
        };
        if matches {
            return Some(candidate);
        }

        next = stand.of_process.next;
    }

    None
}

/// The next piece of work for a port that [`PortRecord::close`](crate::PortRecord::close)
/// has marked. The end of its receiver's process alone is not enough.
///
/// # Panics
///
/// If the port is not marked, or a number has no record.
pub fn reaper_step<R: Records>(records: &mut R, port_id: PortId) -> Step {
    let record = port(records, port_id);
    assert!(
        record.closed,
        "{port_id:?} is not marked and has no work (ADR 0050)"
    );
    let (foreign, standing) = (record.foreign.first, record.threads.first);

    // Afterward only threads of native processes are left.
    if let Some(id) = foreign {
        end_process(records, id);

        return Step::EndProcess(id);
    }

    match standing {
        Some(id) => Step::Move(thread(records, id).process),
        None => Step::Done,
    }
}

/// Makes a new process a foreign one that is served through `port_id`, which
/// [`is_open`] in the same hold.
///
/// # Panics
///
/// If the port is closed, the process is foreign already or has ended, one of its
/// threads stands at a port, or a number has no record.
pub fn create_foreign<R: Records>(records: &mut R, id: ProcessId, port_id: PortId) {
    assert!(
        is_open(records, port_id),
        "{id:?} is created on a closed port (ADR 0050)"
    );
    let record = process_mut(records, id);
    assert!(
        record.state == ProcessState::Native && record.standing.first.is_none(),
        "{id:?} is not new (ADR 0050)"
    );

    record.state = ProcessState::Foreign(Foreign {
        port: port_id,
        at_port: Links::NONE,
    });
    append(records, ForeignAt(port_id), id);
}

/// Ends a process with all its threads, for whichever cause, and takes them off
/// their ports. Every ticket for them is void. Ending it again changes nothing.
///
/// # Panics
///
/// If a number has no record.
pub fn end_process<R: Records>(records: &mut R, id: ProcessId) {
    while let Some(thread) = process(records, id).standing.first {
        let standing = standing(records, thread);
        leave(records, thread, standing);
        thread_mut(records, thread).state = ThreadState::Ended;
    }

    if let ProcessState::Foreign(foreign) = process(records, id).state {
        remove(records, ForeignAt(foreign.port), id);
    }
    process_mut(records, id).state = ProcessState::Ended;
}

impl ProcessRecord {
    /// Whether the process is foreign. `None` if it has ended.
    pub const fn mode(&self) -> Option<Mode> {
        match self.state {
            ProcessState::Native => Some(Mode::Native),
            ProcessState::Foreign(_) => Some(Mode::Foreign),
            ProcessState::Ended => None,
        }
    }
}

/// The mode of a process with a thread that stands at a port or stops, which has
/// not ended.
fn mode<R: Records>(records: &R, id: ProcessId) -> Mode {
    let Some(mode) = process(records, id).mode() else {
        panic!("{id:?} has ended and a thread of it has not (ADR 0050)");
    };

    mode
}

/// Whether the thread has ended, alone or with its process. The process can be
/// gone while a handle keeps the record of the thread.
fn has_ended<R: Records>(records: &R, id: ThreadId) -> bool {
    let record = thread(records, id);

    record.state == ThreadState::Ended
        || records
            .process(record.process)
            .is_none_or(|process| process.state == ProcessState::Ended)
}

/// An open port, and the level at which it was found.
#[derive(Clone, Copy)]
struct Found {
    port: PortId,
    level: Level,
}

/// The part of a way that a thread has not used, which begins at a level.
struct Rest<'a> {
    way: Way<'a>,
    from: usize,
}

fn next_port<R: Records>(records: &R, owner: ProcessId, rest: Rest<'_>) -> Option<Found> {
    let own = match process(records, owner).state {
        ProcessState::Foreign(foreign) => Some(foreign.port),
        ProcessState::Native | ProcessState::Ended => None,
    };

    for (index, &bound) in rest.way.ports.iter().enumerate().skip(rest.from) {
        let Some(id) = bound else {
            continue;
        };
        if let Some(own) = own {
            if index != Level::PROCESS.index() {
                continue;
            }
            assert!(
                own == id,
                "{owner:?} was created on {own:?} and not on {id:?} (ADR 0050)"
            );
        }

        if rest.way.skip != Some(id) && is_open(records, id) {
            return Some(Found {
                port: id,
                level: Level::from_index(index),
            });
        }
    }

    None
}

fn end_without_port<R: Records>(records: &mut R, owner: ProcessId) -> Stopped {
    let reason = match mode(records, owner) {
        Mode::Native => EndReason::Faulted,
        Mode::Foreign => EndReason::PortClosed,
    };
    end_process(records, owner);

    Stopped::End(reason)
}

/// Puts a thread that stands nowhere at the end of the line at a port.
fn join<R: Records>(records: &mut R, id: ThreadId, found: Found) {
    let Found { port, level } = found;
    let record = thread_mut(records, id);
    record.state = ThreadState::Standing(Stand {
        port,
        level,
        report: Report::Waiting,
        requested: false,
        at_port: Links::NONE,
        of_process: Links::NONE,
    });
    let owner = record.process;

    append(records, AtPort(port), id);
    append(records, OfProcess(owner), id);
    port_mut(records, port).first_waiting.get_or_insert(id);
}

/// Takes a thread off the lists of its port and its process. The caller gives it
/// its next state.
fn leave<R: Records>(
    records: &mut R,
    id: ThreadId,
    (owner, stand, children): (ProcessId, Stand, Children),
) {
    tickets::leave(records, id, (stand, children));
    remove(records, AtPort(stand.port), id);
    remove(records, OfProcess(owner), id);
}

fn standing<R: Records>(records: &R, id: ThreadId) -> (ProcessId, Stand, Children) {
    let record = thread(records, id);
    let ThreadState::Standing(stand) = record.state else {
        panic!("{id:?} does not stand at a port (ADR 0050)");
    };

    (record.process, stand, record.ticket_children)
}

fn delivered<R: Records>(records: &R, id: ThreadId) -> (ProcessId, Stand, Children) {
    let standing = standing(records, id);
    let (_, stand, _) = standing;
    assert!(
        stand.report != Report::Waiting,
        "{id:?} was answered before its report was delivered (ADR 0050)"
    );

    standing
}
