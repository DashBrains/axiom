//! Which CPU stands on the stack of which thread.
//!
//! A CPU claims a thread when it chooses it, and drops the claim in the last step of
//! the switch that leaves the thread, on the stack of the next one. Until then the
//! registers of the thread can still be in the CPU, so no other CPU may take it, and
//! nobody may free its stack.

use crate::CpuIndex;

/// The claims on `N` threads, each named by its slot.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Claims<const N: usize> {
    by: [Option<CpuIndex>; N],
    /// The thread that only the boot CPU runs.
    boot_only: usize,
}

/// A CPU that looks for its next thread.
#[derive(Clone, Copy, Debug)]
pub struct Turn {
    pub cpu: CpuIndex,
    /// The slot that the CPU ran last. The round starts behind it.
    pub last: usize,
    pub old: Old,
}

/// What a CPU does with the thread in [`Turn::last`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Old {
    /// The CPU is on its stack, and the thread can go on.
    GoesOn,
    /// The CPU is on its stack, and the thread cannot go on.
    Leaves,
    /// The CPU has left it before and is idle.
    IsLeft,
}

/// What a CPU does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// It switches to this thread, which it has claimed.
    Thread(usize),
    /// The old thread goes on without a switch, because no other one is ready.
    Same,
    /// Nothing can run. The CPU goes to its idle context, or stays there.
    Idle,
}

/// The CPU does not have the claim that it wants to drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotClaimed;

impl<const N: usize> Claims<N> {
    /// No claims, but that of the boot CPU on the thread `boot_only`, on which it
    /// starts. No other CPU ever chooses that one.
    #[must_use]
    pub const fn new(boot_only: usize) -> Self {
        let mut by = [None; N];
        if let Some(claim) = by.split_at_mut(boot_only).1.first_mut() {
            *claim = Some(CpuIndex::BOOT);
        }
        Self { by, boot_only }
    }

    /// The CPU that has the thread in `slot`.
    #[must_use]
    pub fn holder(&self, slot: usize) -> Option<CpuIndex> {
        *self.by.get(slot)?
    }

    /// Chooses the next thread of a CPU, and claims it. The CPU goes round all slots
    /// from the one behind [`Turn::last`], and takes the first thread that nobody has
    /// claimed and that `can_run`. The old thread keeps its claim until
    /// [`release`](Self::release).
    pub fn choose(&mut self, turn: Turn, mut can_run: impl FnMut(usize) -> bool) -> Next {
        let Turn { cpu, last, old } = turn;

        let next = (1..=N)
            .map(|step| (last + step) % N)
            // Most slots are free, so `can_run` leaves the fewest looks to the others.
            .filter(|&slot| can_run(slot) && self.holder(slot).is_none())
            .find(|&slot| slot != self.boot_only || cpu == CpuIndex::BOOT);
        if let Some(slot) = next
            && let Some(claim) = self.by.get_mut(slot)
        {
            *claim = Some(cpu);
            return Next::Thread(slot);
        }

        match old {
            Old::GoesOn => Next::Same,
            Old::Leaves | Old::IsLeft => Next::Idle,
        }
    }

    /// Drops the claim of `cpu` on the thread in `slot`, which it has left.
    ///
    /// # Errors
    ///
    /// [`NotClaimed`] if `cpu` has no claim on it.
    pub fn release(&mut self, slot: usize, cpu: CpuIndex) -> Result<(), NotClaimed> {
        let claim = self.by.get_mut(slot).ok_or(NotClaimed)?;
        if *claim != Some(cpu) {
            return Err(NotClaimed);
        }

        *claim = None;
        Ok(())
    }

    /// How many threads are claimed.
    #[must_use]
    pub fn count(&self) -> usize {
        self.by.iter().flatten().count()
    }
}
