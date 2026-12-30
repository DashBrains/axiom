//! Cooperative executor: a fixed-capacity, round-robin set of kernel tasks.
//!
//! Each round polls every live task once, in slot order. Between rounds the
//! executor, which runs on the kernel thread, lets runnable user threads run;
//! if there are none, the CPU sleeps until an interrupt requests another
//! round, so an idle system runs about one round per timer tick. Tasks never
//! run in interrupt context; interrupts only set the wake flag
//! (docs/invariants.md, I1; S3).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::scheduler::clock;
use crate::{arch, scheduler};

/// A unit of cooperative kernel work.
pub(crate) trait Task {
    /// Does a bounded amount of work, then returns. Returns `true` only when
    /// the task is permanently complete; it is then never polled again.
    fn poll(&mut self, cx: &mut TaskContext) -> bool;
}

/// Information handed to a task on each poll.
pub(crate) struct TaskContext {
    #[cfg_attr(
        not(feature = "test-timer"),
        expect(dead_code, reason = "only the timer test reads the poll's tick count")
    )]
    ticks: u64,
}

impl TaskContext {
    /// Clock ticks when this poll started.
    #[cfg(feature = "test-timer")]
    pub(crate) fn ticks(&self) -> u64 {
        self.ticks
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpawnError {
    /// Every task slot is occupied.
    Full,
}

/// A full executor is a temporary condition: a slot frees when a task ends.
impl From<SpawnError> for abi::AxiomError {
    fn from(error: SpawnError) -> Self {
        match error {
            SpawnError::Full => Self::Busy,
        }
    }
}

/// Set by interrupt handlers to request another executor round.
static WAKE: AtomicBool = AtomicBool::new(false);

/// Requests another executor round. Interrupt-safe: one atomic store.
pub(crate) fn wake() {
    WAKE.store(true, Ordering::Release);
}

/// Runs up to `N` borrowed tasks.
pub(crate) struct Executor<'a, const N: usize> {
    tasks: [Option<&'a mut dyn Task>; N],
}

impl<const N: usize> Default for Executor<'_, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a, const N: usize> Executor<'a, N> {
    pub(crate) fn new() -> Self {
        Self {
            tasks: [const { None }; N],
        }
    }

    /// Adds `task` to the first free slot.
    pub(crate) fn spawn(&mut self, task: &'a mut dyn Task) -> Result<(), SpawnError> {
        let slot = self
            .tasks
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(SpawnError::Full)?;
        *slot = Some(task);
        Ok(())
    }

    /// Tasks that have not completed.
    #[cfg(feature = "test-timer")]
    pub(crate) fn live_tasks(&self) -> usize {
        self.tasks.iter().filter(|slot| slot.is_some()).count()
    }

    /// Runs rounds, sleeping between them, until `done` returns `true` after
    /// a round.
    pub(crate) fn run_until(&mut self, mut done: impl FnMut() -> bool) {
        loop {
            self.poll_round();
            if done() {
                return;
            }
            idle();
        }
    }

    /// Runs forever.
    pub(crate) fn run(&mut self) -> ! {
        loop {
            self.run_until(|| false);
        }
    }

    fn poll_round(&mut self) {
        for slot in &mut self.tasks {
            if let Some(task) = slot {
                let mut cx = TaskContext {
                    ticks: clock::ticks(),
                };
                if task.poll(&mut cx) {
                    *slot = None;
                }
            }
        }
    }
}

/// Waits for a reason to run another round: runs user threads if any can
/// run (returning when the kernel thread's turn comes round again),
/// otherwise sleeps until an interrupt. The wake flag is checked with
/// interrupts disabled, and the architecture re-enables them together with
/// the wait, so a wake that races the check is never lost.
fn idle() {
    arch::disable_interrupts();
    if WAKE.swap(false, Ordering::Acquire) {
        arch::enable_interrupts();
        return;
    }
    if scheduler::run_user_threads() {
        arch::enable_interrupts();
        scheduler::clean_faulted_channels();
        return;
    }
    arch::enable_interrupts_and_wait();
    // The interrupt that ended the halt has been handled; the round that
    // follows serves its wake request.
    WAKE.store(false, Ordering::Relaxed);
}
