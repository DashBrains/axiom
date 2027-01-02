//! The pages of a memory object: frames that the object owns, cleared before
//! anything can map them.

use alloc::vec::Vec;

use crate::objects::jobs::{Charge, JobId, Reservation, finish_charge};
use crate::objects::{ObjectArena, with_objects};

use super::frame::{FRAME_BYTES, FRAME_SIZE, TRACKED_END};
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
    charge: Option<PageCharge>,
}

#[derive(Debug)]
enum PageCharge {
    Draft(Reservation),
    Live(Charge),
}

impl Pages {
    /// Promises `count` frames. [`supply`](Self::supply) takes them.
    ///
    /// # Errors
    ///
    /// [`MemoryError::OutOfFrames`] if that many cannot be promised, and
    /// [`MemoryError::OutOfHeap`] if there is no room for their list.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn promise(count: u64) -> Result<Self, MemoryError> {
        Self::promise_in(JobId::Root, count)
    }

    pub(crate) fn promise_in(job: JobId, count: u64) -> Result<Self, MemoryError> {
        if count > TRACKED_END / FRAME_SIZE {
            return Err(MemoryError::OutOfFrames);
        }
        let bytes = to_usize(count)
            .checked_mul(FRAME_BYTES + size_of::<Frame>())
            .ok_or(MemoryError::OutOfFrames)?;
        let reservation =
            (bytes != 0).then(|| with_objects(|arena, _| arena.reserve_charge_in(job, bytes)));

        let promised = {
            let mut memory = MEMORY.lock();
            memory
                .as_mut()
                .ok_or(MemoryError::NotInitialized)
                .and_then(|memory| {
                    if memory.frames.promise(count) {
                        Ok(())
                    } else {
                        Err(MemoryError::OutOfFrames)
                    }
                })
        };
        if let Err(error) = promised {
            if let Some(reservation) = reservation {
                reservation.cancel();
            }
            return Err(error);
        }

        let mut pages = Self {
            frames: Vec::new(),
            count,
            charge: reservation.map(PageCharge::Draft),
        };
        super::heap::provision(to_usize(count) * size_of::<Frame>(), || {
            pages.frames.try_reserve_exact(to_usize(count))
        })
        .map_err(|_| MemoryError::OutOfHeap)?;
        Ok(pages)
    }

    /// `count` cleared pages at once, for an object of bounded size.
    ///
    /// # Errors
    ///
    /// As for [`promise`](Self::promise) and [`supply`](Self::supply).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn new(count: u64) -> Result<Self, MemoryError> {
        Self::new_in(JobId::Root, count)
    }

    pub(crate) fn new_in(job: JobId, count: u64) -> Result<Self, MemoryError> {
        let mut pages = Self::promise_in(job, count)?;
        while !pages.supply()? {}
        Ok(pages)
    }

    pub(crate) fn payer(&self) -> JobId {
        match &self.charge {
            Some(PageCharge::Draft(r)) => r.payer(),
            Some(PageCharge::Live(c)) => c.payer(),
            None => JobId::Root,
        }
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

    /// The object takes ownership of all the supplied frames and their list.
    pub(crate) fn commit(&mut self, arena: &mut ObjectArena) {
        if self.count == 0 {
            return;
        }
        assert_eq!(
            self.missing(),
            0,
            "publishing pages requires all their frames"
        );
        let Some(PageCharge::Draft(reservation)) = self.charge.take() else {
            panic!("pages are published once");
        };
        self.charge = Some(PageCharge::Live(arena.commit_charge(reservation)));
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn backing(&self) -> (u64, usize) {
        (
            self.frames.len() as u64,
            self.frames.capacity() * size_of::<Frame>(),
        )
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

    pub(crate) fn missing(&self) -> u64 {
        self.count - self.frames.len() as u64
    }

    /// Gives the next [`RELEASE_GROUP`] frames back, and with the last ones the promise,
    /// of which `missing` frames were never taken. Returns whether all are gone.
    fn release_group(&mut self, missing: u64) -> (bool, usize) {
        let mut memory = MEMORY.lock();
        let memory = memory
            .as_mut()
            .unwrap_or_else(|| panic!("pages require a frame allocator"));

        let kept = self.frames.len().saturating_sub(RELEASE_GROUP);
        let before = memory.frames.frames_in_use();
        for frame in self.frames.drain(kept..) {
            // A refused frame stays charged and out of use (F6).
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the allocator keeps refused frames in use"
            )]
            let _ = memory.frames.free(frame);
        }
        let freed = to_usize(before - memory.frames.frames_in_use());
        if kept == 0 {
            // Return the frame list before withdrawing its promise (G2).
            self.frames = Vec::new();
            memory.frames.end_promise(self.count, missing);
        }
        (kept == 0, freed)
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        #[cfg(feature = "user-page-hooks")]
        crate::tests::hooks::pages_dropped();

        if self.count == 0 {
            return;
        }
        let missing = self.missing();
        let Some(mut charge) = self.charge.take() else {
            panic!("pages lost their charge");
        };
        let mut refused = 0;
        loop {
            let group = self.frames.len().min(RELEASE_GROUP);
            let (done, freed) = self.release_group(missing);
            refused += group - freed;
            let mut bytes = freed * FRAME_BYTES;
            if done {
                bytes +=
                    to_usize(self.count) * size_of::<Frame>() + to_usize(missing) * FRAME_BYTES;
            }
            if bytes != 0 {
                match &mut charge {
                    PageCharge::Draft(reservation) => reservation.cancel_part(bytes),
                    PageCharge::Live(charge) => {
                        with_objects(|arena, _| arena.refund_part(charge, bytes))
                    }
                }
            }
            if done {
                let refused_bytes = refused * FRAME_BYTES;
                match charge {
                    PageCharge::Draft(reservation) => reservation.finish(refused_bytes),
                    PageCharge::Live(charge) => finish_charge(charge, refused_bytes),
                }
                break;
            }
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::hold_is_over();
        }
    }
}
