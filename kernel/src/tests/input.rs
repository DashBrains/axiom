//! `test-input` (interactive): a thread blocked in `read` is not switched in
//! while no input arrives, then receives exactly the bytes sent, while the
//! kernel shell task runs beside it and leaves that input alone.
//!
//! The harness sends "xyz\n" after "input: reader blocked" appears, then,
//! once the reader has finished, drives the shell (`echo shell`, `reboot`).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::Rights;

use crate::arch::testing::programs::Program;
use crate::console::println;
use crate::console::shell::ShellTask;
use crate::process::UserReturn;
use crate::process::usermode::UserContext;
use crate::scheduler::clock;
use crate::scheduler::task::Executor;
use crate::scheduler::{self, Block, ThreadState};

/// Quiet ticks during which the blocked reader must not run.
const QUIET_TICKS: u64 = 20;

pub(super) fn run() -> ! {
    let mut reader = UserContext::new().expect("context");
    let console = reader
        .delegate_console(Rights::READ | Rights::WRITE)
        .expect("delegate console");
    reader
        .start(Program::Reader, [u64::from(console.to_raw()), 0, 0, 0])
        .expect("start reader");
    let slot = reader.slot().expect("slot");
    while scheduler::state(slot) != ThreadState::Blocked(Block::Input) {
        scheduler::kernel_yield();
    }
    let before = scheduler::switch_ins(slot);
    let end = clock::ticks() + QUIET_TICKS;
    while clock::ticks() < end {
        scheduler::kernel_yield();
    }
    let quiet = scheduler::switch_ins(slot) - before;
    assert_eq!(quiet, 0, "blocked reader switched in without input");
    assert!(crate::process::console_input_claimed());
    println!("input: reader blocked, {quiet} switch-ins over {QUIET_TICKS} ticks");

    // The shell runs while the reader waits; the input is the reader's.
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(&mut shell).expect("spawn shell");
    let mut result = None;
    executor.run_until(|| {
        result = reader.try_wait().expect("try_wait");
        result.is_some()
    });
    let woken = scheduler::switch_ins(slot) - before;

    // "xyz\n" is 4 bytes; each wake reads at least one.
    assert!((1..=4).contains(&woken), "reader woken {woken} times");
    assert_eq!(result, Some(UserReturn::Exited(4)), "reader result");
    drop(reader);
    println!(
        "test input: reader received 4 bytes after {woken} wake-ups; the shell left the input alone"
    );

    // The shell takes input again; the harness ends the run with `reboot`.
    executor.run()
}
