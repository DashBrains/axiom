//! Memory that the driver and its client have mapped at the same time.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::message::{MAX_SECTORS, SECTOR_BYTES};

/// Its size, which is that of the longest request.
pub const SHARED_BYTES: usize = MAX_SECTORS as usize * SECTOR_BYTES;

const WORD: usize = size_of::<u64>();

/// One mapping of the shared memory. The other side can change it at any time, so this never
/// gives out a reference. A copy can have old and new bytes, and nothing else.
#[derive(Debug)]
pub struct SharedMemory(*mut u64);

impl SharedMemory {
    /// # Safety
    ///
    /// [`SHARED_BYTES`] bytes at `start` are mapped, readable and writable, for as long as the
    /// value lives, and `start` is aligned for [`AtomicU64`]. Both programs use atomic
    /// accesses of the same width while sharing this mapping.
    pub const unsafe fn new(start: *mut u64) -> Self {
        Self(start)
    }

    /// Copies the start of the memory, at most all of it.
    ///
    /// # Panics
    ///
    /// If the length of `out` is no multiple of 8.
    pub fn read(&self, out: &mut [u8]) {
        let (words, rest) = out.as_chunks_mut::<WORD>();
        assert!(rest.is_empty(), "whole words");

        for (index, word) in words.iter_mut().take(SHARED_BYTES / WORD).enumerate() {
            let place = self.0.wrapping_add(index);
            // SAFETY: `new` guarantees aligned, live words accessed atomically by both
            // programs. Relaxed loads prevent races without promising a snapshot.
            let shared = unsafe { AtomicU64::from_ptr(place) };
            *word = shared.load(Ordering::Relaxed).to_ne_bytes();
        }
    }

    /// Copies `bytes` to the start of the memory, at most all of it.
    ///
    /// # Panics
    ///
    /// If their length is no multiple of 8.
    pub fn write(&self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<WORD>();
        assert!(rest.is_empty(), "whole words");

        for (index, &word) in words.iter().take(SHARED_BYTES / WORD).enumerate() {
            let place = self.0.wrapping_add(index);
            // SAFETY: as in `read`.
            let shared = unsafe { AtomicU64::from_ptr(place) };
            shared.store(u64::from_ne_bytes(word), Ordering::Relaxed);
        }
    }
}
