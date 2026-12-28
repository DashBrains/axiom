//! Physical frame allocator over the bootloader memory map.

use crate::arch::RegionMap;
use crate::boot::MemoryRegionKind;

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
/// Freed frames kept for reuse. A free beyond this is refused (the frame
/// leaks), which the statistics report; it never corrupts ownership.
const FREE_CAPACITY: usize = 1024;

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
    /// Already on the free list (a double free).
    AlreadyFree,
    /// The free list is full; the frame is leaked.
    ListFull,
}

/// Hands out whole frames of the `Usable` regions: first frames that were
/// freed (most recent first), then fresh ones in memory-map order. Never
/// returns physical frame 0 or a frame that overlaps any non-usable region,
/// even if the map's regions overlap.
pub(crate) struct FrameAllocator {
    regions: RegionMap,
    /// Index of the region currently being consumed.
    region: usize,
    /// Lowest address in `regions[region]` not yet considered.
    next: u64,
    /// Frames ever handed out (fresh or reused).
    allocated: u64,
    /// Frames given back with `free`.
    freed: u64,
    /// Frees refused because the list was full (those frames leak).
    leaked: u64,
    free_list: [u64; FREE_CAPACITY],
    free_len: usize,
}

impl FrameAllocator {
    /// # Safety
    ///
    /// Memory in `Usable` regions must be unused by anything else, and at
    /// most one `FrameAllocator` may exist for this memory map.
    pub(crate) unsafe fn new(regions: RegionMap) -> Self {
        Self {
            regions,
            region: 0,
            next: 0,
            allocated: 0,
            freed: 0,
            leaked: 0,
            free_list: [0; FREE_CAPACITY],
            free_len: 0,
        }
    }

    pub(crate) fn allocate(&mut self) -> Option<Frame> {
        if let Some(index) = self.free_len.checked_sub(1)
            && let Some(&start) = self.free_list.get(index)
        {
            self.free_len = index;
            self.allocated += 1;
            return Some(Frame { start });
        }
        self.allocate_fresh()
    }

    /// Takes a frame back (invariants F2, F6). The token proves ownership;
    /// the checks below catch a misused `Frame::reclaim`.
    pub(crate) fn free(&mut self, frame: Frame) -> Result<(), FreeError> {
        let start = frame.start;
        if start == 0 || !start.is_multiple_of(FRAME_SIZE) || !self.is_usable(start) {
            return Err(FreeError::NotUsable);
        }
        let listed = self.free_list.get(..self.free_len).unwrap_or(&[]);
        if listed.contains(&start) {
            return Err(FreeError::AlreadyFree);
        }
        let Some(slot) = self.free_list.get_mut(self.free_len) else {
            self.leaked += 1;
            return Err(FreeError::ListFull);
        };
        *slot = start;
        self.free_len += 1;
        self.freed += 1;
        Ok(())
    }

    /// Frames currently handed out and not given back.
    pub(crate) fn frames_in_use(&self) -> u64 {
        self.allocated - self.freed
    }

    /// Frames waiting on the free list.
    pub(crate) fn free_listed(&self) -> usize {
        self.free_len
    }

    fn is_usable(&self, start: u64) -> bool {
        let Some(end) = start.checked_add(FRAME_SIZE) else {
            return false;
        };
        let inside = self.regions.iter().any(|region| {
            region.kind == MemoryRegionKind::Usable && region.start <= start && end <= region.end
        });
        inside && !self.overlaps_reserved(start, end)
    }

    fn allocate_fresh(&mut self) -> Option<Frame> {
        while let Some(region) = self.regions.get(self.region) {
            if region.kind == MemoryRegionKind::Usable
                && let Some(start) = align_up(self.next.max(region.start).max(FRAME_SIZE))
                && let Some(end) = start.checked_add(FRAME_SIZE)
                && end <= region.end
            {
                self.next = end;
                if !self.overlaps_reserved(start, end) {
                    self.allocated += 1;
                    return Some(Frame { start });
                }
                continue;
            }
            self.region += 1;
            self.next = 0;
        }
        None
    }

    /// Whole frames in `Usable` regions, excluding physical frame 0.
    pub(crate) fn usable_frames(&self) -> u64 {
        self.regions
            .iter()
            .filter(|region| region.kind == MemoryRegionKind::Usable)
            .filter_map(|region| {
                let first = align_up(region.start.max(FRAME_SIZE))?;
                let last = region.end & !(FRAME_SIZE - 1);
                Some(last.saturating_sub(first) / FRAME_SIZE)
            })
            .sum()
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

fn align_up(addr: u64) -> Option<u64> {
    Some(addr.checked_add(FRAME_SIZE - 1)? & !(FRAME_SIZE - 1))
}
