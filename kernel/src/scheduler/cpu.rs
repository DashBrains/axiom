//! What the scheduler and the lock checker keep for each CPU (ADR 0062).
//!
//! A CPU finds its own data by its index, and no other CPU writes it. Kernel code is
//! not preempted, so a reference stays right until the thread gives up the CPU, and
//! nobody may keep one across a switch.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use cpu_state::{CpuIndex, MAX_CPUS, PerCpu};
use object_arena::ObjectId;

use super::KERNEL_THREAD;
use crate::arch;
#[cfg(debug_assertions)]
use crate::synchronization::CpuLocks;

/// No thread, in [`Cpu::left`].
const NOBODY: usize = usize::MAX;
/// A CPU with no scheduler thread, distinct from thread and turn-owner slots.
pub(super) const IDLE: usize = KERNEL_THREAD + 1;

/// The data of one CPU. Two of them never share a cache line, or a pair of lines that
/// the CPU fetches together.
#[repr(align(128))]
pub(crate) struct Cpu {
    /// The slot of the running thread, also for the handler of the timer.
    current: AtomicUsize,
    /// The process of that thread (raw `ObjectId`, 0 for the kernel thread).
    process: AtomicU32,
    /// The slot of the thread that the CPU has switched away from, until the last step
    /// of that switch.
    left: AtomicUsize,
    /// Where the next scheduling round starts on the secondary's idle stack.
    last_thread: AtomicUsize,
    pub(super) idle_context: AtomicU64,
    #[cfg(debug_assertions)]
    pub(crate) locks: CpuLocks,
}

static CPUS: PerCpu<Cpu> = PerCpu::new({
    let mut cpus = [const { Cpu::new(IDLE) }; MAX_CPUS];
    if let Some(boot) = cpus.first_mut() {
        *boot = Cpu::new(KERNEL_THREAD);
    }
    cpus
});

/// The data of the running CPU.
#[inline]
pub(crate) fn this() -> &'static Cpu {
    here().1
}

/// The index of the running CPU and its data.
#[inline]
pub(super) fn here() -> (CpuIndex, &'static Cpu) {
    let index = arch::cpu_index();
    (index, of(index))
}

/// The data of `cpu`, the running one, for code that has its index already.
#[inline]
pub(super) fn of(cpu: CpuIndex) -> &'static Cpu {
    CPUS.get(cpu)
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn is_secondary_idle() -> bool {
    this().current() == IDLE && running_process().is_none()
}

impl Cpu {
    const fn new(current: usize) -> Self {
        Self {
            current: AtomicUsize::new(current),
            process: AtomicU32::new(0),
            left: AtomicUsize::new(NOBODY),
            last_thread: AtomicUsize::new(KERNEL_THREAD),
            idle_context: AtomicU64::new(0),
            #[cfg(debug_assertions)]
            locks: CpuLocks::new(),
        }
    }

    pub(super) fn current(&self) -> usize {
        self.current.load(Ordering::Acquire)
    }

    pub(super) fn process_raw(&self) -> u32 {
        self.process.load(Ordering::Relaxed)
    }

    pub(super) fn last_thread(&self) -> usize {
        self.last_thread.load(Ordering::Relaxed)
    }

    pub(super) fn set_running(&self, slot: usize, process: u32) {
        self.current.store(slot, Ordering::Release);
        self.process.store(process, Ordering::Release);
    }

    /// Notes that the CPU switches away from the thread in `slot`. Only this CPU touches
    /// the note, with interrupts off, so it needs no exchange in one operation.
    pub(super) fn leave(&self, slot: usize) {
        let before = self.left.load(Ordering::Relaxed);
        assert_eq!(
            before, NOBODY,
            "a switch before the end of the last one (S4)"
        );
        self.left.store(slot, Ordering::Relaxed);
        if slot != IDLE {
            self.last_thread.store(slot, Ordering::Relaxed);
        }
    }

    /// Takes the slot that the last switch has left.
    pub(super) fn take_left(&self) -> Option<usize> {
        let slot = self.left.load(Ordering::Relaxed);
        self.left.store(NOBODY, Ordering::Relaxed);
        (slot != NOBODY).then_some(slot)
    }
}

/// The process whose thread runs on this CPU. `None` on the kernel thread.
pub(crate) fn running_process() -> Option<ObjectId> {
    match this().process.load(Ordering::Acquire) {
        0 => None,
        raw => Some(ObjectId::from_raw(raw)),
    }
}
