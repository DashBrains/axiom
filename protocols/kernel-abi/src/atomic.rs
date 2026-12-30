//! Waits for a 32-bit word in memory, with `atomic_wait` and `atomic_wake`
//! (ADR 0061). Both calls are provisional.
//!
//! A program that wakes others stores the new value first and calls
//! `atomic_wake` second. A program that waits looks at the word again after
//! every result, because a wake can be meant for an earlier use of the memory.

/// Bytes of a word. Its address is a multiple of this.
pub const WORD_BYTES: u64 = 4;

/// The flag of a word that only the threads of one program use. They meet at its
/// address. Without the flag, all who have mapped the memory object meet at the
/// place of the word in it. Both sides need the same flag to meet.
pub const PRIVATE: u32 = 1;

/// The count for `atomic_wake` that wakes everyone.
pub const ALL: u32 = u32::MAX;

/// Result of `atomic_wait`: the word does not hold the expected value.
pub const CHANGED: u64 = 0;
/// Result of `atomic_wait`: a wake has chosen the thread.
pub const WOKEN: u64 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_numbers_are_fixed() {
        assert_eq!((WORD_BYTES, PRIVATE, ALL), (4, 1, 4_294_967_295));
        assert_eq!([CHANGED, WOKEN], [0, 1]);
    }
}
