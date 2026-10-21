//! `test-timer`: timer ticks advance, uptime never decreases, and the
//! cooperative executor runs two tasks fairly, retires a finished task,
//! rejects tasks beyond its capacity, and sleeps between rounds.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use crate::arch;
use crate::console::println;
use crate::scheduler::clock;
use crate::scheduler::task::{Executor, SpawnError, Task, TaskContext};

/// Ticks the executor must run for.
const TEST_TICKS: u64 = 10;

#[derive(Default)]
struct Counter {
    polls: u64,
    last_ticks: u64,
}

impl Task for Counter {
    fn poll(&mut self, cx: &mut TaskContext) -> bool {
        assert!(cx.ticks() >= self.last_ticks, "task saw ticks go backwards");
        self.last_ticks = cx.ticks();
        self.polls += 1;
        false
    }
}

/// Completes on its third poll.
#[derive(Default)]
struct Finite {
    polls: u32,
}

impl Task for Finite {
    fn poll(&mut self, _cx: &mut TaskContext) -> bool {
        self.polls += 1;
        self.polls == 3
    }
}

pub(super) fn run() {
    let start = clock::uptime();
    let mut first = Counter::default();
    let mut second = Counter::default();
    let mut finite = Finite::default();
    let mut last = start;
    let mut rounds = 0u64;
    let live_after;

    {
        let mut executor: Executor<'_, 4> = Executor::new();
        executor.spawn(&mut first).expect("spawn first");
        executor.spawn(&mut second).expect("spawn second");
        executor.spawn(&mut finite).expect("spawn finite");

        executor.run_until(|| {
            rounds += 1;
            let now = clock::uptime();
            assert!(now >= last, "uptime went backwards");
            last = now;
            now.ticks >= start.ticks + TEST_TICKS
        });

        live_after = executor.live_tasks();
    }

    let elapsed = last.ticks - start.ticks;
    assert!(elapsed >= TEST_TICKS, "only {elapsed} ticks elapsed");
    assert!(
        first.polls > 0 && second.polls > 0,
        "a task made no progress"
    );
    assert!(first.polls.abs_diff(second.polls) <= 1, "unfair scheduling");
    assert_eq!(first.polls, rounds, "a live task missed a round");
    assert_eq!(finite.polls, 3, "finished task was polled again");
    assert_eq!(live_after, 2, "finished task was not retired");

    // Without idling, the executor would spin through many rounds per tick.
    assert!(
        rounds <= 2 * elapsed + 2,
        "executor did not sleep: {rounds} rounds in {elapsed} ticks"
    );

    let mut spare = Counter::default();
    let mut extra = Counter::default();
    let mut small: Executor<'_, 1> = Executor::new();
    assert_eq!(small.spawn(&mut spare), Ok(()));
    assert_eq!(small.spawn(&mut extra), Err(SpawnError::Full));

    println!(
        "test timer: {elapsed} ticks ({} ms at {} Hz), tasks polled {} and {} times in {rounds} rounds, finite task retired after 3 polls, full executor rejects spawn",
        last.millis - start.millis,
        arch::TICK_HZ,
        first.polls,
        second.polls
    );
}
