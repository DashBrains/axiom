//! Monotonic tick counter driven by the timer interrupt, and what is derived
//! from it: the monotonic clock in nanoseconds (ADR 0061), and the uptime of the
//! `uptime` command.
//!
//! The kernel counts deadlines in ticks. A deadline of a program is in
//! nanoseconds, and `abi::clock::tick_of_deadline` rounds it up once, where the
//! call enters.
//!
//! Ticks advance at the nominal `arch::TICK_HZ`. Under QEMU's TCG emulation
//! they follow emulated time, not wall-clock time.

use core::sync::atomic::{AtomicU64, Ordering};

use abi::clock::{TICK_NANOS, tick_start};

use crate::arch;

const _: () = assert!(
    arch::TICK_HZ as u64 * TICK_NANOS == 1_000_000_000,
    "the ABI and the timer agree on the length of a tick"
);

/// A single counter that only ever increases, so relaxed ordering is enough
/// for every reader to see a non-decreasing sequence.
static TICKS: AtomicU64 = AtomicU64::new(0);

#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-smp",
    feature = "test-timers"
))]
static PAUSED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Keeps the clock fixed while the test arranges a short deadline. Timer
/// interrupts still run, so user threads can be preempted.
#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-smp",
    feature = "test-timers"
))]
pub(crate) fn with_ticks_paused<R>(work: impl FnOnce() -> R) -> R {
    // The test kernel thread changes this flag on the CPU that advances the clock.
    PAUSED.store(true, Ordering::Relaxed);
    let result = work();
    PAUSED.store(false, Ordering::Relaxed);
    result
}

/// Advances the clock by one tick. Called only by the timer interrupt
/// handler; interrupt-safe (one atomic add).
pub(crate) fn tick() {
    #[cfg(any(
        feature = "test-futex",
        feature = "test-msg",
        feature = "test-smp",
        feature = "test-timers"
    ))]
    // The flag controls this increment only, and carries no other data.
    if PAUSED.load(Ordering::Relaxed) {
        return;
    }
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Ticks since the timer started.
pub(crate) fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// The monotonic clock: nanoseconds since the timer started. It is the tick
/// counter in another unit.
pub(crate) fn nanos() -> u64 {
    tick_start(ticks())
}

/// Moves the clock on to `tick`, unless it is past that already. So a case can
/// reach a far deadline at once, and its preparation has room on a slow host.
#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-stop",
    feature = "test-threads",
    feature = "test-udev-driver",
    feature = "test-udev-reset",
    feature = "test-user-copy",
    feature = "test-timers",
    feature = "test-waitset"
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
