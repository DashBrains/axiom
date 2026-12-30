//! Sets and processes that go while they have timers.

use abi::syscall;
use abi::{AxiomError, Handle};

use super::{TICK, fired_at_most, pass, timer};
use crate::objects::{reaper, stats};
use crate::process;
use crate::scheduler::Block;
use crate::tests::checks::Checks;
use crate::tests::deadlines::deadline_in;
use crate::tests::hooks::{arm, exit_beside, has_stopped, rounds, turns_until, waits_in};
use crate::tests::msg::current;
use crate::tests::processes::{hold, id};
use crate::tests::proxy::{DATA, Proxy, raw};
use crate::tests::set_client::{Waiter, add, new_set};
use crate::tests::to_usize;

const TIMERS: u64 = 900;

/// A set with 900 timers. The last 100 are not due yet, some of the others wait in the
/// heap, and some on the ready list.
fn full_set(p: &mut Proxy) -> Handle {
    let set = new_set(p, 1024);
    for key in 0..TIMERS {
        let deadline = deadline_in(if key < 800 { 1 } else { 5000 });
        add(p, set, timer(key, deadline, TICK));
    }
    pass(1);
    assert_eq!(fired_at_most(p, set, 1).len(), 1);
    set
}

/// The last handle to a set with timers is closed while a thread waits on it.
pub(super) fn closing(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 1024);
    let mut waiter = Waiter::new(&mut p, 1);
    for key in 0..TIMERS {
        add(&mut p, set, timer(key, deadline_in(1 + key), TICK));
    }
    waiter.park(set, 4);
    let end = waiter.parked_until();
    let before = rounds();
    p.post(syscall::CLOSE, [raw(set), 0, 0, 0, 0]);
    assert!(turns_until(|| p.is_done()), "close returns");
    // One hold drops the handle, and the last one finds nothing to do. The thread that
    // waits looks once more.
    let holds = 1 + to_usize(TIMERS).div_ceil(64) + 1 + 1;
    c.check("a close takes out 64 of 900 timers in each hold")
        .equals((p.finish(), rounds() - before), (Ok(0), holds));
    c.check("a thread that waits for one of them finds the handle gone")
        .equals(waiter.finish(&p), Err(AxiomError::InvalidHandle));
    c.check("before any of them is due")
        .equals(crate::scheduler::clock::ticks() < end, true);

    let set = full_set(&mut p);
    p.post(syscall::CLOSE, [raw(set), 0, 0, 0, 0]);
    assert!(turns_until(|| p.is_done()), "close returns");
    assert_eq!(p.finish(), Ok(0));
    c.check("timers on the ready list go as well")
        .equals(stats().live(abi::ObjectKind::WaitSet), 0);
}

/// Processes end with timers in their sets.
pub(super) fn exits(c: &mut Checks) {
    for (name, end) in [
        (
            "a process that exits takes its timers along",
            exit as fn(&mut Proxy, Handle),
        ),
        (
            "so does one that another thread ends in a wait for them",
            end_in_a_wait,
        ),
        (
            "and one that is ended while it closes the set",
            end_in_a_close,
        ),
    ] {
        let (mut parent, _) = current(&[]);
        let (mut p, _) = current(&[]);
        let child = hold(&parent, &p);
        parent.post(syscall::WAIT, [raw(child), DATA, 0, 0, 0]);
        let is_process = |block| matches!(block, Block::Process { .. });
        assert!(waits_in(parent.slot(), is_process), "wait waits");
        let second = new_set(&mut p, 8);
        add(&mut p, second, timer(0, deadline_in(3), 0));
        let set = full_set(&mut p);

        end(&mut p, set);
        let slot = p.slot();
        assert!(turns_until(|| has_stopped(slot)), "its thread stops");
        // Its timers become due while the reaper takes it apart.
        for _ in 0..5 {
            reaper::run_one_step();
            pass(1000);
        }
        assert!(!parent.is_done(), "the process has steps to do");
        assert_eq!(parent.returned(), Ok(0));
        c.check(name)
            .equals(stats().live(abi::ObjectKind::WaitSet), 0);
        assert!(process::is_live(id(&p)), "the parent has a handle");
    }
}

fn exit(p: &mut Proxy, _: Handle) {
    p.post(syscall::EXIT, [9, 0, 0, 0, 0]);
}

fn end_in_a_wait(p: &mut Proxy, set: Handle) {
    let mut waiter = Waiter::new(p, 1);
    // Every due timer is reported first.
    while !fired_at_most(p, set, 64).is_empty() {}
    waiter.park(set, 4);
    exit_beside(id(p), 9);
    let slot = waiter.thread.slot;
    assert!(
        turns_until(|| has_stopped(slot)),
        "the waiting thread stops"
    );
}

fn end_in_a_close(p: &mut Proxy, set: Handle) {
    let owner = id(p);
    // The first round drops the handle, and three steps follow.
    arm(4, move || exit_beside(owner, 9));
    p.post(syscall::CLOSE, [raw(set), 0, 0, 0, 0]);
}
