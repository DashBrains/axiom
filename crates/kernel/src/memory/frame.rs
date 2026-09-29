//! Physical frame allocator over the bootloader memory map.

use bootloader_api::info::{MemoryRegion, MemoryRegionKind};

pub const FRAME_SIZE: u64 = 4096;

/// An exclusively owned 4 KiB physical frame from a `Usable` region.
///
/// Only [`FrameAllocator`] creates frames, each at most once, so holding a
/// `Frame` means owning that memory. It is neither `Copy` nor `Clone`.
/// Dropping one leaks the frame: frames are not reclaimed yet.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    start: u64,
}

impl Frame {
    pub fn start_address(&self) -> u64 {
        self.start
    }
}

/// Hands out each whole frame of the `Usable` regions once, in memory-map
/// order. Never returns physical frame 0 or a frame that overlaps any
/// non-usable region, even if the map's regions overlap.
pub struct FrameAllocator {
    regions: &'static [MemoryRegion],
    /// Index of the region currently being consumed.
    region: usize,
    /// Lowest address in `regions[region]` not yet considered.
    next: u64,
    allocated: u64,
}

impl FrameAllocator {
    /// # Safety
    ///
    /// Memory in `Usable` regions must be unused by anything else, and at
    /// most one `FrameAllocator` may exist for this memory map.
    pub unsafe fn new(regions: &'static [MemoryRegion]) -> Self {
        Self {
            regions,
            region: 0,
            next: 0,
            allocated: 0,
        }
    }

    pub fn allocate(&mut self) -> Option<Frame> {
        while let Some(region) = self.regions.get(self.region) {
            if region.kind == MemoryRegionKind::Usable
                && let Some(start) = align_up(self.next.max(region.start).max(FRAME_SIZE))
                && let Some(end) = start.checked_add(FRAME_SIZE)
                && end <= region.end
            {
                self.next = end;
                if !self.overlaps_reserved(start) {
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
    pub fn usable_frames(&self) -> u64 {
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

    pub fn allocated_frames(&self) -> u64 {
        self.allocated
    }

    fn overlaps_reserved(&self, start: u64) -> bool {
        let end = start + FRAME_SIZE;
        self.regions.iter().any(|region| {
            region.kind != MemoryRegionKind::Usable && region.start < end && start < region.end
        })
    }
}

fn align_up(addr: u64) -> Option<u64> {
    Some(addr.checked_add(FRAME_SIZE - 1)? & !(FRAME_SIZE - 1))
}
