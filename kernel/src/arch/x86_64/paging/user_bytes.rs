//! Bytes that a program can change at any moment (ADR 0045, ADR 0062).
//!
//! A thread of the program on another CPU can write to them while the kernel copies. So
//! no Rust reference to plain bytes ever covers them, and each access is a relaxed
//! atomic load or store. A copy reads or writes each byte exactly once, from the first
//! to the last, and gets any mix of the old and the new content. What it returns no
//! longer changes, so a caller checks the copy and never looks at the original again.

use core::marker::PhantomData;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

/// The unit of a copy, where the address allows it.
const WORD: usize = size_of::<u64>();

/// Bytes of one page of a program, at their physical alias.
pub(super) struct UserBytes<'a> {
    start: *mut u8,
    length: usize,
    /// The page stays with its owner for so long.
    page: PhantomData<&'a AtomicU8>,
}

impl UserBytes<'_> {
    /// # Safety
    ///
    /// The `length` bytes at `start` are ordinary memory, mapped readable and writable
    /// for the kernel as long as this value lives. The kernel reaches them only through
    /// this type, or not at all meanwhile.
    pub(super) const unsafe fn new(start: *mut u8, length: usize) -> Self {
        Self {
            start,
            length,
            page: PhantomData,
        }
    }

    /// Copies all bytes to `destination`. `None`, without a copy, if it has another
    /// length.
    pub(super) fn copy_to(&self, destination: &mut [u8]) -> Option<()> {
        if destination.len() != self.length {
            return None;
        }
        let (first, rest) = destination.split_at_mut_checked(self.before_words())?;
        let (words, last) = rest.as_chunks_mut::<WORD>();
        let words_start = first.len();
        let last_start = words_start + words.len() * WORD;

        for (index, byte) in first.iter_mut().enumerate() {
            *byte = self.byte(index).load(Ordering::Relaxed);
        }
        for (index, word) in words.iter_mut().enumerate() {
            let from = self.word(words_start + index * WORD);
            *word = from.load(Ordering::Relaxed).to_ne_bytes();
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::after_word(from);
        }
        for (index, byte) in last.iter_mut().enumerate() {
            *byte = self.byte(last_start + index).load(Ordering::Relaxed);
        }
        Some(())
    }

    /// Copies `source` to all bytes. `None`, without a copy, if it has another length.
    pub(super) fn copy_from(&self, source: &[u8]) -> Option<()> {
        if source.len() != self.length {
            return None;
        }
        let (first, rest) = source.split_at_checked(self.before_words())?;
        let (words, last) = rest.as_chunks::<WORD>();
        let words_start = first.len();
        let last_start = words_start + words.len() * WORD;

        for (index, byte) in first.iter().enumerate() {
            self.byte(index).store(*byte, Ordering::Relaxed);
        }
        for (index, word) in words.iter().enumerate() {
            let to = self.word(words_start + index * WORD);
            to.store(u64::from_ne_bytes(*word), Ordering::Relaxed);
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::after_word(to);
        }
        for (index, byte) in last.iter().enumerate() {
            self.byte(last_start + index)
                .store(*byte, Ordering::Relaxed);
        }
        Some(())
    }

    /// Loads the 4 bytes in one access. So it sees a whole store of a program on another
    /// CPU, or none of it. `None` for another length, or if the address is no multiple
    /// of 4.
    pub(super) fn load_u32(&self) -> Option<u32> {
        #[expect(clippy::cast_ptr_alignment, reason = "the address is checked below")]
        let word = self.start.cast::<u32>();
        if self.length != size_of::<u32>() || !word.is_aligned() {
            return None;
        }

        // SAFETY: the four bytes are mapped memory (see `new`), and the address is
        // aligned. Every access to them is atomic.
        let word = unsafe { AtomicU32::from_ptr(word) };
        Some(word.load(Ordering::Relaxed))
    }

    /// Bytes before the first address that is a multiple of [`WORD`].
    fn before_words(&self) -> usize {
        let past = self.start.addr() % WORD;
        ((WORD - past) % WORD).min(self.length)
    }

    /// The byte at `index`, which is below the length.
    fn byte(&self, index: usize) -> &AtomicU8 {
        debug_assert!(index < self.length);
        // SAFETY: the index is below the length, so the byte is one of those that `new`
        // was given.
        let byte = unsafe { self.start.add(index) };
        // SAFETY: the byte is mapped memory (see `new`), and every access to it is
        // atomic.
        unsafe { AtomicU8::from_ptr(byte) }
    }

    /// The word at `index`, which is a multiple of [`WORD`] after the first aligned
    /// byte. All of its bytes are below the length.
    fn word(&self, index: usize) -> &AtomicU64 {
        debug_assert!(index + WORD <= self.length);
        // SAFETY: as in `byte`, for the first byte of the word.
        let word = unsafe { self.start.add(index) };
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "words start at the first aligned byte"
        )]
        let word = word.cast::<u64>();
        // SAFETY: the eight bytes are mapped memory (see `new`), the address is aligned
        // (see `before_words`), and every access to them is atomic.
        unsafe { AtomicU64::from_ptr(word) }
    }
}
