//! `test-sched`: preemptive scheduling and blocking waits.
//!
//! - A spinning program does not freeze the kernel: kernel tasks keep being
//!   polled, ticks advance, and the ELF program still runs beside it.
//! - Two spinners started together are both charged ticks while the other is
//!   runnable, and both finish.
//! - A sleeping thread is not switched in until its deadline.
//! - Exit, fault, and kill (runnable or blocked) release everything: the
//!   object counts return to their baseline.
//! - `read` validation, and which vector instructions a program can use.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Rights, syscall, user};
use cpu_state::CpuIndex;

use crate::arch::FaultClass;
use crate::arch::testing;
use crate::arch::testing::programs::Program;
use crate::console::{self, println};
use crate::process::UserReturn;
use crate::process::loader;
use crate::process::usermode::{self, UserContext};
use crate::scheduler::clock;
use crate::scheduler::task::{Executor, Task, TaskContext};
use crate::scheduler::{self, Block, ThreadState};
use crate::tests::counts;
use crate::tests::smp_fixture::Placement;

/// Iterations that no test waits for.
const FOREVER: u64 = u64::MAX;
/// Ticks the sleeper sleeps.
const SLEEP_TICKS: u64 = 20;
/// Ticks each calibrated spinner should need when running alone.
const SPIN_TICKS: u64 = 8;

#[derive(Default)]
struct Counter {
    polls: u64,
}

impl Task for Counter {
    fn poll(&mut self, _cx: &mut TaskContext) -> bool {
        self.polls += 1;
        false
    }
}

pub(super) fn run() {
    // Warm up once, so page-table frames for the window are counted the same
    // way every time, then take the baseline.
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    let baseline = counts();

    spinner_does_not_freeze_the_kernel();
    assert_eq!(counts(), baseline, "after killing a spinner");
    println!("sched: a spinner does not freeze the kernel; killing it releases everything");

    let (first, second) = two_spinners();
    assert_eq!(counts(), baseline, "after two spinners");
    println!(
        "sched: two spinners charged {first} and {second} ticks, each progressed while the other was runnable, both finished"
    );

    let switch_ins = sleeper();
    assert_eq!(counts(), baseline, "after the sleeper");
    println!(
        "sched: sleeper switched in {switch_ins} times over {SLEEP_TICKS} ticks beside a spinner"
    );

    kill_blocked();
    assert_eq!(counts(), baseline, "after killing a blocked thread");
    println!("sched: killing a blocked thread releases everything");

    console_reader_keeps_input();
    assert_eq!(counts(), baseline, "after the console reader");
    println!("sched: a console reader keeps the input between reads, until it ends");

    read_validation();
    assert_eq!(counts(), baseline, "after read validation");
    println!("sched: read rejects bad handles, rights, and buffers before blocking");

    vector_instructions();
    assert_eq!(counts(), baseline, "after the vector instructions");
    println!("sched: SSE and x87 programs finish; AVX, xgetbv, and rdfsbase raise a contained #UD");

    println!("test sched: ok, counts at baseline after every step");
}

fn spinner(iterations: u64) -> UserContext {
    let mut context = UserContext::new().expect("context");
    context
        .start(Program::Spin, [iterations, 0, 0, 0])
        .expect("start spinner");
    context
}

fn placed_spinner(cpu: CpuIndex) -> (UserContext, Placement) {
    let context = UserContext::new().expect("context");
    let placement = Placement::new(context.slot().expect("slot"), cpu);
    (context, placement)
}

/// Runs a kernel executor with a counting task for `ticks` ticks; returns
/// its poll count. The executor's idle step runs user threads.
fn run_kernel_tasks(ticks: u64) -> u64 {
    let mut counter = Counter::default();
    let end = clock::ticks() + ticks;
    {
        let mut executor: Executor<'_, 1> = Executor::new();
        executor.spawn(&mut counter).expect("spawn counter");
        executor.run_until(|| clock::ticks() >= end);
    }
    counter.polls
}

/// Waits (running user threads) until `done` holds.
fn wait_until(mut done: impl FnMut() -> bool) {
    while !done() {
        scheduler::kernel_yield();
    }
}

fn spinner_does_not_freeze_the_kernel() {
    let (mut spin, _placement) = placed_spinner(CpuIndex::BOOT);
    spin.start(Program::Spin, [FOREVER, 0, 0, 0])
        .expect("start spinner");
    let slot = spin.slot().expect("slot");
    let polls = run_kernel_tasks(10);
    let charged = scheduler::ticks_charged(slot);
    assert!(polls >= 10, "kernel task starved: {polls} polls");
    assert!(charged >= 3, "spinner charged only {charged} ticks");

    // Another program still runs to completion beside the spinner.
    assert_eq!(loader::run_boot_hello(), Ok(UserReturn::Exited(42)));
    assert_eq!(spin.try_wait(), Ok(None), "the spinner is still running");
    assert!(scheduler::ticks_charged(slot) >= charged);
    println!(
        "sched: kernel task polled {polls} times in 10 ticks while a spinner was charged {charged}"
    );
    drop(spin);
    assert_eq!(scheduler::state(slot), ThreadState::Free);
}

/// Finds an iteration count that keeps a spinner busy for about
/// `SPIN_TICKS` ticks on its own.
fn calibrate() -> u64 {
    let mut iterations: u64 = 1 << 24;
    loop {
        let spin = spinner(iterations);
        let slot = spin.slot().expect("slot");
        assert_eq!(spin.wait(), Ok(UserReturn::Exited(0)));
        let charged = scheduler::ticks_charged(slot);
        if charged >= SPIN_TICKS || iterations >= 1 << 40 {
            return iterations;
        }
        iterations *= 2;
    }
}

fn two_spinners() -> (u64, u64) {
    let iterations = calibrate();
    let (mut first, _first_placement) = placed_spinner(CpuIndex::BOOT);
    let (mut second, _second_placement) = placed_spinner(CpuIndex::BOOT);
    first
        .start(Program::Spin, [iterations, 0, 0, 0])
        .expect("start first spinner");
    second
        .start(Program::Spin, [iterations, 0, 0, 0])
        .expect("start second spinner");
    let slots = [first.slot().expect("slot"), second.slot().expect("slot")];
    let mut results = [None, None];

    // Charges of the other spinner when the first one finished.
    let mut other_at_first_exit = None;
    wait_until(|| {
        for (index, context) in [&first, &second].into_iter().enumerate() {
            if results[index].is_none()
                && let Some(result) = context.try_wait().expect("try_wait")
            {
                results[index] = Some(result);
                if other_at_first_exit.is_none() {
                    other_at_first_exit = Some(scheduler::ticks_charged(slots[1 - index]));
                }
            }
        }
        results.iter().all(Option::is_some)
    });
    assert_eq!(results, [Some(UserReturn::Exited(0)); 2]);
    let charged = slots.map(scheduler::ticks_charged);
    assert!(
        charged.iter().all(|&ticks| ticks >= 2),
        "a spinner was barely charged: {charged:?}"
    );
    assert!(
        other_at_first_exit.is_some_and(|ticks| ticks >= 1),
        "the second spinner made no progress before the first finished"
    );
    (charged[0], charged[1])
}

fn sleeper() -> u64 {
    let spin = spinner(FOREVER);
    let mut sleeper = UserContext::new().expect("context");
    let start = clock::ticks();
    sleeper
        .start(Program::Sleeper, [SLEEP_TICKS, 0, 0, 0])
        .expect("start sleeper");
    let slot = sleeper.slot().expect("slot");
    assert_eq!(sleeper.wait(), Ok(UserReturn::Exited(0)));
    let elapsed = clock::ticks() - start;
    let switch_ins = scheduler::switch_ins(slot);
    assert!(elapsed >= SLEEP_TICKS, "slept only {elapsed} ticks");

    // Once to start, once when the deadline passed; a timer tick before
    // the `sleep` syscall could add one more. A polled sleeper would be
    // switched in on every round of the spinner.
    assert!(switch_ins <= 3, "sleeper switched in {switch_ins} times");
    assert_eq!(spin.try_wait(), Ok(None));
    drop(spin);
    switch_ins
}

fn kill_blocked() {
    let mut sleeper = UserContext::new().expect("context");
    sleeper
        .start(Program::Sleeper, [FOREVER, 0, 0, 0])
        .expect("start sleeper");
    let slot = sleeper.slot().expect("slot");
    wait_until(|| {
        matches!(
            scheduler::state(slot),
            ThreadState::Blocked(Block::Until(_))
        )
    });
    drop(sleeper);
    assert_eq!(scheduler::state(slot), ThreadState::Free);
}

/// Console input stays claimed by a thread that has blocked in `read`,
/// even once it is no longer waiting in `read`, so the shell cannot take
/// bytes meant for it between two reads (found under QEMU 8.2).
fn console_reader_keeps_input() {
    let mut reader = UserContext::new().expect("context");
    let console = reader.delegate_console(Rights::READ).expect("delegate");
    reader
        .start(
            Program::Probe,
            [
                syscall::READ,
                u64::from(console.to_raw()),
                usermode::STACK_TOP - 64,
                8,
            ],
        )
        .expect("start reader");
    let slot = reader.slot().expect("slot");
    assert!(!console::is_input_claimed());
    wait_until(|| scheduler::state(slot) == ThreadState::Blocked(Block::Input));
    assert!(console::is_input_claimed());
    console::inject_input(b"ab");
    // Without a turn of the reaper the process keeps all it has.
    while !matches!(scheduler::state(slot), ThreadState::Stopped(_)) {
        scheduler::yield_now();
    }
    assert!(
        console::is_input_claimed(),
        "a reader that is not waiting in read still owns the input"
    );
    assert_eq!(reader.wait(), Ok(UserReturn::Exited(syscall::STATUS_OK)));
    assert!(!console::is_input_claimed(), "its end releases it");
}

/// Runs a program that makes one `read` on a console handle holding `rights`.
fn probe_read(rights: Rights, pointer: u64, length: u64) -> UserReturn {
    let mut context = UserContext::new().expect("context");
    let console = context.delegate_console(rights).expect("delegate");
    context
        .run(
            Program::Probe,
            [syscall::READ, u64::from(console.to_raw()), pointer, length],
        )
        .expect("run probe")
}

fn read_validation() {
    let status = |error: AxiomError| UserReturn::Exited(u64::from(error.code()));
    let stack = usermode::STACK_TOP - 64;

    // Missing READ right.
    assert_eq!(
        probe_read(Rights::WRITE, stack, 8),
        status(AxiomError::AccessDenied)
    );

    // Too long, unmapped, read-only (the code page), outside the window.
    assert_eq!(
        probe_read(Rights::READ, stack, syscall::MAX_WRITE_LEN + 1),
        status(AxiomError::InvalidArgument)
    );
    assert_eq!(
        probe_read(Rights::READ, user::WINDOW_START, 8),
        status(AxiomError::InvalidArgument)
    );
    assert_eq!(
        probe_read(Rights::READ, usermode::CODE_BASE, 8),
        status(AxiomError::InvalidArgument)
    );
    assert_eq!(
        probe_read(Rights::READ, testing::KERNEL_TEST_ADDRESS, 8),
        status(AxiomError::InvalidArgument)
    );

    // An empty read returns at once; sleep(0) yields.
    assert_eq!(
        probe_read(Rights::READ, stack, 0),
        UserReturn::Exited(syscall::STATUS_OK)
    );
    let context = UserContext::new().expect("context");
    assert_eq!(
        context.run(Program::Probe, [syscall::SLEEP, 0, 0, 0]),
        Ok(UserReturn::Exited(syscall::STATUS_OK))
    );
}

fn vector_instructions() {
    for (program, sum) in testing::VECTOR_PROGRAMS {
        let context = UserContext::new().expect("context");
        assert_eq!(context.run(program, [0; 4]), Ok(UserReturn::Exited(sum)));
    }

    for program in testing::REFUSED_VECTOR_PROGRAMS {
        let context = UserContext::new().expect("context");
        match context.run(program, [0; 4]) {
            Ok(UserReturn::Fault(fault)) => {
                assert_eq!(fault.class, FaultClass::InvalidInstruction, "{program:?}");
            }
            other => panic!("{program:?} not contained: {other:?}"),
        }
    }
}
