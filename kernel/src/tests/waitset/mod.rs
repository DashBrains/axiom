//! `test-waitset`: one wait for many objects (ADR 0061, W2 to W4).
//!
//! The kernel test acts between two rounds of a call through the hooks, and lets the
//! reaper do one step at a time. It counts how often a wait looks at an entry. No
//! check depends on the speed of the host.
//!
//! - **Reports:** what a wait returns, in which order, and what it costs. See
//!   [`reports`].
//! - **Handles:** an entry goes with its handle, and with no other one. See
//!   [`handles`].
//! - **Signals:** each condition of each object, by a call, by a `close`, and by the
//!   end of a process. See [`signals`].
//! - **Ends:** a set that is closed, and a process that ends, step by step. See
//!   [`ends`].
//! - **Limits** and **refusals:** see [`limits`] and [`refusals`].
//! - **A program:** `wait-sets` in `tests/kernel/threadtest` uses the runtime.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

mod ends;
mod handles;
mod limits;
mod refusals;
mod reports;
mod signals;

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::wait_set::{ONCE, SetEntry, SetEvent};
use abi::{AxiomError, Handle, syscall};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use object_arena::ObjectId;

use crate::objects::wait_set::Sets;
use crate::objects::with_objects;
use crate::process::UserReturn;
use crate::scheduler::{self, Block, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, turns_until, waits_in, warm_up};
use crate::tests::job_program::JobProgram;
use crate::tests::mem_client::PAGE;
use crate::tests::processes::{Link, link};
use crate::tests::proxy::{DATA, PATH_B, Proxy, Sibling, raw};
use crate::tests::to_usize;

/// How often a wait has looked at an entry.
static LOOKS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn count_look() {
    // Counts calls only, on one CPU.
    LOOKS.fetch_add(1, Ordering::Relaxed);
}

const READABLE: Conditions = Conditions::READABLE;
const WRITABLE: Conditions = Conditions::WRITABLE;
const CLOSED: Conditions = Conditions::CLOSED;
const SETTLED: Conditions = Conditions::SETTLED;

/// Where a program has the record of an entry.
const RECORD: u64 = PATH_B + 512;
/// Where it has room for four arrays of 64 events.
const ARRAYS: u64 = DATA + PAGE;
/// The largest array.
const ALL_EVENTS: usize = abi::wait_set::MAX_EVENTS;
/// Bytes of the largest array: half a page.
const ARRAY: u64 = (ALL_EVENTS * SetEvent::SIZE) as u64;

type Reported = Result<Vec<SetEvent>, AxiomError>;

pub(super) fn run() {
    let mut c = Checks::new("waitset");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        ("reports leave nothing", reports::each as fn(&mut Checks)),
        ("nor does the work of a wait", reports::work),
        ("nor does the order of reports", reports::order),
        ("nor do changes around a round", reports::around_a_round),
        ("nor do threads that share a set", reports::shared),
        ("nor do entries that are ready no more", reports::stale),
        ("nor do absent pages", reports::pages),
        ("nor do absent records", reports::records),
        ("nor do deadlines", reports::deadlines),
        (
            "nor does a wait for room that is cancelled",
            reports::cancel,
        ),
        ("nor does the network device", reports::network),
        ("nor do handles that go away", handles::leaving),
        ("nor does a slot with a new handle", handles::reused),
        ("nor do signals", signals::each),
        ("nor does a set that is closed", ends::closing),
        ("nor does a handle that goes meanwhile", ends::handle_beside),
        ("nor do two sets that are closed at once", ends::two_closers),
        ("nor do sets that are left to the reaper", ends::left_sets),
        ("nor does a thread that ends meanwhile", ends::ended_closer),
        ("nor does a process with a full set", ends::full_set),
        ("nor does one with several sets", ends::several_sets),
        ("nor does one that many sets watch", ends::watched),
        ("nor do refused calls", refusals::calls),
        ("nor do pairs of failures", refusals::pairs),
        ("nor does version 1.0", refusals::versions),
        ("nor does a program with the runtime", program),
        // Last, because every group before has to have given back its entries.
        ("nor do limits", limits::each),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// An entry for a condition, which reports for as long as it holds.
fn entry(handle: Handle, key: u64, conditions: Conditions) -> SetEntry {
    SetEntry {
        handle: raw(handle),
        key,
        conditions: conditions.bits(),
        ..SetEntry::default()
    }
}

fn once(entry: SetEntry) -> SetEntry {
    SetEntry {
        flags: ONCE,
        ..entry
    }
}

fn paused(entry: SetEntry) -> SetEntry {
    SetEntry {
        conditions: 0,
        ..entry
    }
}

/// Makes a call that does not wait, without a turn for the reaper.
fn quick(p: &mut Proxy, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    p.post(number, args);
    assert!(turns_until(|| p.is_done()), "call {number} waits");
    p.finish()
}

fn create(p: &mut Proxy, capacity: u16) -> Result<Handle, AxiomError> {
    let set = quick(p, syscall::WAIT_SET_CREATE, [capacity.into(), 0, 0, 0, 0])?;
    Ok(crate::tests::msg::handle(set))
}

fn new_set(p: &mut Proxy, capacity: u16) -> Handle {
    create(p, capacity).expect("wait_set_create")
}

fn try_add(p: &mut Proxy, set: Handle, entry: SetEntry) -> Result<u64, AxiomError> {
    p.write(RECORD, &entry.encode());
    quick(p, syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0])
}

fn add(p: &mut Proxy, set: Handle, entry: SetEntry) -> u64 {
    try_add(p, set, entry).expect("wait_set_add")
}

/// Changes the entry with this number.
fn change(p: &mut Proxy, (set, number): (Handle, u64), entry: SetEntry) -> Result<u64, AxiomError> {
    p.write(RECORD, &entry.encode());
    quick(
        p,
        syscall::WAIT_SET_CHANGE,
        [raw(set), number, RECORD, 0, 0],
    )
}

fn remove(p: &mut Proxy, (set, number): (Handle, u64)) -> Result<u64, AxiomError> {
    quick(p, syscall::WAIT_SET_REMOVE, [raw(set), number, 0, 0, 0])
}

fn close(p: &mut Proxy, handle: Handle) {
    quick(p, syscall::CLOSE, [raw(handle), 0, 0, 0, 0]).expect("close");
}

/// The arguments of a wait with the array `place`.
fn wait_args(set: Handle, (place, count): (u64, usize), deadline: u64) -> [u64; 5] {
    let array = ARRAYS + place * ARRAY;
    [raw(set), array, count as u64, deadline, 0]
}

/// What a wait has written to the array `place`.
fn reported(p: &Proxy, place: u64, result: Result<u64, AxiomError>) -> Reported {
    let count = to_usize(result?);
    let mut bytes = alloc::vec![0; count * SetEvent::SIZE];
    p.read(ARRAYS + place * ARRAY, &mut bytes);
    let (records, _) = bytes.as_chunks();
    Ok(records.iter().map(SetEvent::decode).collect())
}

/// The events that are there now, at most `count`.
fn poll(p: &mut Proxy, set: Handle, count: usize) -> Reported {
    let result = quick(p, syscall::WAIT_SET_WAIT, wait_args(set, (0, count), 0));
    reported(p, 0, result)
}

/// The keys and conditions of the events that are there now.
fn ready(p: &mut Proxy, set: Handle) -> Vec<(u64, u32)> {
    match poll(p, set, ALL_EVENTS) {
        Ok(events) => found(&events),
        Err(AxiomError::TimedOut) => Vec::new(),
        Err(error) => panic!("wait_set_wait: {error:?}"),
    }
}

fn found(events: &[SetEvent]) -> Vec<(u64, u32)> {
    events
        .iter()
        .map(|event| (event.key, event.conditions))
        .collect()
}

const fn is_set(block: Block) -> bool {
    matches!(block, Block::Set { .. })
}

/// A thread that waits on a set of its program, beside the first thread.
struct Waiter {
    thread: Sibling,
    /// Its array.
    place: u64,
}

impl Waiter {
    /// `place` is from 1 to 3. The first thread uses the array 0.
    fn new(p: &mut Proxy, place: u64) -> Self {
        let thread = p.sibling();
        close(p, thread.thread);
        Self { thread, place }
    }

    /// Starts to wait for `count` events without a deadline, and parks.
    fn park(&mut self, set: Handle, count: usize) {
        self.thread.post(
            syscall::WAIT_SET_WAIT,
            wait_args(set, (self.place, count), FOREVER),
        );
        assert!(waits_in(self.thread.slot, is_set), "wait_set_wait waits");
    }

    /// Whether it still waits, after every thread had its turns.
    fn rests(&self) -> bool {
        some_turns();
        let state = scheduler::state(self.thread.slot);
        !self.thread.is_done() && matches!(state, ThreadState::Blocked(block) if is_set(block))
    }

    /// What the wait returns. The reaper gets no turn.
    fn finish(&mut self, p: &Proxy) -> Reported {
        assert!(turns_until(|| self.thread.is_done()), "the wait ends");
        let result = self.thread.finish();
        reported(p, self.place, result)
    }
}

/// Lets every thread run that can, more than once.
fn some_turns() {
    for _ in 0..4 {
        crate::tests::hooks::turn();
    }
}

/// New channels between two programs. The first one watches its ends.
fn links(p: &Proxy, other: &Proxy, count: usize) -> Vec<Link> {
    (0..count)
        .map(|_| link(p.process(), other.process()))
        .collect()
}

/// How many entries the sets of the process `owner` have for these objects.
fn entries(owner: ObjectId, objects: &[ObjectId]) -> usize {
    with_objects(|arena, _| {
        let mut sets = Sets(arena);
        objects
            .iter()
            .map(|&object| wait_set::count(&mut sets, owner, object))
            .sum()
    })
}

/// An ordinary program with threads uses the types of the runtime.
fn program(c: &mut Checks) {
    let mut program = JobProgram::start("wait-sets", b"");
    for (name, job) in [
        ("a program serves eight channels with one set", "clients"),
        ("three threads share the messages of a set", "workers"),
        ("a message cancels a wait for room", "cancel"),
        ("entries are paused, armed, and removed", "entries"),
        ("errors reach the program", "refusals"),
        ("a dropped set gives its room back at once", "drop"),
    ] {
        c.check(name)
            .equals(program.ask(job), Ok(String::from("ok")));
    }
    c.check("the program ends well")
        .equals(program.end(), UserReturn::Exited(0));
}
