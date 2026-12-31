//! The pages of a memory object: frames that the object owns, cleared before
//! anything can map them.

use alloc::vec::Vec;

use super::frame::{FRAME_BYTES, FRAME_SIZE};
use super::{Frame, MEMORY, MemoryError, to_usize};

/// Pages cleared in one hold of the memory lock.
pub(crate) const CLEAR_GROUP: u64 = 64;
/// Frames given back in one hold of the memory lock.
const RELEASE_GROUP: usize = 4096;

/// A fixed number of pages, all promised by the frame allocator from the
/// start. The frames go back when this is dropped, so no page table may still
/// refer to them then (F2).
#[derive(Debug)]
pub(crate) struct Pages {
    frames: Vec<Frame>,
    count: u64,
}

impl Pages {
    /// Promises `count` frames. [`supply`](Self::supply) takes them.
    ///
    /// # Errors
    ///
    /// [`MemoryError::OutOfFrames`] if that many cannot be promised, and
    /// [`MemoryError::OutOfHeap`] if there is no room for their list.
    pub(crate) fn promise(count: u64) -> Result<Self, MemoryError> {
        {
            let mut memory = MEMORY.lock();
            let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
            if !memory.frames.promise(count) {
                return Err(MemoryError::OutOfFrames);
            }
        }

        let mut pages = Self {
            frames: Vec::new(),
            count,
        };
        pages
            .frames
            .try_reserve_exact(to_usize(count))
            .map_err(|_| MemoryError::OutOfHeap)?;
        Ok(pages)
    }

    /// `count` cleared pages at once, for an object of bounded size.
    ///
    /// # Errors
    ///
    /// As for [`promise`](Self::promise) and [`supply`](Self::supply).
    pub(crate) fn new(count: u64) -> Result<Self, MemoryError> {
        let mut pages = Self::promise(count)?;
        while !pages.supply()? {}
        Ok(pages)
    }

    /// Takes and clears the next [`CLEAR_GROUP`] frames. Returns whether all
    /// pages now have their frame.
    ///
    /// # Errors
    ///
    /// [`MemoryError::OutOfFrames`] if a promised frame is missing.
    pub(crate) fn supply(&mut self) -> Result<bool, MemoryError> {
        let mut memory = MEMORY.lock();
        let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;

        for _ in 0..self.missing().min(CLEAR_GROUP) {
            let frame = memory
                .frames
                .take_promised()
                .ok_or(MemoryError::OutOfFrames)?;
            memory.page_table.fill_frame(&frame, |bytes| bytes.fill(0));
            self.frames.push(frame);
        }
        Ok(self.missing() == 0)
    }

    /// Copies `bytes` to `offset`, in pages that no page table shows yet
    /// (U3). `None`, with the front part copied, if they do not fit.
    pub(crate) fn write(&mut self, mut offset: u64, mut bytes: &[u8]) -> Option<()> {
        let mut memory = MEMORY.lock();
        let memory = memory.as_mut()?;

        while !bytes.is_empty() {
            let frame = self.frames.get(to_usize(offset / FRAME_SIZE))?;
            let within = to_usize(offset % FRAME_SIZE);
            let (now, rest) = bytes.split_at(bytes.len().min(FRAME_BYTES - within));
            memory.page_table.fill_frame(frame, |page| {
                if let Some(target) = page.get_mut(within..within + now.len()) {
                    target.copy_from_slice(now);
                }
            });
            offset += now.len() as u64;
            bytes = rest;
        }
        Some(())
    }

    /// Whether every byte of the pages, which no page table shows, is `byte` (test
    /// kernels).
    #[cfg(any(feature = "test-udev-blk", feature = "test-udev-set"))]
    pub(crate) fn is_filled_with(&self, byte: u8) -> bool {
        let mut memory = MEMORY.lock();
        let Some(memory) = memory.as_mut() else {
            return false;
        };

        self.frames.iter().all(|frame| {
            let mut is_filled = false;
            memory.page_table.fill_frame(frame, |page| {
                is_filled = page.iter().all(|&found| found == byte);
            });
            is_filled
        })
    }

    /// Bytes in all pages.
    pub(crate) const fn size(&self) -> u64 {
        self.count * FRAME_SIZE
    }

    /// The frames of `length` bytes from `offset`, both whole pages. `None` if
    /// the range leaves the object.
    pub(crate) fn frames(&self, offset: u64, length: u64) -> Option<&[Frame]> {
        let end = offset
            .checked_add(length)
            .filter(|&end| end <= self.size())?;
        self.frames
            .get(to_usize(offset / FRAME_SIZE)..to_usize(end / FRAME_SIZE))
    }

    fn missing(&self) -> u64 {
        self.count - self.frames.len() as u64
    }

    /// Gives the next [`RELEASE_GROUP`] frames back, and with the last ones the promise,
    /// of which `missing` frames were never taken. Returns whether all are gone.
    fn release_group(&mut self, missing: u64) -> bool {
        let mut memory = MEMORY.lock();
        let Some(memory) = memory.as_mut() else {
            return true;
        };

        let kept = self.frames.len().saturating_sub(RELEASE_GROUP);
        for frame in self.frames.drain(kept..) {
            // The allocator refuses only a frame that it did not hand out,
            // and then keeps it out of use (F6).
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a drop cannot act on a refused frame, which stays in use"
            )]
            let _ = memory.frames.free(frame);
        }
        if kept > 0 {
            return false;
        }

        // The list goes first, so the lists of all objects stay as small as
        // the number of their frames says (G2).
        self.frames = Vec::new();
        memory.frames.end_promise(self.count, missing);
        true
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        #[cfg(feature = "user-page-hooks")]
        crate::tests::hooks::pages_dropped();

        let missing = self.missing();
        while !self.release_group(missing) {
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::hold_is_over();
        }
    }
}
