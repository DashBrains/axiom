//! `test-timers`: timers in wait sets (ADR 0061, W3 and W4).
//!
//! The clock stands still, and the kernel test moves it on by hand. So each check
//! knows the time exactly, and none depends on the speed of the host. Only the program
//! at the end has a clock that runs.
//!
//! - **Times:** when a timer is due, how often it was, and in which order timers and
//!   channels are reported. See [`times`].
//! - **Changes:** a thread that waits while timers are added, changed, and removed, and
//!   several threads at one set. See [`changes`].
//! - **Ends:** a set or a process that goes with its timers. See [`ends`].
//! - **Refusals:** see [`refusals`].
//! - **A program:** `wait-sets` in `tests/kernel/threadtest` uses the runtime.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

mod changes;
mod ends;
mod refusals;
mod times;

use abi::conditions::Conditions;
use abi::wait_set::{SetEntry, SetEvent, TIMER};
use abi::{AxiomError, Handle};
use alloc::string::String;
use alloc::vec::Vec;

use super::checks::Checks;
use super::deadlines::deadline_in;
use super::hooks::{registrations, resources, warm_up};
use super::job_program::JobProgram;
use super::msg::send;
use super::processes::Link;
use super::proxy::Proxy;
use super::set_client::{ALL_EVENTS, poll};
use crate::process::UserReturn;
use crate::scheduler::clock;

/// A deadline that never passes.
const NEVER: u64 = u64::MAX;
/// Nanoseconds of a tick.
const TICK: u64 = abi::clock::TICK_NANOS;

pub(super) fn run() {
    let mut c = Checks::new("timers");
    warm_up();
    let baseline = resources();
    let programs_only = super::four_cpu_wait_boot();

    for (name, group) in [
        (
            "a timer beside a channel leaves nothing",
            times::beside_a_channel as fn(&mut Checks),
        ),
        ("nor do periods", times::periods),
        ("nor do short periods", times::short_periods),
        ("nor do many timers", times::many),
        ("nor do timers and channels in turn", times::turns),
        ("nor do deadlines of every kind", times::edges),
        ("nor does an absent page", times::pages),
        ("nor do changes during a wait", changes::during_a_wait),
        ("nor do changes of due timers", changes::of_due_timers),
        ("nor does a wait with a deadline", changes::with_a_deadline),
        ("nor do threads that share a timer", changes::shared),
        ("nor does a thread that fails", changes::beside_a_failure),
        ("nor does a closed set", ends::closing),
        ("nor does a process that ends", ends::exits),
        ("nor do refused calls", refusals::calls),
        ("nor do pairs of failures", refusals::pairs),
    ]
    .into_iter()
    .filter(|_| !programs_only)
    {
        clock::with_ticks_paused(|| group(&mut c));
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    program(&mut c);
    c.check("nor does a program with the runtime")
        .equals((resources(), registrations()), (baseline, 0));
    c.finish();
}

const fn timer(key: u64, deadline: u64, period: u64) -> SetEntry {
    SetEntry {
        handle: 0,
        key,
        conditions: TIMER,
        flags: 0,
        deadline,
        period,
        reserved: 0,
    }
}

/// A timer that is due once, `ticks` from now.
fn once_in(key: u64, ticks: u64) -> SetEntry {
    timer(key, deadline_in(ticks), 0)
}

/// Moves the clock on by `ticks`.
fn pass(ticks: u64) {
    clock::advance_to(clock::ticks() + ticks);
}

/// The event of a timer that was due `value` times.
const fn due(key: u64, entry: u64, value: u64) -> SetEvent {
    SetEvent {
        key,
        entry,
        conditions: TIMER,
        flags: 0,
        value,
    }
}

/// The event of a channel with a message.
fn message(key: u64, entry: u64) -> SetEvent {
    SetEvent {
        key,
        entry,
        conditions: Conditions::READABLE.bits(),
        ..SetEvent::default()
    }
}

fn say(other: &mut Proxy, link: &Link) {
    send(other, link.far, b"x", &[]).expect("a message");
}

/// The key and the value of each timer of one wait for at most `count` events, which
/// does not wait. Nothing if there is none.
fn fired_at_most(p: &mut Proxy, set: Handle, count: usize) -> Vec<(u64, u64)> {
    let events = match poll(p, set, count) {
        Ok(events) => events,
        Err(AxiomError::TimedOut) => Vec::new(),
        Err(error) => panic!("wait_set_wait: {error:?}"),
    };
    events
        .iter()
        .map(|event| {
            assert_eq!((event.conditions, event.flags), (TIMER, 0));
            (event.key, event.value)
        })
        .collect()
}

fn fired(p: &mut Proxy, set: Handle) -> Vec<(u64, u64)> {
    fired_at_most(p, set, ALL_EVENTS)
}

/// The timers of all waits until one finds nothing, and the lengths of the waits.
fn drain(p: &mut Proxy, set: Handle) -> (Vec<(u64, u64)>, Vec<usize>) {
    let mut all = Vec::new();
    let mut lengths = Vec::new();
    loop {
        let events = fired(p, set);
        if events.is_empty() {
            return (all, lengths);
        }
        lengths.push(events.len());
        all.extend(events);
    }
}

/// An ordinary program uses the types of the runtime, while the clock runs.
fn program(c: &mut Checks) {
    let mut program = JobProgram::start("wait-sets", b"");
    for (name, job) in [
        ("a program has timers beside a channel", "timers"),
        ("it changes and removes them", "timer changes"),
        ("three threads share a timer", "timer threads"),
        ("errors about timers reach it", "timer refusals"),
    ] {
        c.check(name)
            .equals(program.ask(job), Ok(String::from("ok")));
    }
    c.check("the program ends well")
        .equals(program.end(), UserReturn::Exited(0));
}
