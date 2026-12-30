//! Every event in every state, in the order of the table "The life of a stop" of
//! ADR 0050. The comment above a row has the first cell of the record.

use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;
use crate::records::Report;

/// Where the thread of a row is. `Near` is its first port, and `Far` the next one
/// outward.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Now {
    Created,
    Running,
    WaitsNear,
    WaitsFar,
    Delivered,
    Ended,
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Start,
    /// A fault, a foreign system call, or the start of a foreign thread.
    Trap,
    TrapWithoutPort,
    /// The same operation. The row differs in the request that it needs.
    ReturnWithRequest,
    ReturnWithRequestWithoutPort,
    Receive,
    Resume,
    PassOn,
    PassOnWithoutPort,
    EndThread,
    Request,
    Unbind,
    UnbindWithoutPort,
    Close,
    CloseWithoutPort,
    ProcessEnds,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cell {
    /// "Cannot happen". The library panics.
    Never,
    /// The thread is there afterward.
    To(Now),
    /// The thread was refused and stays where it was.
    Refused(&'static str),
    /// Its process ends with this reason.
    Ends(EndReason),
    /// The cell of the record is empty, or says "Nothing". The library answers
    /// this and changes nothing.
    Nothing(&'static str),
}

use Cell::{Ends, Never, Nothing, Refused, To};
use EndReason::{Faulted, PortClosed};
use Mode::{Foreign, Native};
use Now::{Created, Delivered, Ended, Running, WaitsFar, WaitsNear};

const COLUMNS: [Now; 4] = [Created, Running, WaitsNear, Delivered];

#[rustfmt::skip]
const TABLE: &[(Mode, Event, [Cell; 4])] = &[
    // `thread_start`, foreign
    (Foreign, Event::Start, [To(Running), Refused("AlreadyStarted"), Refused("AlreadyStarted"), Refused("AlreadyStarted")]),
    (Native,  Event::Start, [To(Running), Refused("AlreadyStarted"), Refused("AlreadyStarted"), Refused("AlreadyStarted")]),
    // A fault, a foreign system call, or the start of a foreign thread
    (Native,  Event::Trap,            [Never, To(WaitsNear),    Never, Never]),
    (Foreign, Event::Trap,            [Never, To(WaitsNear),    Never, Never]),
    (Native,  Event::TrapWithoutPort, [Never, Ends(Faulted),    Never, Never]),
    (Foreign, Event::TrapWithoutPort, [Never, Ends(PortClosed), Never, Never]),
    // The return to user mode with a request
    (Foreign, Event::ReturnWithRequest,            [Never, To(WaitsNear),    Never, Never]),
    (Foreign, Event::ReturnWithRequestWithoutPort, [Never, Ends(PortClosed), Never, Never]),
    // `fault_receive`
    (Native,  Event::Receive, [Nothing("Empty"), Nothing("Empty"), To(Delivered), Nothing("Empty")]),
    (Foreign, Event::Receive, [Nothing("Empty"), Nothing("Empty"), To(Delivered), Nothing("Empty")]),
    // Answer 1, resume
    (Native,  Event::Resume, [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), To(Running)]),
    (Foreign, Event::Resume, [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), To(Running)]),
    // Answer 2, pass on, native
    (Native,  Event::PassOn,            [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), To(WaitsFar)]),
    (Native,  Event::PassOnWithoutPort, [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), Ends(Faulted)]),
    (Foreign, Event::PassOn,            [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), Refused("Unsupported")]),
    // Answer 3, end, foreign
    (Foreign, Event::EndThread, [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), To(Ended)]),
    (Native,  Event::EndThread, [Nothing("NotFound"), Refused("NotFound"), Refused("NotFound"), Refused("Unsupported")]),
    // `fault_stop`, foreign
    (Foreign, Event::Request, [Refused("NotFound"), To(Running), To(WaitsNear), To(Delivered)]),
    (Native,  Event::Request, [Refused("NotFound"), Refused("NotFound"), Refused("NotFound"), Refused("NotFound")]),
    // The binding ends. Native
    (Native, Event::Unbind,            [Nothing(""), Nothing(""), To(WaitsFar),  To(WaitsFar)]),
    (Native, Event::UnbindWithoutPort, [Nothing(""), Nothing(""), Ends(Faulted), Ends(Faulted)]),
    (Native, Event::Close,             [Nothing(""), Nothing(""), To(WaitsFar),  To(WaitsFar)]),
    (Native, Event::CloseWithoutPort,  [Nothing(""), Nothing(""), Ends(Faulted), Ends(Faulted)]),
    // The port closes, later a dead guard. Foreign
    (Foreign, Event::Close, [Ends(PortClosed), Ends(PortClosed), Ends(PortClosed), Ends(PortClosed)]),
    // Its process ends for any other cause
    (Native,  Event::ProcessEnds, [To(Ended), To(Ended), To(Ended), To(Ended)]),
    (Foreign, Event::ProcessEnds, [To(Ended), To(Ended), To(Ended), To(Ended)]),
    // "A wait of the handler is cancelled, or the handler faults itself" calls
    // nothing for the stopped thread, so it has no row here.
];

struct Row {
    kernel: Kernel,
    thread: ThreadId,
    near: PortId,
    far: PortId,
    /// The ticket of the delivery, or the last one that the thread had.
    ticket: u64,
}

impl Row {
    fn new(mode: Mode, column: Now) -> Self {
        let mut kernel = Kernel::new();
        let (near, far) = (kernel.port(), kernel.port());
        let process = match mode {
            Native => kernel.native(),
            Foreign => kernel.foreign(near),
        };
        let thread = kernel.created(process);
        if mode == Native {
            kernel.thread_ports.insert(thread, near);
            kernel.process_ports.insert(process, far);
        }
        let mut row = Self {
            kernel,
            thread,
            near,
            far,
            ticket: 0,
        };
        if column == Created {
            return row;
        }

        // Every other column has a void ticket from an earlier report.
        row.kernel.start(thread);
        row.kernel.stop(thread);
        row.ticket = row.kernel.deliver(near, thread);
        row.kernel.answer((near, row.ticket), Action::Resume);
        if column != Running {
            row.kernel.stop(thread);
        }
        if column == Delivered {
            row.ticket = row.kernel.deliver(near, thread);
        }

        row
    }

    fn process(&self) -> ProcessId {
        self.kernel.world.threads[&self.thread].process()
    }

    fn now(&self) -> Now {
        if self.kernel.has_ended(self.thread) {
            return Ended;
        }

        match self.kernel.world.threads[&self.thread].state {
            ThreadState::Created => Created,
            ThreadState::Running { .. } => Running,
            ThreadState::Standing(stand) => match stand.report {
                Report::Delivered(_) => Delivered,
                Report::Waiting if stand.port == self.near => WaitsNear,
                Report::Waiting => WaitsFar,
            },
            ThreadState::Ended => Ended,
        }
    }

    /// Takes the bindings away without a move, before a thread stops.
    fn lose_ports(&mut self) {
        self.kernel.thread_ports.clear();
        self.kernel.process_ports.clear();
    }

    /// The refusal, or the reason with which the process ended.
    fn apply(&mut self, event: Event) -> Result<Option<EndReason>, &'static str> {
        let (near, thread) = (self.near, self.thread);
        let kernel = &mut self.kernel;

        match event {
            Event::Start => match kernel.start(thread) {
                Start::Run => Ok(None),
                Start::AlreadyStarted => Err("AlreadyStarted"),
                Start::Ended => Err("NotFound"),
            },
            Event::Trap => Ok(reason(kernel.stop(thread))),
            Event::TrapWithoutPort => {
                self.lose_ports();
                Ok(reason(self.kernel.stop(thread)))
            }
            Event::ReturnWithRequest => {
                kernel.request(near, thread);
                Ok(reason(kernel.stop(thread)))
            }
            Event::ReturnWithRequestWithoutPort => {
                kernel.request(near, thread);
                kernel.close(near);
                Ok(reason(kernel.stop(thread)))
            }
            Event::Receive => match kernel.receive(near) {
                Delivery::Deliver { .. } => Ok(None),
                Delivery::Empty => Err("Empty"),
                Delivery::NoTicket => Err("OutOfMemory"),
            },
            Event::Resume => answered(kernel.answer((near, self.ticket), Action::Resume)),
            Event::PassOn => answered(kernel.answer((near, self.ticket), Action::PassOn)),
            Event::PassOnWithoutPort => {
                kernel.process_ports.clear();
                answered(kernel.answer((near, self.ticket), Action::PassOn))
            }
            Event::EndThread => answered(kernel.answer((near, self.ticket), Action::End)),
            Event::Request => match kernel.request(near, thread) {
                Request::Asked { .. } => Ok(None),
                Request::Void => Err("NotFound"),
            },
            Event::Unbind => moved(&kernel.unbind_thread(thread)),
            Event::UnbindWithoutPort => {
                kernel.process_ports.clear();
                moved(&kernel.unbind_thread(thread))
            }
            Event::Close => {
                kernel.close(near);
                let (ended, moves) = kernel.reap(near);
                if ended.is_empty() {
                    moved(&moves)
                } else {
                    Ok(Some(PortClosed))
                }
            }
            Event::CloseWithoutPort => {
                kernel.process_ports.clear();
                kernel.close(near);
                moved(&kernel.reap(near).1)
            }
            Event::ProcessEnds => {
                let process = self.process();
                self.kernel.end(process);
                Ok(None)
            }
        }
    }
}

fn reason(stopped: Stopped) -> Option<EndReason> {
    match stopped {
        Stopped::End(reason) => Some(reason),
        Stopped::Wait { .. } => None,
    }
}

fn answered(answer: Answered) -> Result<Option<EndReason>, &'static str> {
    match answer {
        Answered::NotFound => Err("NotFound"),
        Answered::Unsupported => Err("Unsupported"),
        Answered::Runs | Answered::Ended => Ok(None),
        Answered::Moved(stopped) => Ok(reason(stopped)),
    }
}

fn moved(moves: &[(ThreadId, Stopped)]) -> Result<Option<EndReason>, &'static str> {
    match moves {
        [] => Err(""),
        [(_, stopped)] => Ok(reason(*stopped)),
        _ => panic!("one thread moved twice: {moves:?}"),
    }
}

/// Runs one cell and says what happened in the words of the table. `expected`
/// only tells a refusal from a cell with nothing.
fn observe((mode, event, column): (Mode, Event, Now), expected: Cell) -> Cell {
    let mut row = Row::new(mode, column);
    assert_eq!(row.now(), column, "the row starts in its column");

    let result = match catch_unwind(AssertUnwindSafe(|| row.apply(event))) {
        Ok(result) => result,
        Err(cause) => {
            let text = cause.downcast_ref::<String>().expect("a message");
            assert!(text.contains("(ADR 0050)"), "{text}");
            return Never;
        }
    };

    let now = row.now();
    // Wherever the thread is, the lists agree with it.
    let at_near = usize::from(matches!(now, WaitsNear | Delivered));
    let at_far = usize::from(now == WaitsFar);
    let (near, far, process) = (row.near, row.far, row.process());
    assert_eq!(row.kernel.line(near).len(), at_near);
    assert_eq!(row.kernel.line(far).len(), at_far);
    assert_eq!(row.kernel.standing(process).len(), at_near + at_far);

    match result {
        Ok(Some(reason)) => {
            assert_eq!(now, Ended);
            Ends(reason)
        }
        Ok(None) => To(now),
        Err(answer) => {
            assert_eq!(now, column, "a refusal changed the state");
            if matches!(expected, Nothing(_)) {
                Nothing(answer)
            } else {
                Refused(answer)
            }
        }
    }
}

#[test]
fn every_event_in_every_state() {
    for &(mode, event, cells) in TABLE {
        for (column, expected) in COLUMNS.into_iter().zip(cells) {
            let observed = observe((mode, event, column), expected);
            assert_eq!(observed, expected, "{mode:?}, {event:?}, {column:?}");
        }
    }
}

#[test]
fn an_ended_thread_answers_nothing() {
    for mode in [Native, Foreign] {
        for column in COLUMNS {
            let mut row = Row::new(mode, column);
            let process = row.process();
            row.kernel.end(process);

            for event in [
                Event::Start,
                Event::Resume,
                Event::PassOn,
                Event::EndThread,
                Event::Request,
            ] {
                assert_eq!(row.apply(event), Err("NotFound"), "{mode:?}, {event:?}");
            }
            assert_eq!(row.apply(Event::Receive), Err("Empty"));
            assert_eq!(observe_panic(&mut row, Event::Trap), Never);

            assert_eq!(row.apply(Event::ProcessEnds), Ok(None), "again");
            assert_eq!(row.now(), Ended);
        }
    }
}

fn observe_panic(row: &mut Row, event: Event) -> Cell {
    match catch_unwind(AssertUnwindSafe(|| row.apply(event))) {
        Ok(_) => To(row.now()),
        Err(_) => Never,
    }
}

/// The kernel calls these only after a look at the ticket, so every other state is
/// its own mistake.
#[test]
fn an_answer_without_a_look_panics() {
    type Operation = fn(&mut World, ThreadId);
    let operations: [(&str, Mode, Operation); 5] = [
        ("resume", Native, |world, thread| resume(world, thread)),
        ("resume", Foreign, |world, thread| resume(world, thread)),
        ("end", Foreign, |world, thread| end_thread(world, thread)),
        ("end", Native, |world, thread| end_thread(world, thread)),
        ("outward", Foreign, |world, thread| {
            let way = Way {
                ports: &[],
                skip: None,
            };
            move_outward(world, thread, way);
        }),
    ];

    for (name, mode, operation) in operations {
        for column in COLUMNS {
            let mut row = Row::new(mode, column);
            let thread = row.thread;
            let result = catch_unwind(AssertUnwindSafe(|| {
                operation(&mut row.kernel.world, thread);
            }));

            let is_right =
                column == Delivered && matches!((name, mode), ("resume", _) | ("end", Foreign));
            assert_eq!(result.is_ok(), is_right, "{name}, {mode:?}, {column:?}");
        }
    }
}
