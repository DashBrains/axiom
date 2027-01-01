//! A small kernel around the library: records in maps, bindings, and the holds
//! that ADR 0050 describes. It keeps nothing about ports, lines, or tickets that
//! the library should know.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::vec::Vec;

use crate::lists::{AtPort, Ends, ForeignAt, List, OfProcess};
use crate::records::{Report, Stand, ThreadState};
use crate::*;

mod orders;
mod random;
mod table;

/// The model uses reusable object places to exercise generation changes.
const PLACE_BITS: u32 = 10;

#[derive(Default)]
struct World {
    threads: BTreeMap<ThreadId, ThreadRecord>,
    processes: BTreeMap<ProcessId, ProcessRecord>,
    ports: BTreeMap<PortId, PortRecord>,
    /// The process that holds the receiver of a port. A port that is not here has
    /// one that never ends.
    receivers: BTreeMap<PortId, ProcessId>,
    /// How often the library asked for a record.
    lookups: std::cell::Cell<usize>,
}

impl World {
    fn occupies(&self, place: u32) -> bool {
        let mask = (1 << PLACE_BITS) - 1;
        self.threads
            .keys()
            .any(|thread| thread.get().get() & mask == place)
    }

    fn assert_ticket_trees(&self) {
        let mut delivered = BTreeMap::<PortId, BTreeSet<ThreadId>>::new();
        for (&thread, record) in &self.threads {
            if let ThreadState::Standing(Stand {
                port,
                report: Report::Delivered(_),
                ..
            }) = record.state
            {
                delivered.entry(port).or_default().insert(thread);
            } else {
                assert_eq!(
                    record.ticket_children.branches(),
                    [None, None],
                    "{thread:?} has links without a delivered ticket"
                );
            }
        }

        for (&port, record) in &self.ports {
            let expected = delivered.remove(&port).unwrap_or_default();
            let mut visited = BTreeSet::new();
            let mut pending = Vec::new();
            if let Some(root) = record.ticket_root {
                pending.push((root, 0, 0_u64));
            }
            while let Some((thread, depth, prefix)) = pending.pop() {
                assert!(depth <= 54, "{thread:?} is below depth 54 at {port:?}");
                assert!(
                    visited.insert(thread),
                    "{thread:?} appears twice at {port:?}"
                );
                let record = &self.threads[&thread];
                let ThreadState::Standing(Stand {
                    port: actual_port,
                    report: Report::Delivered(ticket),
                    ..
                }) = record.state
                else {
                    panic!("{thread:?} has no delivered report at {port:?}");
                };
                assert_eq!(actual_port, port, "{thread:?} is indexed at the wrong port");
                assert_eq!(ticket.get() & ((1 << depth) - 1), prefix, "ticket {ticket}");
                for (bit, child) in [0_u64, 1]
                    .into_iter()
                    .zip(record.ticket_children.branches())
                {
                    if let Some(child) = child {
                        pending.push((child, depth + 1, prefix | (bit << depth)));
                    }
                }
            }
            assert_eq!(visited, expected, "delivered tickets at {port:?}");
        }
        assert!(delivered.is_empty(), "delivered reports at absent ports");
    }

    fn count(&self) {
        self.lookups.set(self.lookups.get() + 1);
    }
}

impl Records for World {
    fn thread(&self, thread: ThreadId) -> Option<&ThreadRecord> {
        self.count();
        self.threads.get(&thread)
    }

    fn thread_mut(&mut self, thread: ThreadId) -> Option<&mut ThreadRecord> {
        self.count();
        self.threads.get_mut(&thread)
    }

    fn process(&self, process: ProcessId) -> Option<&ProcessRecord> {
        self.count();
        self.processes.get(&process)
    }

    fn process_mut(&mut self, process: ProcessId) -> Option<&mut ProcessRecord> {
        self.count();
        self.processes.get_mut(&process)
    }

    fn port(&self, port: PortId) -> Option<&PortRecord> {
        self.count();
        self.ports.get(&port)
    }

    fn port_mut(&mut self, port: PortId) -> Option<&mut PortRecord> {
        self.count();
        self.ports.get_mut(&port)
    }

    fn receiver_has_ended(&self, port: PortId) -> bool {
        self.count();
        self.receivers.get(&port).is_some_and(|process| {
            let process = self.processes.get(process);
            process.is_none_or(|process| process.mode().is_none())
        })
    }
}

/// The items of a list from both ends. They must be the same.
fn items<L: List<World>>(world: &mut World, list: L) -> Vec<L::Item>
where
    L::Item: PartialEq + std::fmt::Debug,
{
    let Ends { first, last } = *list.ends(world);
    let (mut forward, mut next) = (Vec::new(), first);
    while let Some(item) = next {
        forward.push(item);
        assert!(forward.len() < 1000, "a list is a circle");
        next = list.links(world, item).next;
    }
    let (mut backward, mut previous) = (Vec::new(), last);
    while let Some(item) = previous {
        backward.push(item);
        assert!(backward.len() < 1000, "a list is a circle");
        previous = list.links(world, item).previous;
    }

    backward.reverse();
    assert_eq!(forward, backward, "the links of a list differ by direction");

    forward
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Resume,
    PassOn,
    End,
}

/// What `fault_answer` did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answered {
    NotFound,
    Unsupported,
    Runs,
    Moved(Stopped),
    Ended,
}

type Moves = Vec<(ThreadId, Stopped)>;

struct Kernel {
    world: World,
    tickets: Tickets,
    thread_ports: BTreeMap<ThreadId, PortId>,
    process_ports: BTreeMap<ProcessId, PortId>,
    skips: BTreeMap<ThreadId, PortId>,
    /// A port of a level around the process, for the form of the way.
    outer: Option<PortId>,
    last_number: u32,
}

impl Kernel {
    fn new() -> Self {
        Self {
            world: World::default(),
            tickets: Tickets::new(),
            thread_ports: BTreeMap::new(),
            process_ports: BTreeMap::new(),
            skips: BTreeMap::new(),
            outer: None,
            last_number: 0,
        }
    }

    fn number(&mut self) -> NonZeroU32 {
        self.last_number += 1;
        NonZeroU32::new(self.last_number).unwrap()
    }

    fn port(&mut self) -> PortId {
        let port = PortId::new(self.number());
        self.world.ports.insert(port, PortRecord::new());
        port
    }

    /// A port whose receiver is a handle of `process`.
    fn port_of(&mut self, process: ProcessId) -> PortId {
        let port = self.port();
        self.world.receivers.insert(port, process);
        port
    }

    fn native(&mut self) -> ProcessId {
        let process = ProcessId::new(self.number());
        self.world.processes.insert(process, ProcessRecord::new());
        process
    }

    fn foreign(&mut self, port: PortId) -> ProcessId {
        let process = self.native();
        create_foreign(&mut self.world, process, port);
        self.process_ports.insert(process, port);
        process
    }

    fn created(&mut self, process: ProcessId) -> ThreadId {
        let thread = ThreadId::new(self.number());
        self.world
            .threads
            .insert(thread, ThreadRecord::new(process));
        thread
    }

    fn running(&mut self, process: ProcessId) -> ThreadId {
        let thread = self.created(process);
        self.start(thread);
        thread
    }

    fn start(&mut self, thread: ThreadId) {
        start(&mut self.world, thread);
    }

    fn ports_of(&self, thread: ThreadId) -> Vec<Option<PortId>> {
        let process = self.world.threads[&thread].process();
        let mut ports = vec![
            self.thread_ports.get(&thread).copied(),
            self.process_ports.get(&process).copied(),
        ];
        if self.outer.is_some() {
            ports.push(self.outer);
        }

        ports
            .into_iter()
            .map(|port| port.filter(|port| self.world.ports.contains_key(port)))
            .collect()
    }

    fn stop(&mut self, thread: ThreadId) -> Stopped {
        let ports = self.ports_of(thread);
        let way = Way {
            ports: &ports,
            skip: self.skips.get(&thread).copied(),
        };
        stop(&mut self.world, thread, way)
    }

    fn outward(&mut self, thread: ThreadId) -> Stopped {
        let ports = self.ports_of(thread);
        let way = Way {
            ports: &ports,
            skip: self.skips.get(&thread).copied(),
        };
        move_outward(&mut self.world, thread, way)
    }

    fn receive(&mut self, port: PortId) -> Delivery {
        self.tickets.receive(&mut self.world, port)
    }

    /// Receives the report of `thread`, which must be the first, and returns the
    /// ticket.
    fn deliver(&mut self, port: PortId, thread: ThreadId) -> u64 {
        match self.receive(port) {
            Delivery::Deliver {
                thread: first,
                ticket,
            } => {
                assert_eq!(first, thread, "another thread was first in line");
                ticket.get()
            }
            other @ (Delivery::Empty | Delivery::NoTicket) => panic!("no report: {other:?}"),
        }
    }

    fn answer(&mut self, (port, ticket): (PortId, u64), action: Action) -> Answered {
        let Look::Held { thread, mode } = look(&self.world, port, ticket) else {
            return Answered::NotFound;
        };

        match (action, mode) {
            (Action::Resume, _) => {
                resume(&mut self.world, thread);
                Answered::Runs
            }
            (Action::PassOn, Mode::Native) => Answered::Moved(self.outward(thread)),
            (Action::End, Mode::Foreign) => {
                end_thread(&mut self.world, thread);
                Answered::Ended
            }
            (Action::PassOn, Mode::Foreign) | (Action::End, Mode::Native) => Answered::Unsupported,
        }
    }

    fn request(&mut self, port: PortId, thread: ThreadId) -> Request {
        request(&mut self.world, port, thread)
    }

    /// `fault_bind` with 0 for a thread.
    fn unbind_thread(&mut self, thread: ThreadId) -> Moves {
        self.thread_ports.remove(&thread);
        match self.world.threads[&thread].standing_at() {
            Some((_, Level::THREAD)) => vec![(thread, self.outward(thread))],
            _ => Vec::new(),
        }
    }

    /// `fault_bind` with 0 for a process.
    fn unbind_process(&mut self, process: ProcessId) -> Moves {
        self.process_ports.remove(&process);
        self.move_all(process, At::Level(Level::PROCESS))
    }

    fn move_all(&mut self, process: ProcessId, at: At) -> Moves {
        let mut moves = Vec::new();
        while let Some(thread) = next_standing(&self.world, process, at) {
            let stopped = self.outward(thread);
            moves.push((thread, stopped));
            assert!(moves.len() < 1000, "{process:?} moves without an end");
            if matches!(stopped, Stopped::End(_)) {
                assert_eq!(next_standing(&self.world, process, at), None);
            }
        }

        moves
    }

    fn close(&mut self, port: PortId) {
        self.world.ports.get_mut(&port).unwrap().close();
    }

    /// One hold of the reaper for a closed port.
    fn reap_step(&mut self, port: PortId) -> (Step, Moves) {
        let step = reaper_step(&mut self.world, port);
        let moves = match step {
            Step::Move(process) => self.move_all(process, At::Port(port)),
            Step::EndProcess(_) | Step::Done => Vec::new(),
        };

        (step, moves)
    }

    /// All the work for a closed port: the processes that ended without a move,
    /// and the threads that moved.
    fn reap(&mut self, port: PortId) -> (Vec<ProcessId>, Moves) {
        let (mut ended, mut moves) = (Vec::new(), Vec::new());
        for _ in 0..1000 {
            let (step, moved) = self.reap_step(port);
            moves.extend(moved);
            match step {
                Step::EndProcess(process) => ended.push(process),
                Step::Move(_) => {}
                Step::Done => return (ended, moves),
            }
        }

        panic!("the work for {port:?} has no end");
    }

    fn end(&mut self, process: ProcessId) {
        end_process(&mut self.world, process);
    }

    fn line(&mut self, port: PortId) -> Vec<ThreadId> {
        items(&mut self.world, AtPort(port))
    }

    fn standing(&mut self, process: ProcessId) -> Vec<ThreadId> {
        items(&mut self.world, OfProcess(process))
    }

    fn foreign_at(&mut self, port: PortId) -> Vec<ProcessId> {
        items(&mut self.world, ForeignAt(port))
    }

    fn is_readable(&self, port: PortId) -> bool {
        is_readable(&self.world, port)
    }

    fn has_ended(&self, thread: ThreadId) -> bool {
        let record = &self.world.threads[&thread];
        let process = self.world.processes.get(&record.process());
        record.state == ThreadState::Ended || process.is_none_or(|one| one.mode().is_none())
    }
}

/// A wait at `port` that made it readable, for no request.
fn first_at(port: PortId) -> Stopped {
    Stopped::Wait {
        port,
        became_readable: true,
        satisfies_request: false,
    }
}

/// A wait at `port` behind another report, for no request.
fn behind_at(port: PortId) -> Stopped {
    Stopped::Wait {
        port,
        became_readable: false,
        satisfies_request: false,
    }
}
