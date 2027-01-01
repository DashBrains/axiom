//! What the scheduler and the lock checker keep for each CPU (ADR 0062).
//!
//! A CPU finds its own data by its index, and no other CPU writes it. Kernel code is
//! not preempted, so a reference stays right until the thread gives up the CPU, and
//! nobody may keep one across a switch.

use core::ptr;
#[cfg(debug_assertions)]
use core::sync::atomic::AtomicUsize;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use cpu_state::{CpuIndex, MAX_CPUS, PerCpu, ThreadPlace};

use super::ThreadSlot;
use crate::arch;
#[cfg(debug_assertions)]
use crate::synchronization::CpuLocks;

/// The data of one CPU. Two of them never share a cache line, or a pair of lines that
/// the CPU fetches together.
#[repr(align(128))]
pub(crate) struct Cpu {
    /// The generational place of the running thread, also for the handler of the timer.
    current: AtomicU64,
    /// Nonmoving slot pointer of the running user thread, or null for kernel/idle.
    current_slot: AtomicPtr<ThreadSlot>,
    /// The place of the thread that the CPU has switched away from, until the last step
    /// of that switch.
    left: AtomicU64,
    pub(super) idle_context: AtomicU64,
    #[cfg(debug_assertions)]
    claim_borrows: AtomicUsize,
    #[cfg(debug_assertions)]
    pub(crate) locks: CpuLocks,
}

static CPUS: PerCpu<Cpu> = PerCpu::new({
    let mut cpus = [const { Cpu::new(ThreadPlace::IDLE) }; MAX_CPUS];
    if let Some(boot) = cpus.first_mut() {
        *boot = Cpu::new(ThreadPlace::KERNEL);
    }
    cpus
});

/// The data of the running CPU.
#[inline(always)]
pub(crate) fn this() -> &'static Cpu {
    here().1
}

/// The index of the running CPU and its data.
#[inline(always)]
pub(super) fn here() -> (CpuIndex, &'static Cpu) {
    let index = arch::cpu_index();
    (index, of(index))
}

/// The data of `cpu`, the running one, for code that has its index already.
#[inline(always)]
pub(super) fn of(cpu: CpuIndex) -> &'static Cpu {
    CPUS.get(cpu)
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn is_secondary_idle() -> bool {
    this().current() == ThreadPlace::IDLE && super::running_caller().is_none()
}

impl Cpu {
    const fn new(current: ThreadPlace) -> Self {
        Self {
            current: AtomicU64::new(current.to_raw()),
            current_slot: AtomicPtr::new(ptr::null_mut()),
            left: AtomicU64::new(ThreadPlace::NONE.to_raw()),
            idle_context: AtomicU64::new(0),
            #[cfg(debug_assertions)]
            claim_borrows: AtomicUsize::new(0),
            #[cfg(debug_assertions)]
            locks: CpuLocks::new(),
        }
    }

    #[inline(always)]
    pub(super) fn current(&self) -> ThreadPlace {
        ThreadPlace::from_raw(self.current.load(Ordering::Relaxed))
    }

    /// The running user thread's nonmoving slot, or `None` on kernel/idle stack.
    #[inline(always)]
    pub(super) fn current_slot(&self) -> Option<&'static ThreadSlot> {
        let ptr = self.current_slot.load(Ordering::Relaxed);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `set_running` stores only permanent slab pointers while this CPU
        // holds the claim on that user slot.
        Some(unsafe { &*ptr })
    }

    #[inline(always)]
    pub(super) fn set_running(&self, place: ThreadPlace, slot: Option<&'static ThreadSlot>) {
        #[cfg(debug_assertions)]
        assert_eq!(
            self.claim_borrows.load(Ordering::Relaxed),
            0,
            "running slot changed while a claim borrow is live (S4)"
        );
        self.current.store(place.to_raw(), Ordering::Release);
        let raw = slot.map_or(ptr::null(), ptr::from_ref).cast_mut();
        self.current_slot.store(raw, Ordering::Relaxed);
    }

    #[cfg(debug_assertions)]
    pub(super) fn begin_claim_borrow(&self) {
        self.claim_borrows.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(debug_assertions)]
    pub(super) fn end_claim_borrow(&self) {
        let before = self.claim_borrows.fetch_sub(1, Ordering::Relaxed);
        assert!(before != 0, "claim borrow count underflowed (S4)");
    }

    #[cfg(debug_assertions)]
    #[track_caller]
    pub(crate) fn assert_no_claim_borrow(&self, point: &str) {
        if self.claim_borrows.load(Ordering::Relaxed) != 0 {
            panic!("running claim borrow held at {point} (S4)");
        }
    }

    /// Notes that the CPU switches away from `place`. Only this CPU touches
    /// the note, with interrupts off, so it needs no exchange in one operation.
    #[inline(always)]
    pub(super) fn leave(&self, place: ThreadPlace) {
        let before = ThreadPlace::from_raw(self.left.load(Ordering::Relaxed));
        assert_eq!(
            before,
            ThreadPlace::NONE,
            "a switch before the end of the last one (S4)"
        );
        self.left.store(place.to_raw(), Ordering::Relaxed);
    }

    /// Takes the place that the last switch has left.
    #[inline(always)]
    pub(super) fn take_left(&self) -> Option<ThreadPlace> {
        let place = ThreadPlace::from_raw(self.left.load(Ordering::Relaxed));
        self.left
            .store(ThreadPlace::NONE.to_raw(), Ordering::Relaxed);
        (place != ThreadPlace::NONE).then_some(place)
    }
}
