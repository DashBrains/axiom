//! Which CPU stands on the stack of which thread.
//!
//! A CPU claims a thread when it chooses it, and drops the claim in the last step of
//! the switch that leaves the thread, on the stack of the next one. Until then the
//! registers of the thread can still be in the CPU, so no other CPU may take it, and
//! nobody may free its stack.
//!
//! Claims are stored per CPU (at most two per CPU: active and leaving), so size is
//! O(`MAX_CPUS`) and independent of thread count. Every claim carries a generational
//! [`ThreadPlace`] so an old claim never matches a reused slot.

use crate::{CpuIndex, MAX_CPUS};

/// Generational identity of a scheduler slot: low 16 bits index, high 48 bits
/// generation (starting at 1; raw 0 is [`Self::NONE`]).
///
/// Slots never retire. At 10,000 thread starts per second on a single slot,
/// 48 bits of generation last `2^48 / 10^4` seconds (about 892 years).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThreadPlace(u64);

impl ThreadPlace {
    pub const NONE: Self = Self(0);
    const KERNEL_INDEX: u16 = u16::MAX - 1;
    const IDLE_INDEX: u16 = u16::MAX;
    const INDEX_MASK: u64 = u16::MAX as u64;
    const MAX_GENERATION: u64 = u64::MAX >> 16;

    pub const KERNEL: Self = Self::new(Self::KERNEL_INDEX, 1);
    pub const IDLE: Self = Self::new(Self::IDLE_INDEX, 1);

    /// Builds a valid place for `index` at `generation` (`1..=2^48 - 1`).
    ///
    /// # Panics
    ///
    /// Panics if `generation` is zero or exceeds 48 bits.
    #[must_use]
    pub const fn new(index: u16, generation: u64) -> Self {
        assert!(
            generation >= 1 && generation <= Self::MAX_GENERATION,
            "thread place generation out of range"
        );
        Self((generation << 16) | index as u64)
    }

    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        (self.0 & Self::INDEX_MASK) as usize
    }

    #[inline]
    #[must_use]
    pub const fn generation(self) -> u64 {
        self.0 >> 16
    }

    #[inline]
    #[must_use]
    pub const fn is_user(self) -> bool {
        self.0 != 0 && (self.0 & Self::INDEX_MASK) < Self::KERNEL_INDEX as u64
    }

    #[inline]
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        self.0
    }

    #[inline]
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// Advances the generation for a reused slot.
    ///
    /// # Panics
    ///
    /// Panics if the 48-bit generation counter overflows.
    #[must_use]
    pub const fn next_generation(self) -> Self {
        let next = self.generation() + 1;
        assert!(
            next <= Self::MAX_GENERATION,
            "thread place generation overflow"
        );
        Self::new((self.0 & Self::INDEX_MASK) as u16, next)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CpuClaims {
    active: ThreadPlace,
    leaving: ThreadPlace,
}

impl CpuClaims {
    const EMPTY: Self = Self {
        active: ThreadPlace::NONE,
        leaving: ThreadPlace::NONE,
    };

    #[inline]
    const fn is_empty(self) -> bool {
        self.active.to_raw() == 0 && self.leaving.to_raw() == 0
    }
}

/// The claims held by each CPU. At most `2 * MAX_CPUS` threads are claimed at once.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Claims {
    by: [CpuClaims; MAX_CPUS],
    /// Bit `i` is set iff CPU `i` holds at least one claim (`active` or `leaving`).
    occupied: u8,
    boot_only: ThreadPlace,
}

/// A CPU that looks for its next thread.
#[derive(Clone, Copy, Debug)]
pub struct Turn {
    pub cpu: CpuIndex,
    pub old: Old,
}

/// What a CPU does with the thread it is leaving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Old {
    GoesOn,
    Leaves,
    IsLeft,
}

/// What a CPU does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Thread(ThreadPlace),
    Same,
    Idle,
}

/// The CPU does not have the claim that it wants to drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotClaimed;

impl Claims {
    #[must_use]
    pub const fn new(boot_only: ThreadPlace) -> Self {
        let mut by = [CpuClaims::EMPTY; MAX_CPUS];
        by[0].active = boot_only;
        Self {
            by,
            occupied: 1,
            boot_only,
        }
    }

    /// The CPU that claims the exact generational `place`.
    #[inline]
    #[must_use]
    pub fn holder(&self, place: ThreadPlace) -> Option<CpuIndex> {
        if place == ThreadPlace::NONE {
            return None;
        }
        let mut mask = self.occupied;
        while mask != 0 {
            let cpu = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(entry) = self.by.get(cpu)
                && (entry.active == place || entry.leaving == place)
            {
                return CpuIndex::new(cpu);
            }
        }
        None
    }

    /// The CPU that holds any claim on `index`, regardless of generation.
    #[inline]
    #[must_use]
    pub fn holder_at_index(&self, index: usize) -> Option<CpuIndex> {
        let mut mask = self.occupied;
        while mask != 0 {
            let cpu = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(entry) = self.by.get(cpu)
                && ((entry.active != ThreadPlace::NONE && entry.active.index() == index)
                    || (entry.leaving != ThreadPlace::NONE && entry.leaving.index() == index))
            {
                return CpuIndex::new(cpu);
            }
        }
        None
    }

    /// Chooses the first eligible unclaimed thread from `candidates` and claims it
    /// for `turn.cpu`. The old thread keeps its claim in `leaving` until
    /// [`release`](Self::release).
    #[inline]
    pub fn choose(
        &mut self,
        turn: Turn,
        candidates: impl IntoIterator<Item = ThreadPlace>,
    ) -> Next {
        let cpu = turn.cpu;
        let next = candidates.into_iter().find(|&place| {
            place != ThreadPlace::NONE
                && (place != self.boot_only || cpu == CpuIndex::BOOT)
                && self.holder_at_index(place.index()).is_none()
        });
        self.apply_choice(turn, next)
    }

    /// Applies an already-checked unclaimed candidate (avoids re-scanning `holder_at_index`).
    #[inline]
    pub fn claim_next(&mut self, turn: Turn, next: Option<ThreadPlace>) -> Next {
        let valid = next.filter(|&place| {
            place != ThreadPlace::NONE
                && (place != self.boot_only || turn.cpu == CpuIndex::BOOT)
                && self.holder_at_index(place.index()).is_none()
        });
        self.apply_choice(turn, valid)
    }

    #[inline]
    fn apply_choice(&mut self, turn: Turn, next: Option<ThreadPlace>) -> Next {
        let Turn { cpu, old } = turn;
        let bit = 1_u8 << cpu.get();
        let Some(slot) = self.by.get_mut(cpu.get()) else {
            return Next::Idle;
        };
        debug_assert!(
            slot.leaving == ThreadPlace::NONE,
            "a CPU chose a next thread before releasing its leaving claim"
        );
        if let Some(place) = next {
            if old != Old::IsLeft {
                slot.leaving = slot.active;
            }
            slot.active = place;
            self.occupied |= bit;
            return Next::Thread(place);
        }

        match old {
            Old::GoesOn => Next::Same,
            Old::Leaves => {
                slot.leaving = slot.active;
                slot.active = ThreadPlace::NONE;
                if slot.is_empty() {
                    self.occupied &= !bit;
                }
                Next::Idle
            }
            Old::IsLeft => Next::Idle,
        }
    }

    /// Drops the claim of `cpu` on `place`, which must match both index and generation.
    ///
    /// # Errors
    ///
    /// [`NotClaimed`] if `cpu` has no matching claim on `place`.
    #[inline]
    pub fn release(&mut self, place: ThreadPlace, cpu: CpuIndex) -> Result<(), NotClaimed> {
        if place == ThreadPlace::NONE {
            return Err(NotClaimed);
        }
        let bit = 1_u8 << cpu.get();
        let entry = self.by.get_mut(cpu.get()).ok_or(NotClaimed)?;
        if entry.leaving == place {
            entry.leaving = ThreadPlace::NONE;
        } else if entry.active == place {
            entry.active = ThreadPlace::NONE;
        } else {
            return Err(NotClaimed);
        }
        if entry.is_empty() {
            self.occupied &= !bit;
        }
        Ok(())
    }

    /// How many threads are claimed across all CPUs.
    #[must_use]
    pub fn count(&self) -> usize {
        let mut mask = self.occupied;
        let mut total = 0;
        while mask != 0 {
            let cpu = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(entry) = self.by.get(cpu) {
                total += usize::from(entry.active != ThreadPlace::NONE)
                    + usize::from(entry.leaving != ThreadPlace::NONE);
            }
        }
        total
    }
}
