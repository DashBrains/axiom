//! Placement and timer controls for guests that need a known CPU interleaving.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(feature = "test-smp")]
use core::sync::atomic::AtomicBool;
#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
use core::sync::atomic::{AtomicUsize, Ordering};

use cpu_state::CpuIndex;

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
use crate::arch;
use crate::scheduler;

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
static MASK_TIMER: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "test-smp")]
static WAKE_EXECUTOR: AtomicBool = AtomicBool::new(false);

pub(super) struct Placement(usize);

impl Placement {
    pub(super) fn new(slot: usize, cpu: CpuIndex) -> Self {
        let placement = Self(slot);
        placement.set(cpu);
        placement
    }

    pub(super) fn set(&self, cpu: CpuIndex) {
        scheduler::place_test_thread(self.0, Some(cpu));
    }
}

impl Drop for Placement {
    fn drop(&mut self) {
        scheduler::place_test_thread(self.0, None);
    }
}

pub(super) fn cpu(index: usize) -> CpuIndex {
    CpuIndex::new(index).expect("CPU index")
}

/// Waits on the boot thread while other CPUs run. The host bounds the test
/// even when all guest clocks are stopped.
#[cfg(any(
    feature = "test-delegate-smp",
    feature = "test-smp",
    feature = "test-smp-files",
    feature = "test-smp-ipc",
    feature = "test-smp-unmap",
    feature = "test-tickets-stop",
    feature = "test-udev-negative"
))]
pub(super) fn spin_until(mut done: impl FnMut() -> bool) {
    while !done() {
        core::hint::spin_loop();
    }
}

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
pub(super) fn mask_timer(cpu: CpuIndex) {
    assert_ne!(cpu, CpuIndex::BOOT);
    MASK_TIMER.store(cpu.get() + 1, Ordering::Release);
    arch::nudge(cpu);
    spin_until(|| MASK_TIMER.load(Ordering::Acquire) == 0);
}

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
pub(crate) fn timer_command_pending(cpu: CpuIndex) -> bool {
    MASK_TIMER.load(Ordering::Acquire) == cpu.get() + 1
}

#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files"
))]
pub(crate) fn timer_stopped() {
    MASK_TIMER.store(0, Ordering::Release);
}

#[cfg(feature = "test-smp")]
pub(super) fn wake_executor_from_peer() {
    WAKE_EXECUTOR.store(true, Ordering::Release);
    arch::nudge(cpu(1));
    spin_until(|| !WAKE_EXECUTOR.load(Ordering::Acquire));
}

#[cfg(feature = "test-smp")]
pub(crate) fn executor_wake_pending(cpu: CpuIndex) -> bool {
    cpu.get() == 1 && WAKE_EXECUTOR.load(Ordering::Acquire)
}

#[cfg(feature = "test-smp")]
pub(crate) fn wake_executor(_: CpuIndex) {
    scheduler::task::wake();
    WAKE_EXECUTOR.store(false, Ordering::Release);
}
