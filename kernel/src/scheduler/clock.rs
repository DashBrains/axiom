//! Monotonic tick counter driven by the timer interrupt, and the uptime
//! derived from it (the data source for the `uptime` command).
//!
//! Ticks advance at the nominal `arch::TICK_HZ`. Under QEMU's TCG emulation
//! they follow emulated time, not wall-clock time.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch;

/// A single counter that only ever increases, so relaxed ordering is enough
/// for every reader to see a non-decreasing sequence.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Advances the clock by one tick. Called only by the timer interrupt
/// handler; interrupt-safe (one atomic add).
pub(crate) fn tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Ticks since the timer started.
pub(crate) fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Moves the clock on to `tick`, unless it is past that already. So a case can
/// reach a far deadline at once, and its preparation has room on a slow host.
#[cfg(any(
    feature = "test-msg-call",
    feature = "test-stop",
    feature = "test-threads",
    feature = "test-user-copy"
))]
pub(crate) fn advance_to(tick: u64) {
    TICKS.fetch_max(tick, Ordering::Relaxed);
}

/// Time since the timer started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Uptime {
    pub ticks: u64,
    pub millis: u64,
}

pub(crate) fn uptime() -> Uptime {
    let ticks = ticks();
    Uptime {
        ticks,
        millis: ticks.saturating_mul(1000) / u64::from(arch::TICK_HZ),
    }
}
