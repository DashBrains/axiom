//! Physical frame allocator over the bootloader memory map.

use alloc::vec::Vec;

use super::to_usize;
use crate::arch::RegionMap;
use crate::boot::{MemoryRegion, MemoryRegionKind};

/// Bytes in a frame, as an address offset: one page of the user ABI.
pub(crate) const FRAME_SIZE: u64 = crate::arch::paging::PAGE_SIZE;
/// Bytes in a frame, as a length.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a page is 4 KiB, which fits any usize"
)]
pub(crate) const FRAME_BYTES: usize = FRAME_SIZE as usize;

// The driver and ELF libraries do not depend on the ABI, so the kernel,
// which hands them its frames and pages, ties their page sizes to it.
const _: () = assert!(abi::user::PAGE_SIZE == FRAME_SIZE);
const _: () = assert!(virtio_core::PAGE_SIZE == FRAME_BYTES);
const _: () = assert!(elf_check::PAGE_SIZE == FRAME_SIZE);

/// Frames that no memory object can take (ADR 0045), so page tables and
/// drivers still find some when objects have taken the rest. One address space
/// needs at most 515 frames for its page tables.
pub(crate) const FRAME_RESERVE: u64 = 1024;
/// Frames that all memory objects can hold together: 512 MiB. An object lists
/// its frames in the kernel heap, at 8 bytes each, and this keeps the lists
/// below 1 MiB of it.
pub(crate) const MAX_OBJECT_FRAMES: u64 = 128 * 1024;
/// The allocator uses no memory from this physical address on: 8 GiB. It
/// remembers freed frames in one bit each, so this keeps that map at 256 KiB
/// of the kernel heap.
const TRACKED_END: u64 = 8 << 30;

/// An exclusively owned 4 KiB physical frame from a `Usable` region.
///
/// Holding a `Frame` means owning that memory, and at most one token exists
/// per frame (invariant F4). The allocator creates tokens, and
/// [`Frame::reclaim`] rebuilds one only for a frame just removed from every
/// mapping. It is neither `Copy` nor `Clone`. Give it back with
/// [`FrameAllocator::free`]; dropping it leaks the frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    start: u64,
}

impl Frame {
    pub(crate) fn start_address(&self) -> u64 {
        self.start
    }

    /// Rebuilds the token for a frame being taken back from a mapping.
    ///
    /// # Safety
    ///
    /// `start` must be a frame this allocator handed out, now referenced by
    /// no mapping (and invalidated from the TLB), with no other `Frame`
    /// token for it in existence (invariant F4).
    pub(crate) unsafe fn reclaim(start: u64) -> Self {
        Self { start }
    }
}

/// Why [`FrameAllocator::free`] refused a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FreeError {
    /// Not a whole frame inside a usable region, or frame 0.
    NotUsable,
    /// Already free (a double free).
    AlreadyFree,
    /// Freed before [`FrameAllocator::track_free_frames`]. The frame leaks.
    NotTracked,
}

/// Hands out whole frames of the `Usable` regions: first frames that were
/// freed (lowest first), then fresh ones in memory-map order. Never returns
/// physical frame 0 or a frame that overlaps any non-usable region, even if
/// the map's regions overlap.
///
/// A memory object is promised its frames before it takes them. Nothing else
/// can take a promised frame.
pub(crate) struct FrameAllocator {
    regions: RegionMap,
    /// Index of the region currently being consumed.
    region: usize,
    /// Lowest address in `regions[region]` not yet considered.
    next: u64,
    /// Whole frames in `Usable` regions below [`TRACKED_END`], excluding
    /// physical frame 0.
    usable: u64,
    /// Those of them not yet considered.
    fresh: u64,
    /// Frames ever handed out (fresh or reused).
    allocated: u64,
    /// Frames given back with `free`.
    freed: u64,
    /// Freed frames, one bit for each frame up to the end of usable memory.
    free_map: Vec<u64>,
    /// How many bits are set in `free_map`.
    free_count: u64,
    /// No word of `free_map` before this one has a bit set.
    first_free: usize,
    /// Frames promised and not yet taken.
    promised: u64,
    /// Frames that memory objects hold or were promised.
    object_frames: u64,
}

impl FrameAllocator {
    /// # Safety
    ///
    /// Memory in `Usable` regions must be unused by anything else, and at
    /// most one `FrameAllocator` may exist for this memory map.
    pub(crate) unsafe fn new(regions: RegionMap) -> Self {
        let usable = usable_frames(regions);
        Self {
            regions,
            region: 0,
            next: 0,
            usable,
            fresh: usable,
            allocated: 0,
            freed: 0,
            free_map: Vec::new(),
            free_count: 0,
            first_free: 0,
            promised: 0,
            object_frames: 0,
        }
    }

    /// Makes room to remember every frame that is freed. Runs once, when the
    /// heap exists. A frame freed before leaks.
    pub(crate) fn track_free_frames(&mut self) -> Result<(), alloc::collections::TryReserveError> {
        let end = self
            .regions
            .iter()
            .filter(|region| region.kind == MemoryRegionKind::Usable)
            .map(usable_end)
            .max()
            .unwrap_or(0);
        let words = to_usize((end / FRAME_SIZE).div_ceil(u64::from(u64::BITS)));

        self.free_map.try_reserve_exact(words)?;
        self.free_map.resize(words, 0);
        Ok(())
    }

    /// A frame that is not promised. Its content is whatever it held before.
    pub(crate) fn allocate(&mut self) -> Option<Frame> {
        if self.available() == 0 {
            return None;
        }

        self.take()
    }

    /// Promises `count` frames to a memory object, all or none. Refuses to go
    /// below [`FRAME_RESERVE`] or above [`MAX_OBJECT_FRAMES`].
    pub(crate) fn promise(&mut self, count: u64) -> bool {
        let spare = self.available().saturating_sub(FRAME_RESERVE);
        if count > spare.min(MAX_OBJECT_FRAMES - self.object_frames) {
            return false;
        }

        self.promised += count;
        self.object_frames += count;
        true
    }

    /// Takes one of the promised frames.
    pub(crate) fn take_promised(&mut self) -> Option<Frame> {
        let promised = self.promised.checked_sub(1)?;
        let frame = self.take()?;

        self.promised = promised;
        Some(frame)
    }

    /// Ends the promise of `count` frames to an object that is gone and that
    /// never took `missing` of them. It gives back the others with
    /// [`free`](Self::free).
    pub(crate) fn end_promise(&mut self, count: u64, missing: u64) {
        self.promised = self.promised.saturating_sub(missing);
        self.object_frames = self.object_frames.saturating_sub(count);
    }

    /// Frames that are neither handed out nor promised.
    pub(crate) fn available(&self) -> u64 {
        (self.free_count + self.fresh).saturating_sub(self.promised)
    }

    fn take(&mut self) -> Option<Frame> {
        let frame = self.take_freed().or_else(|| self.take_fresh())?;
        self.allocated += 1;
        Some(frame)
    }

    /// Takes a frame back (invariants F2, F6). The token proves ownership;
    /// the checks below catch a misused `Frame::reclaim`.
    pub(crate) fn free(&mut self, frame: Frame) -> Result<(), FreeError> {
        let start = frame.start;
        if start == 0 || !start.is_multiple_of(FRAME_SIZE) || !self.is_usable(start) {
            return Err(FreeError::NotUsable);
        }
        let (index, bit) = free_bit(start);
        let word = self.free_map.get_mut(index).ok_or(FreeError::NotTracked)?;
        if *word & bit != 0 {
            return Err(FreeError::AlreadyFree);
        }

        *word |= bit;
        self.free_count += 1;
        self.first_free = self.first_free.min(index);
        self.freed += 1;
        Ok(())
    }

    /// The lowest freed frame.
    fn take_freed(&mut self) -> Option<Frame> {
        if self.free_count == 0 {
            return None;
        }

        let mut words = self.free_map.iter_mut().enumerate().skip(self.first_free);
        let (index, word) = words.find(|(_, word)| **word != 0)?;
        let bit = word.trailing_zeros();
        *word &= *word - 1;
        self.free_count -= 1;
        self.first_free = index;

        let number = index as u64 * u64::from(u64::BITS) + u64::from(bit);
        Some(Frame {
            start: number * FRAME_SIZE,
        })
    }

    /// Frames currently handed out and not given back.
    pub(crate) fn frames_in_use(&self) -> u64 {
        self.allocated - self.freed
    }

    /// Freed frames that wait for reuse.
    pub(crate) fn free_listed(&self) -> u64 {
        self.free_count
    }

    fn is_usable(&self, start: u64) -> bool {
        let Some(end) = start.checked_add(FRAME_SIZE) else {
            return false;
        };
        let inside = self.regions.iter().any(|region| {
            region.kind == MemoryRegionKind::Usable
                && region.start <= start
                && end <= usable_end(region)
        });
        inside && !self.overlaps_reserved(start, end)
    }

    fn take_fresh(&mut self) -> Option<Frame> {
        while let Some(region) = self.regions.get(self.region) {
            if region.kind == MemoryRegionKind::Usable
                && let Some(start) = align_up(self.next.max(region.start).max(FRAME_SIZE))
                && let Some(end) = start.checked_add(FRAME_SIZE)
                && end <= usable_end(region)
            {
                self.next = end;
                self.fresh = self.fresh.saturating_sub(1);
                if !self.overlaps_reserved(start, end) {
                    return Some(Frame { start });
                }
                continue;
            }
            self.region += 1;
            self.next = 0;
        }
        None
    }

    /// The whole frames this allocator can hand out over its life.
    pub(crate) fn usable_frames(&self) -> u64 {
        self.usable
    }

    pub(crate) fn allocated_frames(&self) -> u64 {
        self.allocated
    }

    /// Whether `[start, end)` touches any region that is not `Usable`.
    fn overlaps_reserved(&self, start: u64, end: u64) -> bool {
        self.regions.iter().any(|region| {
            region.kind != MemoryRegionKind::Usable && region.start < end && start < region.end
        })
    }
}

/// The end of the part of a `Usable` region that the allocator uses.
fn usable_end(region: MemoryRegion) -> u64 {
    region.end.min(TRACKED_END)
}

/// Whole frames in `Usable` regions, excluding physical frame 0 and everything
/// from [`TRACKED_END`] on.
fn usable_frames(regions: RegionMap) -> u64 {
    regions
        .iter()
        .filter(|region| region.kind == MemoryRegionKind::Usable)
        .filter_map(|region| {
            let first = align_up(region.start.max(FRAME_SIZE))?;
            let last = usable_end(region) & !(FRAME_SIZE - 1);
            Some(last.saturating_sub(first) / FRAME_SIZE)
        })
        .sum()
}

/// The word of the free map that holds the frame at `start`, and its bit.
fn free_bit(start: u64) -> (usize, u64) {
    let number = start / FRAME_SIZE;
    let bits = u64::from(u64::BITS);
    (to_usize(number / bits), 1 << (number % bits))
}

fn align_up(addr: u64) -> Option<u64> {
    Some(addr.checked_add(FRAME_SIZE - 1)? & !(FRAME_SIZE - 1))
}
