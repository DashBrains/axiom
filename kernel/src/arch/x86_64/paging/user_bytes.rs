//! Bytes that a program can change at any moment (ADR 0045, ADR 0062).
//!
//! A thread of the program on another CPU can write to them while the kernel copies. So
//! no Rust reference to plain bytes ever covers them. The compiler sees a relaxed atomic
//! access, or one string instruction in an `asm!` block, which it cannot repeat or look
//! into. A copy has any mix of the old and the new content. What it returns no longer
//! changes, so a caller checks the copy and never looks at the original again.
//!
//! Nothing may depend on the order inside one copy. Another CPU can see the words that a
//! string instruction stores out of order, and one of them twice (Intel SDM volume 3A,
//! "Fast-String Operation and Out-of-Order Stores").

use core::arch::asm;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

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
        let words = Words {
            from: self.words(words_start, words.len()),
            to: words.as_mut_ptr().cast(),
            count: words.len(),
        };
        // SAFETY: `from` has so many aligned words of the page (see `Self::words`), and
        // `to` has room for as many, which only this copy uses.
        unsafe { words.copy() };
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
        let words = Words {
            from: words.as_ptr().cast(),
            to: self.words(words_start, words.len()),
            count: words.len(),
        };
        // SAFETY: `from` has so many words, which nobody changes during the borrow, and
        // `to` has as many aligned ones in the page (see `Self::words`).
        unsafe { words.copy() };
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

    /// The address of `count` words from the byte at `index`, which is the first aligned
    /// one. All of their bytes are inside the length.
    fn words(&self, index: usize, count: usize) -> *mut u8 {
        debug_assert!(index + count * WORD <= self.length);
        // SAFETY: the index is not above the length, so the address is inside the bytes
        // that `new` was given, or directly after them.
        unsafe { self.start.add(index) }
    }
}

/// A copy of whole words. One side is memory of a program and aligned, the other one
/// belongs to the kernel and needs no alignment.
#[derive(Clone, Copy)]
pub(crate) struct Words {
    pub(crate) from: *const u8,
    pub(crate) to: *mut u8,
    pub(crate) count: usize,
}

impl Words {
    /// # Safety
    ///
    /// `count` words are readable at `from` and writable at `to`, and the two do not
    /// overlap. Only the side of the program can change meanwhile, and it is aligned.
    unsafe fn copy(self) {
        #[cfg(feature = "test-smp-unmap")]
        let this = crate::tests::smp_unmap::copy_in_two(self, |first| {
            // SAFETY: the first ones of the words that the caller promises.
            unsafe { first.move_all() };
        });
        #[cfg(not(feature = "test-smp-unmap"))]
        let this = self;

        // SAFETY: the caller promises these words, or in a test the last ones of them.
        unsafe { this.move_all() };
    }

    /// # Safety
    ///
    /// As for [`Self::copy`].
    unsafe fn move_all(self) {
        // SAFETY: the caller promises both ranges. The direction flag is clear, as Rust
        // promises at the start of each block and every kernel entry ensures (E2), so
        // the addresses go up. The instruction changes no flag and uses no stack. The
        // block may read and write memory, so the compiler keeps no byte of either side
        // in a register across it. The CPU loads and stores each aligned word whole. An
        // interrupt in the middle returns to the rest of the words.
        unsafe {
            asm!(
                "rep movsq",
                inout("rcx") self.count => _,
                inout("rsi") self.from => _,
                inout("rdi") self.to => _,
                options(nostack, preserves_flags),
            );
        }
    }
}
