//! The conditions of an object for which a thread can wait with `object_wait`, or
//! with a wait set (ADR 0061). They are provisional.
//!
//! A condition says that a call is worth trying. The call can still find that
//! another thread was faster.

use core::ops::BitOr;

/// A set of conditions.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Conditions(u32);

impl Conditions {
    /// A channel has a message, or its other end has no writer left. In a wait
    /// set also: the network device has a frame, and an interrupt has counted more
    /// than its driver has acknowledged, or its device is not running any more.
    /// Needs `READ`.
    pub const READABLE: Self = Self(1);
    /// The queue at the other end of a channel has room, or that end has no
    /// reader left. Needs `WRITE`.
    pub const WRITABLE: Self = Self(2);
    /// The other end of a channel made by `channel_create` has no reader left.
    /// Needs `WRITE`.
    pub const CLOSED: Self = Self(4);
    /// A process has ended, its exit can be read, and its handles and memory are
    /// gone. A thread has stopped. A device is neither preparing nor stopping.
    /// Needs `READ`.
    pub const SETTLED: Self = Self(8);
    /// Every condition alone. Code that handles each of them uses the length of
    /// this array, so a new condition does not build before that code knows it.
    pub const EACH: [Self; 4] = [Self::READABLE, Self::WRITABLE, Self::CLOSED, Self::SETTLED];
    const ALL: Self = {
        let [first, second, third, fourth] = Self::EACH;
        first.union(second).union(third).union(fourth)
    };

    /// Conditions from raw bits, or `None` if no bit or an unknown one is set.
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits == 0 || bits & !Self::ALL.0 != 0 {
            return None;
        }

        Some(Self(bits))
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether every condition in `other` is also in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether `self` and `other` have a condition in common.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Each condition of the set alone.
    pub fn iter(self) -> impl Iterator<Item = Self> {
        Self::EACH
            .into_iter()
            .filter(move |&condition| self.contains(condition))
    }
}

impl BitOr for Conditions {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bits_are_fixed() {
        assert_eq!(
            [
                Conditions::READABLE,
                Conditions::WRITABLE,
                Conditions::CLOSED,
                Conditions::SETTLED,
            ]
            .map(Conditions::bits),
            [1, 2, 4, 8]
        );
        assert_eq!(Conditions::EACH.map(Conditions::bits), [1, 2, 4, 8]);
    }

    #[test]
    fn no_bit_and_unknown_bits_are_refused() {
        for bits in 1..=15 {
            assert_eq!(
                Conditions::from_bits(bits).map(Conditions::bits),
                Some(bits)
            );
        }
        // 16 is the timer of a wait set, which is no condition of an object.
        for bits in [0, 16, 17, 32, 1 << 31, u32::MAX] {
            assert_eq!(Conditions::from_bits(bits), None, "{bits}");
        }
    }

    #[test]
    fn a_set_has_each_of_its_conditions_once() {
        let set = Conditions::READABLE | Conditions::CLOSED;
        assert!(set.iter().eq([Conditions::READABLE, Conditions::CLOSED]));
        assert!(set.contains(Conditions::CLOSED));
        assert!(!set.contains(Conditions::CLOSED | Conditions::WRITABLE));
        assert!(set.intersects(Conditions::CLOSED | Conditions::WRITABLE));
        assert!(!set.intersects(Conditions::SETTLED | Conditions::WRITABLE));
    }
}
