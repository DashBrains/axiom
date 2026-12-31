//! Placement and timer controls for guests that need a known CPU interleaving.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
use core::sync::atomic::{AtomicUsize, Ordering};

use cpu_state::CpuIndex;

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
use crate::arch;
use crate::scheduler;

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
static MASK_TIMER: AtomicUsize = AtomicUsize::new(0);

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
pub(super) fn spin_until(mut done: impl FnMut() -> bool) {
    while !done() {
        core::hint::spin_loop();
    }
}

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
pub(super) fn mask_timer(cpu: CpuIndex) {
    assert_ne!(cpu, CpuIndex::BOOT);
    MASK_TIMER.store(cpu.get() + 1, Ordering::Release);
    arch::nudge(cpu);
    spin_until(|| MASK_TIMER.load(Ordering::Acquire) == 0);
}

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
pub(crate) fn timer_command_pending(cpu: CpuIndex) -> bool {
    MASK_TIMER.load(Ordering::Acquire) == cpu.get() + 1
}

#[cfg(any(feature = "test-smp", feature = "test-smp-ipc"))]
pub(crate) fn timer_stopped() {
    MASK_TIMER.store(0, Ordering::Release);
}
