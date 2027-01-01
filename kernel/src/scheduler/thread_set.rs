//! Sets of user threads, by scheduler slot.

use super::USER_THREADS;

const _: () = assert!(USER_THREADS <= u32::BITS as usize);

/// Some of the user threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadSet(u32);

impl ThreadSet {
    pub(crate) const EMPTY: Self = Self(0);
    pub(crate) const ALL: Self = Self(u32::MAX >> (u32::BITS as usize - USER_THREADS));

    /// The set of one thread. The kernel thread is in no set.
    pub(crate) const fn only(slot: usize) -> Self {
        if slot < USER_THREADS {
            Self(1 << slot)
        } else {
            Self::EMPTY
        }
    }

    pub(crate) const fn contains(self, slot: usize) -> bool {
        self.0 & Self::only(slot).0 != 0
    }

    pub(crate) const fn insert(&mut self, slot: usize) {
        self.0 |= Self::only(slot).0;
    }

    pub(crate) const fn remove(&mut self, slot: usize) {
        self.0 &= !Self::only(slot).0;
    }

    /// The threads of this set that are not in `other`.
    pub(crate) const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// The lowest slot that is not in the set.
    pub(crate) fn first_missing(self) -> Option<usize> {
        (0..USER_THREADS).find(|&slot| !self.contains(slot))
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) const fn len(self) -> u32 {
        self.0.count_ones()
    }

    #[cfg(feature = "smp-user-hooks")]
    pub(super) fn slots(self) -> impl Iterator<Item = usize> {
        let mut remaining = self.0;
        core::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let slot = remaining.trailing_zeros();
            remaining &= remaining - 1;
            Some(slot as usize)
        })
    }
}
