//! Which CPUs are idle, and how they are woken.
//!
//! An idle CPU looks for work, sets its bit, looks again, and only then halts. Whoever
//! makes a thread ready stores that first and then reads the bits. Between the two
//! parts of each side is a full fence, so one of them always sees the other. Whoever
//! clears a bit nudges that CPU, and only the one that changed it does.

use core::sync::atomic::{AtomicU64, Ordering, fence};

use crate::CpuIndex;

/// A bit for each idle CPU.
#[derive(Debug, Default)]
pub struct IdleMask(AtomicU64);

/// How a CPU leaves its idle steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "a CPU that was woken has to wake one more"]
pub enum Left {
    /// Nobody has woken it.
    ByItself,
    /// Somebody took its bit. There can be more work than this CPU takes, so it has to
    /// wake one more idle CPU.
    Woken,
}

/// What a CPU does while it is idle, with interrupts off.
#[derive(Clone, Copy, Debug)]
pub struct Steps<L, H> {
    /// Returns work for the CPU, if there is some.
    pub look: L,
    /// Turns interrupts on together with the halt and off again after it, so one that
    /// is pending ends the halt at once.
    pub halt: H,
}

impl IdleMask {
    #[must_use]
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Runs the idle steps of `cpu`, the caller, until [`Steps::look`] finds work.
    ///
    /// 1. It looks. After a halt it does this before it sets its bit again, because a
    ///    bit that somebody has taken has to be seen as taken.
    /// 2. It sets its bit, makes a full fence, and looks again.
    /// 3. It halts, and starts over.
    pub fn wait<W>(
        &self,
        cpu: CpuIndex,
        steps: Steps<impl FnMut() -> Option<W>, impl FnMut()>,
    ) -> (W, Left) {
        let Steps { mut look, mut halt } = steps;
        if let Some(work) = look() {
            return (work, Left::ByItself);
        }

        let mut has_set = false;
        loop {
            // A bit that this CPU has set before and that is clear was taken.
            let was_clear = !self.set(cpu);
            let seen = if has_set && was_clear {
                Left::Woken
            } else {
                Left::ByItself
            };
            if let Some(work) = look() {
                return (work, self.leave(cpu, seen));
            }

            has_set = true;
            halt();
            if let Some(work) = look() {
                return (work, self.leave(cpu, Left::ByItself));
            }
        }
    }

    /// Clears the bit of a CPU that has set it and leaves with work. `seen` is what the
    /// CPU knew when it last set the bit.
    pub(crate) fn leave(&self, cpu: CpuIndex, seen: Left) -> Left {
        if self.clear(cpu) { seen } else { Left::Woken }
    }

    /// Wakes up to `count` idle CPUs. The caller has stored what they shall find.
    /// `nudge` interrupts one CPU.
    pub fn wake(&self, count: usize, mut nudge: impl FnMut(CpuIndex)) {
        if count == 0 {
            return;
        }

        fence(Ordering::SeqCst);
        for _ in 0..count {
            let Some(cpu) = self.take() else {
                return;
            };
            nudge(cpu);
        }
    }

    /// Whether `cpu` has to be nudged for work that only this one can do. The caller has
    /// stored the work. The bit stays, because a clear one means that a thread is ready
    /// for any CPU.
    #[must_use]
    pub fn needs_nudge(&self, cpu: CpuIndex) -> bool {
        fence(Ordering::SeqCst);
        self.contains(cpu)
    }

    /// Whether the bit of `cpu` is set.
    #[must_use]
    pub fn contains(&self, cpu: CpuIndex) -> bool {
        self.0.load(Ordering::Acquire) & cpu.bit() != 0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }

    /// Chooses an idle CPU and clears its bit. If somebody else was faster, chooses
    /// again. `None` if no CPU is idle.
    pub(crate) fn take(&self) -> Option<CpuIndex> {
        loop {
            let cpu = self.first()?;
            if self.clear(cpu) {
                return Some(cpu);
            }
        }
    }

    /// The first idle CPU.
    pub(crate) fn first(&self) -> Option<CpuIndex> {
        let mask = self.0.load(Ordering::Acquire);
        CpuIndex::new(mask.trailing_zeros() as usize)
    }

    /// Step 2 of [`wait`](Self::wait): sets the bit of `cpu`, with a full fence after it.
    /// Returns whether it was set. The CPU has to look again before it halts.
    pub fn set(&self, cpu: CpuIndex) -> bool {
        let old = self.0.fetch_or(cpu.bit(), Ordering::AcqRel);
        fence(Ordering::SeqCst);
        old & cpu.bit() != 0
    }

    /// Clears the bit of `cpu`. Returns whether this call changed it.
    pub(crate) fn clear(&self, cpu: CpuIndex) -> bool {
        self.0.fetch_and(!cpu.bit(), Ordering::AcqRel) & cpu.bit() != 0
    }
}
