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

use abi::conditions::Conditions;
use abi::wait_set::{ONCE, SetEntry, SetEvent};
use abi::{AxiomError, Handle};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use object_arena::ObjectId;

use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::wait_set::Sets;
use crate::objects::with_objects;
use crate::process::UserReturn;
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, warm_up};
use crate::tests::job_program::JobProgram;
use crate::tests::proxy::Proxy;
use crate::tests::set_client::{
    ALL_EVENTS, ARRAYS, RECORD, Reported, Waiter, add, change, close, create, entry, is_set, links,
    new_set, paused, poll, quick, remove, reported, some_turns, try_add, wait_args,
};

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

pub(super) fn run() {
    let mut c = Checks::new("waitset");
    warm_up();
    drop(crate::tests::hooks::LaterSlab::fill());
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
        assert_recount(PrivateBacking::default());
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

fn once(entry: SetEntry) -> SetEntry {
    SetEntry {
        flags: ONCE,
        ..entry
    }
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

/// How many entries the sets of the process `owner` have for these objects.
fn entries(owner: ObjectId, objects: &[ObjectId]) -> usize {
    with_objects(|arena, _| {
        let mut sets = Sets(arena);
        objects
            .iter()
            .map(|&object| wait_set::count(&mut sets, owner, object).owner)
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
