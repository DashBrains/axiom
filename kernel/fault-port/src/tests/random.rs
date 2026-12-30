//! Random orders of all operations, compared with a model that has no links.
//!
//! The model has the line of each port as a plain list, and searches everything.
//! It computes each result itself. Only the names of the results are those of the
//! library.

use std::collections::BTreeSet;

use super::*;
use crate::records::Report;

const PROCESSES: usize = 6;
const THREADS_PER_PROCESS: usize = 5;
const PORTS: usize = 6;
const SEEDS: u64 = 32;
const STEPS: usize = 2_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Now {
    Created,
    Running {
        requested: bool,
    },
    At {
        port: PortId,
        level: usize,
        ticket: Option<u64>,
        requested: bool,
    },
    Ended,
}

#[derive(Debug)]
struct ModelThread {
    process: ProcessId,
    /// The port of its process if that is foreign. The process can be gone.
    foreign: Option<PortId>,
    bound: Option<PortId>,
    skip: Option<PortId>,
    now: Now,
}

#[derive(Debug)]
struct ModelProcess {
    foreign: Option<PortId>,
    bound: Option<PortId>,
    ended: bool,
}

#[derive(Default, Debug)]
struct ModelPort {
    /// The process of its receiver, or `None` for one that never ends.
    receiver: Option<ProcessId>,
    /// The mark, which comes later than the end of that process.
    closed: bool,
    line: Vec<ThreadId>,
    /// Foreign processes in the order of their creation.
    foreign: Vec<ProcessId>,
}

#[derive(Clone, Copy, Debug)]
enum New {
    /// A port with its receiver in this process, or in one that never ends.
    Port(Option<ProcessId>),
    /// A foreign process on this port, or a native one.
    Process(Option<PortId>),
    Thread(ProcessId),
}

#[derive(Clone, Copy, Debug)]
enum Op {
    New(New),
    Start(ThreadId),
    Stop(ThreadId),
    Receive(PortId),
    Answer(PortId, u64, Action),
    Request(PortId, ThreadId),
    Skip(ThreadId, Option<PortId>),
    BindThread(ThreadId, PortId),
    BindProcess(ProcessId, PortId),
    UnbindThread(ThreadId),
    UnbindProcess(ProcessId),
    Close(PortId),
    Reap(PortId),
    EndProcess(ProcessId),
    ForgetProcess(ProcessId),
    ForgetThread(ThreadId),
    ForgetPort(PortId),
}

#[derive(PartialEq, Eq, Debug)]
enum Outcome {
    Nothing,
    Stop(Stopped),
    Receive(Delivery),
    Answer(Answered),
    Request(Request),
    Moves(Moves),
    Reap(Step, Moves),
}

struct Model {
    threads: BTreeMap<ThreadId, ModelThread>,
    processes: BTreeMap<ProcessId, ModelProcess>,
    ports: BTreeMap<PortId, ModelPort>,
    outer: Option<PortId>,
    /// The count of the next ticket.
    count: u64,
}

impl Model {
    fn is_open(&self, port: PortId) -> bool {
        self.ports.get(&port).is_some_and(|port| {
            let ended = |process| self.processes.get(&process).is_none_or(|one| one.ended);
            !port.closed && !port.receiver.is_some_and(ended)
        })
    }

    fn is_foreign(&self, thread: ThreadId) -> Option<PortId> {
        self.threads[&thread].foreign
    }

    fn waits(&self, thread: ThreadId) -> bool {
        matches!(self.threads[&thread].now, Now::At { ticket: None, .. })
    }

    fn readable(&self, port: PortId) -> bool {
        self.is_open(port)
            && self.ports[&port]
                .line
                .iter()
                .any(|&thread| self.waits(thread))
    }

    fn ports_of(&self, thread: ThreadId) -> Vec<Option<PortId>> {
        let record = &self.threads[&thread];
        let process = &self.processes[&record.process];
        match process.foreign {
            Some(own) => vec![None, Some(own)],
            None => vec![record.bound, process.bound, self.outer],
        }
    }

    /// Puts the thread at the first open port from the level `from` on.
    fn go(&mut self, thread: ThreadId, from: usize) -> Stopped {
        let record = &self.threads[&thread];
        let (process, skip) = (record.process, record.skip);
        let requested = record.now == Now::Running { requested: true };
        let ports = self.ports_of(thread);
        let level = (from..ports.len()).find(|&level| {
            ports[level].is_some_and(|port| self.is_open(port) && skip != Some(port))
        });
        let Some(level) = level else {
            let reason = match self.is_foreign(thread) {
                Some(_) => EndReason::PortClosed,
                None => EndReason::Faulted,
            };
            self.end(process);
            return Stopped::End(reason);
        };

        let port = ports[level].unwrap();
        let became_readable = !self.readable(port);
        self.leave(thread);
        self.ports.get_mut(&port).unwrap().line.push(thread);
        self.set(
            thread,
            Now::At {
                port,
                level,
                ticket: None,
                requested: false,
            },
        );

        Stopped::Wait {
            port,
            became_readable,
            satisfies_request: requested,
        }
    }

    fn set(&mut self, thread: ThreadId, now: Now) {
        self.threads.get_mut(&thread).unwrap().now = now;
    }

    fn leave(&mut self, thread: ThreadId) {
        for port in self.ports.values_mut() {
            port.line.retain(|&other| other != thread);
        }
    }

    fn end(&mut self, process: ProcessId) {
        self.processes.get_mut(&process).unwrap().ended = true;
        for port in self.ports.values_mut() {
            port.foreign.retain(|&other| other != process);
        }
        for thread in self.threads_of(process) {
            self.leave(thread);
            self.set(thread, Now::Ended);
        }
    }

    fn threads_of(&self, process: ProcessId) -> Vec<ThreadId> {
        self.threads
            .iter()
            .filter(|(_, record)| record.process == process)
            .map(|(&thread, _)| thread)
            .collect()
    }

    /// Repeats the moves in the order that the library chose. Each thread has to
    /// be the first of those that are meant at its port, and none may be left.
    fn follow(&mut self, moves: &Moves, meant: impl Fn(&Self, ThreadId) -> bool) {
        for &(thread, stopped) in moves {
            let Now::At { port, level, .. } = self.threads[&thread].now else {
                panic!("{thread:?} moved and stood nowhere");
            };
            let first = self.ports[&port]
                .line
                .iter()
                .copied()
                .find(|&other| meant(self, other));
            assert_eq!(first, Some(thread), "the order of {port:?}");
            assert_eq!(self.go(thread, level + 1), stopped);
        }

        let left: Vec<_> = self
            .ports
            .values()
            .flat_map(|port| &port.line)
            .filter(|&&thread| meant(self, thread))
            .collect();
        assert!(left.is_empty(), "{left:?} did not move");
    }

    fn receive(&mut self, port: PortId) -> Delivery {
        if !self.readable(port) {
            return Delivery::Empty;
        }
        if self.count > u64::MAX >> PLACE_BITS {
            return Delivery::NoTicket;
        }

        let line = &self.ports[&port].line;
        let thread = *line.iter().find(|&&thread| self.waits(thread)).unwrap();
        let ticket = self.count << PLACE_BITS | u64::from(World::place(thread));
        self.count += 1;
        let Now::At { ticket: held, .. } = &mut self.threads.get_mut(&thread).unwrap().now else {
            unreachable!()
        };
        *held = Some(ticket);

        Delivery::Deliver {
            thread,
            ticket: ticket.try_into().unwrap(),
        }
    }

    fn holder(&self, at: PortId, given: u64) -> Option<ThreadId> {
        self.threads
            .iter()
            .find(|(_, record)| {
                self.is_open(at)
                    && matches!(record.now, Now::At { port, ticket: Some(ticket), .. }
                        if port == at && ticket == given)
            })
            .map(|(&thread, _)| thread)
    }

    fn answer(&mut self, (port, ticket): (PortId, u64), action: Action) -> Answered {
        let Some(thread) = self.holder(port, ticket) else {
            return Answered::NotFound;
        };
        let Now::At {
            level, requested, ..
        } = self.threads[&thread].now
        else {
            unreachable!()
        };

        match (action, self.is_foreign(thread).is_some()) {
            (Action::Resume, _) => {
                self.leave(thread);
                self.set(thread, Now::Running { requested });
                Answered::Runs
            }
            (Action::PassOn, false) => Answered::Moved(self.go(thread, level + 1)),
            (Action::End, true) => {
                self.leave(thread);
                self.set(thread, Now::Ended);
                Answered::Ended
            }
            (Action::PassOn, true) | (Action::End, false) => Answered::Unsupported,
        }
    }

    fn request(&mut self, port: PortId, thread: ThreadId) -> Request {
        if self.is_foreign(thread) != Some(port) || !self.is_open(port) {
            return Request::Void;
        }

        match &mut self.threads.get_mut(&thread).unwrap().now {
            Now::Created | Now::Ended => Request::Void,
            Now::Running { requested } => {
                *requested = true;
                Request::Asked {
                    stands_at_port: false,
                }
            }
            Now::At { requested, .. } => {
                *requested = true;
                Request::Asked {
                    stands_at_port: true,
                }
            }
        }
    }

    /// Does `op` and compares what came out with what the library said.
    fn apply(&mut self, op: Op, outcome: &Outcome) {
        let expected = match op {
            // The numbers come from the kernel, see `Run::add`.
            Op::New(_) => return,
            Op::Start(thread) => {
                self.set(thread, Now::Running { requested: false });
                Outcome::Nothing
            }
            Op::Stop(thread) => Outcome::Stop(self.go(thread, 0)),
            Op::Receive(port) => Outcome::Receive(self.receive(port)),
            Op::Answer(port, ticket, action) => {
                Outcome::Answer(self.answer((port, ticket), action))
            }
            Op::Request(port, thread) => Outcome::Request(self.request(port, thread)),
            Op::Skip(thread, port) => {
                self.threads.get_mut(&thread).unwrap().skip = port;
                Outcome::Nothing
            }
            Op::BindThread(thread, port) => {
                self.threads.get_mut(&thread).unwrap().bound = Some(port);
                Outcome::Nothing
            }
            Op::BindProcess(process, port) => {
                self.processes.get_mut(&process).unwrap().bound = Some(port);
                Outcome::Nothing
            }
            Op::UnbindThread(thread) => {
                self.threads.get_mut(&thread).unwrap().bound = None;
                let Outcome::Moves(moves) = outcome else {
                    panic!("{outcome:?}");
                };
                self.follow(moves, |model, other| {
                    other == thread && matches!(model.threads[&other].now, Now::At { level: 0, .. })
                });
                return;
            }
            Op::UnbindProcess(process) => {
                self.processes.get_mut(&process).unwrap().bound = None;
                let Outcome::Moves(moves) = outcome else {
                    panic!("{outcome:?}");
                };
                self.follow(moves, |model, other| {
                    let record = &model.threads[&other];
                    record.process == process && matches!(record.now, Now::At { level: 1, .. })
                });
                return;
            }
            Op::Close(port) => {
                self.ports.get_mut(&port).unwrap().closed = true;
                Outcome::Nothing
            }
            Op::Reap(port) => {
                let Outcome::Reap(step, moves) = outcome else {
                    panic!("{outcome:?}");
                };
                self.reap(port, (*step, moves));
                return;
            }
            Op::EndProcess(process) => {
                self.end(process);
                Outcome::Nothing
            }
            Op::ForgetProcess(process) => {
                self.processes.remove(&process);
                Outcome::Nothing
            }
            Op::ForgetThread(thread) => {
                self.threads.remove(&thread);
                Outcome::Nothing
            }
            Op::ForgetPort(port) => {
                self.ports.remove(&port);
                Outcome::Nothing
            }
        };

        assert_eq!(*outcome, expected);
    }

    fn reap(&mut self, port: PortId, (step, moves): (Step, &Moves)) {
        let record = &self.ports[&port];
        let expected = match (record.foreign.first(), record.line.first()) {
            (Some(&process), _) => Step::EndProcess(process),
            (None, Some(thread)) => Step::Move(self.threads[thread].process),
            (None, None) => Step::Done,
        };
        assert_eq!(step, expected);

        match step {
            Step::EndProcess(process) => self.end(process),
            Step::Move(process) => self.follow(moves, |model, other| {
                let record = &model.threads[&other];
                record.process == process
                    && matches!(record.now, Now::At { port: at, .. } if at == port)
            }),
            Step::Done => {}
        }
    }
}

/// xorshift64, which is enough to choose among operations.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        usize::try_from((self.0 >> 16) % u64::try_from(limit).unwrap()).unwrap()
    }

    fn pick<T>(&mut self, items: impl IntoIterator<Item = T>) -> Option<T> {
        let mut items: Vec<T> = items.into_iter().collect();
        if items.is_empty() {
            return None;
        }

        let index = self.below(items.len());
        Some(items.swap_remove(index))
    }
}

struct Run {
    kernel: Kernel,
    model: Model,
    random: Random,
    /// Every ticket that was given out, with its port.
    history: Vec<(PortId, u64)>,
    generations: BTreeMap<u32, u32>,
    seen: BTreeSet<&'static str>,
}

impl Run {
    fn new(seed: u64) -> Self {
        let mut run = Self {
            kernel: Kernel::new(),
            model: Model {
                threads: BTreeMap::new(),
                processes: BTreeMap::new(),
                ports: BTreeMap::new(),
                outer: None,
                count: 1,
            },
            random: Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            history: Vec::new(),
            generations: BTreeMap::new(),
            seen: BTreeSet::new(),
        };

        // Half of the runs have a third level, so that threads of a process port
        // have a place to go. A few run out of tickets.
        if seed.is_multiple_of(2) {
            run.step(Op::New(New::Port(None)));
            let outer = run.model.ports.keys().next().copied();
            run.kernel.outer = outer;
            run.model.outer = outer;
        }
        if seed.is_multiple_of(8) {
            let count = (u64::MAX >> PLACE_BITS) - 99;
            run.kernel.tickets = Tickets::starting_at(count);
            run.model.count = count;
        }

        run
    }

    /// A legal operation, or `None` if the one that was drawn has no subject. The
    /// weights keep processes alive, so that many threads stand at the ports.
    fn draw(&mut self) -> Option<Op> {
        let model = &self.model;
        let random = &mut self.random;
        let live = |process: &ProcessId| !model.processes[process].ended;
        let open: Vec<_> = model
            .ports
            .keys()
            .copied()
            .filter(|&port| model.is_open(port))
            .collect();
        let closed: Vec<_> = model
            .ports
            .keys()
            .copied()
            .filter(|port| model.ports[port].closed)
            .collect();
        let any_thread = |random: &mut Random| random.pick(model.threads.keys().copied());
        let any_port = |random: &mut Random| random.pick(model.ports.keys().copied());

        match random.below(100) {
            0..3 if model.ports.len() < PORTS => {
                let natives = model.processes.keys().copied().filter(live);
                let natives = natives.filter(|id| model.processes[id].foreign.is_none());
                let receiver = match random.below(3) {
                    0 => None,
                    _ => Some(random.pick(natives)?),
                };
                Some(Op::New(New::Port(receiver)))
            }
            3..5 if model.processes.len() < PROCESSES => Some(Op::New(New::Process(None))),
            5..8 if model.processes.len() < PROCESSES => {
                Some(Op::New(New::Process(Some(random.pick(open)?))))
            }
            8..12 => {
                let process = random.pick(model.processes.keys().copied().filter(live))?;
                (model.threads_of(process).len() < THREADS_PER_PROCESS)
                    .then_some(Op::New(New::Thread(process)))
            }
            12..14 => {
                let ended = model.threads.iter();
                let ended = ended.filter(|(_, record)| record.now == Now::Ended);
                Some(Op::ForgetThread(random.pick(ended)?.0.to_owned()))
            }
            14..20 => {
                let created = model.threads.iter();
                let created = created.filter(|(_, record)| record.now == Now::Created);
                let created = created.map(|(&thread, _)| thread);
                Some(Op::Start(random.pick(created)?))
            }
            20..40 => {
                let running = model
                    .threads
                    .iter()
                    .filter(|(_, record)| matches!(record.now, Now::Running { .. }))
                    .map(|(&thread, _)| thread);
                let thread = random.pick(running)?;
                // Mostly one that finds a port, or few processes would live long.
                let has_port = model.ports_of(thread).into_iter().flatten();
                let has_port = has_port.into_iter().any(|port| model.is_open(port));
                (has_port || random.below(16) == 0).then_some(Op::Stop(thread))
            }
            40..55 => {
                let readable = open.into_iter().filter(|&port| model.readable(port));
                let port = match random.below(6) {
                    0 => any_port(random),
                    _ => random.pick(readable),
                };
                Some(Op::Receive(port?))
            }
            55..73 => {
                let (port, ticket) =
                    if random.below(8) == 0 {
                        // An old ticket, at its port or at another one.
                        let (port, ticket) = random.pick(self.history.iter().copied())?;
                        if model.ports.contains_key(&port) && random.below(2) == 0 {
                            (port, ticket)
                        } else {
                            (any_port(random)?, ticket)
                        }
                    } else {
                        random.pick(model.threads.values().filter_map(
                            |record| match record.now {
                                Now::At {
                                    port,
                                    ticket: Some(ticket),
                                    ..
                                } => Some((port, ticket)),
                                Now::Created
                                | Now::Running { .. }
                                | Now::At { .. }
                                | Now::Ended => None,
                            },
                        ))?
                    };
                let action = match random.below(8) {
                    0..5 => Action::Resume,
                    5..7 => Action::PassOn,
                    _ => Action::End,
                };
                Some(Op::Answer(port, ticket, action))
            }
            73..80 => {
                let thread = any_thread(random)?;
                let port = match model.is_foreign(thread) {
                    Some(own) if model.ports.contains_key(&own) && random.below(8) > 0 => own,
                    _ => any_port(random)?,
                };
                Some(Op::Request(port, thread))
            }
            80..82 => {
                let natives = model.threads.keys().copied();
                let native = random.pick(natives.filter(|&id| model.is_foreign(id).is_none()))?;
                // Mostly none, or few faults would find a port.
                let port = (random.below(3) == 0).then(|| any_port(random)).flatten();
                Some(Op::Skip(native, port))
            }
            82..87 => {
                let thread = any_thread(random)?;
                let is_free = model.is_foreign(thread).is_none()
                    && model.threads[&thread].now != Now::Ended
                    && !model.threads[&thread]
                        .bound
                        .is_some_and(|port| model.is_open(port));
                let port = random.pick(open)?;
                is_free.then_some(Op::BindThread(thread, port))
            }
            87..91 => {
                let process = random.pick(model.processes.keys().copied().filter(live))?;
                let record = &model.processes[&process];
                let is_free = record.foreign.is_none()
                    && !record.bound.is_some_and(|port| model.is_open(port));
                let port = random.pick(open)?;
                is_free.then_some(Op::BindProcess(process, port))
            }
            91..93 => {
                let thread = any_thread(random)?;
                (model.is_foreign(thread).is_none()).then_some(Op::UnbindThread(thread))
            }
            93 => {
                let process = random.pick(model.processes.keys().copied())?;
                (model.processes[&process].foreign.is_none()).then_some(Op::UnbindProcess(process))
            }
            94 if random.below(3) > 0 => {
                // The reaper marks a port whose service has ended.
                let unmarked = model.ports.keys().copied();
                let unmarked = unmarked.filter(|id| !model.ports[id].closed && !model.is_open(*id));
                Some(Op::Close(random.pick(unmarked)?))
            }
            94 => {
                let port = random.pick(open)?;
                // The outer port stays longer than the others.
                (model.outer != Some(port) || random.below(20) == 0).then_some(Op::Close(port))
            }
            95..97 => Some(Op::Reap(random.pick(closed)?)),
            97 => {
                let process = random.pick(model.processes.keys().copied())?;
                (random.below(3) == 0).then_some(Op::EndProcess(process))
            }
            98 => {
                let ended = model.processes.keys().copied().filter(|id| !live(id));
                Some(Op::ForgetProcess(random.pick(ended)?))
            }
            99 => {
                let done = closed.into_iter().filter(|port| {
                    let record = &model.ports[port];
                    record.line.is_empty() && record.foreign.is_empty()
                });
                Some(Op::ForgetPort(random.pick(done)?))
            }
            _ => None,
        }
    }

    fn step(&mut self, op: Op) {
        self.note_gap(op);
        let kernel = &mut self.kernel;
        let outcome = match op {
            Op::New(new) => {
                self.add(new);
                Outcome::Nothing
            }
            Op::Start(thread) => {
                kernel.start(thread);
                Outcome::Nothing
            }
            Op::Stop(thread) => Outcome::Stop(kernel.stop(thread)),
            Op::Receive(port) => Outcome::Receive(kernel.receive(port)),
            Op::Answer(port, ticket, action) => {
                Outcome::Answer(kernel.answer((port, ticket), action))
            }
            Op::Request(port, thread) => Outcome::Request(kernel.request(port, thread)),
            Op::Skip(thread, port) => {
                match port {
                    Some(port) => kernel.skips.insert(thread, port),
                    None => kernel.skips.remove(&thread),
                };
                Outcome::Nothing
            }
            Op::BindThread(thread, port) => {
                kernel.thread_ports.insert(thread, port);
                Outcome::Nothing
            }
            Op::BindProcess(process, port) => {
                kernel.process_ports.insert(process, port);
                Outcome::Nothing
            }
            Op::UnbindThread(thread) => Outcome::Moves(kernel.unbind_thread(thread)),
            Op::UnbindProcess(process) => Outcome::Moves(kernel.unbind_process(process)),
            Op::Close(port) => {
                kernel.close(port);
                Outcome::Nothing
            }
            Op::Reap(port) => {
                let (step, moves) = kernel.reap_step(port);
                Outcome::Reap(step, moves)
            }
            Op::EndProcess(process) => {
                kernel.end(process);
                Outcome::Nothing
            }
            Op::ForgetProcess(process) => {
                kernel.world.processes.remove(&process);
                Outcome::Nothing
            }
            Op::ForgetThread(thread) => {
                kernel.world.threads.remove(&thread);
                Outcome::Nothing
            }
            Op::ForgetPort(port) => {
                kernel.world.ports.remove(&port);
                Outcome::Nothing
            }
        };

        self.note(op, &outcome);
        self.model.apply(op, &outcome);
        self.compare();
    }

    /// Notes an operation at a port whose service has ended and that has no mark, if
    /// it would do something at an open port.
    fn note_gap(&mut self, op: Op) {
        let model = &self.model;
        let in_gap = |port: PortId| {
            let record = model.ports.get(&port);
            record.is_some_and(|record| !record.closed) && !model.is_open(port)
        };

        let name = match op {
            Op::Receive(port) if in_gap(port) => {
                let line = &model.ports[&port].line;
                line.iter()
                    .any(|&thread| model.waits(thread))
                    .then_some("gap: receive")
            }
            Op::Answer(at, given, _) if in_gap(at) => {
                let holds = |record: &ModelThread| {
                    matches!(record.now, Now::At { port, ticket: Some(ticket), .. }
                        if port == at && ticket == given)
                };
                model.threads.values().any(holds).then_some("gap: look")
            }
            Op::Request(port, thread) if in_gap(port) => {
                let is_live = matches!(
                    model.threads[&thread].now,
                    Now::Running { .. } | Now::At { .. }
                );
                (is_live && model.is_foreign(thread) == Some(port)).then_some("gap: request")
            }
            Op::Stop(thread) => {
                let mut ports = model.ports_of(thread).into_iter().flatten();
                ports.any(in_gap).then_some("gap: stop")
            }
            Op::New(_)
            | Op::Start(_)
            | Op::Receive(_)
            | Op::Answer(..)
            | Op::Request(..)
            | Op::Skip(..)
            | Op::BindThread(..)
            | Op::BindProcess(..)
            | Op::UnbindThread(_)
            | Op::UnbindProcess(_)
            | Op::Close(_)
            | Op::Reap(_)
            | Op::EndProcess(_)
            | Op::ForgetProcess(_)
            | Op::ForgetThread(_)
            | Op::ForgetPort(_) => None,
        };
        self.seen.extend(name);
    }

    /// Makes a record with the same number on both sides. A thread takes the
    /// next free place, as a new generation of it.
    fn add(&mut self, new: New) {
        match new {
            New::Port(receiver) => {
                let port = match receiver {
                    Some(process) => self.kernel.port_of(process),
                    None => self.kernel.port(),
                };
                let record = ModelPort {
                    receiver,
                    ..ModelPort::default()
                };
                self.model.ports.insert(port, record);
            }
            New::Process(port) => {
                let process = match port {
                    Some(port) => self.kernel.foreign(port),
                    None => self.kernel.native(),
                };
                if let Some(port) = port {
                    let port = self.model.ports.get_mut(&port).unwrap();
                    port.foreign.push(process);
                }
                self.model.processes.insert(
                    process,
                    ModelProcess {
                        foreign: port,
                        bound: None,
                        ended: false,
                    },
                );
            }
            New::Thread(process) => {
                // From the middle of the places on, so that all bits are in use.
                let places = (1_000..1 << PLACE_BITS).chain(500..1_000);
                let mut free = places.filter(|&place| self.kernel.world.thread_at(place).is_none());
                let place = free.next().unwrap();
                let generation = self.generations.entry(place).or_default();
                *generation += 1;
                let number = *generation << PLACE_BITS | place;
                let thread = ThreadId::new(NonZeroU32::new(number).unwrap());
                let record = ThreadRecord::new(process);
                self.kernel.world.threads.insert(thread, record);
                self.model.threads.insert(
                    thread,
                    ModelThread {
                        process,
                        foreign: self.model.processes[&process].foreign,
                        bound: None,
                        skip: None,
                        now: Now::Created,
                    },
                );
            }
        }
    }

    fn note(&mut self, op: Op, outcome: &Outcome) {
        if let (Op::Receive(port), Outcome::Receive(Delivery::Deliver { ticket, .. })) =
            (op, outcome)
        {
            self.history.push((port, ticket.get()));
        }

        let seen = &mut self.seen;
        let mut stopped = |stopped: &Stopped| {
            seen.insert(match stopped {
                Stopped::End(EndReason::Faulted) => "faulted",
                Stopped::End(EndReason::PortClosed) => "port closed",
                Stopped::Wait {
                    satisfies_request: true,
                    ..
                } => "satisfied",
                Stopped::Wait {
                    became_readable: true,
                    ..
                } => "readable",
                Stopped::Wait { .. } => "behind",
            });
        };
        let name = match outcome {
            Outcome::Nothing => return,
            Outcome::Stop(one) => return stopped(one),
            Outcome::Moves(moves) => {
                moves.iter().for_each(|(_, one)| stopped(one));
                if moves.len() < 2 {
                    return;
                }
                "several moved by unbind"
            }
            Outcome::Reap(step, moves) => match step {
                Step::EndProcess(_) => "reaper ends",
                Step::Move(_) if moves.len() > 1 => "reaper moves several",
                Step::Move(_) => "reaper moves",
                Step::Done => "reaper done",
            },
            Outcome::Receive(Delivery::Deliver { .. }) => "delivered",
            Outcome::Receive(Delivery::Empty) => "empty",
            Outcome::Receive(Delivery::NoTicket) => "no ticket",
            Outcome::Answer(Answered::NotFound) => "void ticket",
            Outcome::Answer(Answered::Unsupported) => "unsupported",
            Outcome::Answer(Answered::Runs) => "resumed",
            Outcome::Answer(Answered::Moved(_)) => "passed on",
            Outcome::Answer(Answered::Ended) => "thread ended",
            Outcome::Request(Request::Void) => "void request",
            Outcome::Request(Request::Asked {
                stands_at_port: true,
            }) => "asked at a port",
            Outcome::Request(Request::Asked {
                stands_at_port: false,
            }) => "asked while running",
        };
        seen.insert(name);
    }

    fn compare(&mut self) {
        let (kernel, model) = (&mut self.kernel, &self.model);

        let mut standing = Vec::new();
        for (&port, expected) in &model.ports {
            let line = kernel.line(port);
            assert_eq!(line, expected.line, "the line of {port:?}");
            assert_eq!(kernel.foreign_at(port), expected.foreign);
            assert_eq!(kernel.is_readable(port), model.readable(port));
            let first = line.iter().copied().find(|&thread| model.waits(thread));
            assert_eq!(kernel.world.ports[&port].first_waiting, first);
            standing.extend(line);
        }
        let count = standing.len();
        standing.sort_unstable();
        standing.dedup();
        assert_eq!(standing.len(), count, "a thread stands at two ports");

        for (&process, expected) in &model.processes {
            let mode = match (expected.ended, expected.foreign) {
                (true, _) => None,
                (false, Some(_)) => Some(Mode::Foreign),
                (false, None) => Some(Mode::Native),
            };
            assert_eq!(kernel.world.processes[&process].mode(), mode);

            // At each port the threads of a process have the order of its line.
            let own = kernel.standing(process);
            assert!(!expected.ended || own.is_empty());
            let mut found = 0;
            for (&port, record) in &model.ports {
                let of_process = |thread: &&ThreadId| model.threads[*thread].process == process;
                let line: Vec<_> = record.line.iter().filter(of_process).copied().collect();
                let at_port = |thread: &&ThreadId| {
                    kernel.world.threads[*thread].standing_at().map(|at| at.0) == Some(port)
                };
                let own: Vec<_> = own.iter().filter(at_port).copied().collect();
                assert_eq!(own, line, "{process:?} at {port:?}");
                found += line.len();
            }
            assert_eq!(own.len(), found);
        }

        for (&thread, expected) in &model.threads {
            let now = match kernel.world.threads[&thread].state {
                _ if kernel.has_ended(thread) => Now::Ended,
                ThreadState::Created => Now::Created,
                ThreadState::Running { requested } => Now::Running { requested },
                ThreadState::Standing(stand) => Now::At {
                    port: stand.port,
                    level: stand.level.index(),
                    ticket: match stand.report {
                        Report::Waiting => None,
                        Report::Delivered(ticket) => Some(ticket.get()),
                    },
                    requested: stand.requested,
                },
                ThreadState::Ended => Now::Ended,
            };
            assert_eq!(now, expected.now, "{thread:?}");
        }

        // The last tickets, which are those that can still be good, at each port.
        for &(_, ticket) in self.history.iter().rev().take(6) {
            for &port in model.ports.keys() {
                let held = match look(&kernel.world, port, ticket) {
                    Look::Held { thread, .. } => Some(thread),
                    Look::Void => None,
                };
                assert_eq!(held, model.holder(port, ticket), "{ticket} at {port:?}");
            }
        }
    }
}

/// Runs one seed and returns the results that it reached.
fn run(seed: u64) -> BTreeSet<&'static str> {
    let mut run = Run::new(seed);
    let mut done = Vec::new();
    for _ in 0..STEPS {
        let Some(op) = run.draw() else { continue };
        done.push(op);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run.step(op)));
        if let Err(cause) = result {
            let last = &done[done.len().saturating_sub(12)..];
            eprintln!("seed {seed}, step {}, last: {last:#?}", done.len());
            std::panic::resume_unwind(cause);
        }
    }

    assert!(
        run.history.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "tickets rise"
    );

    run.seen
}

#[test]
fn random_orders_match_a_model_without_links() {
    // The seeds do not depend on each other, so four threads share them.
    let seen: BTreeSet<_> = std::thread::scope(|scope| {
        let seeds = |group| (1..=SEEDS).skip(group).step_by(4);
        // All are started before the first one is joined.
        let groups: Vec<_> = (0..4)
            .map(|group| scope.spawn(move || seeds(group).flat_map(run).collect::<Vec<_>>()))
            .collect();

        groups
            .into_iter()
            .flat_map(|group| group.join().expect("a run failed"))
            .collect()
    });

    // The runs reach every result, so a missing one is a fault of the test.
    let results = [
        "asked at a port",
        "asked while running",
        "behind",
        "delivered",
        "empty",
        "faulted",
        "gap: look",
        "gap: receive",
        "gap: request",
        "gap: stop",
        "no ticket",
        "passed on",
        "port closed",
        "readable",
        "reaper done",
        "reaper ends",
        "reaper moves",
        "reaper moves several",
        "resumed",
        "satisfied",
        "several moved by unbind",
        "thread ended",
        "unsupported",
        "void request",
        "void ticket",
    ];
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), results);
}
