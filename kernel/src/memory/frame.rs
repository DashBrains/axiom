//! Physical frame allocator over the bootloader memory map.

use alloc::vec::Vec;
use core::ops::Range;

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

/// Frames kept out of object promises and heap growth. Covers a full native
/// address space (515 tables) in addition to the device reserve.
pub(crate) const FRAME_RESERVE: u64 = 1024;
/// The full DMA window and its three possible parent tables, rounded up.
/// Other kernel work that must make progress has its backing from boot.
pub(super) const EMERGENCY_FRAMES: u64 = super::dma::DMA_PAGES + 4;
const _: () = assert!(FRAME_RESERVE >= EMERGENCY_FRAMES + 515);
/// The allocator uses no memory from this physical address on: 8 GiB. It
/// remembers freed frames in one bit each, so this keeps that map at 256 KiB
/// of the kernel heap.
pub(crate) const TRACKED_END: u64 = 8 << 30;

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
/// freed (lowest first), then fresh ones by address. Never returns physical
/// frame 0 or a frame that overlaps any non-usable region, even if the map's
/// regions overlap. [`next_run`] alone decides which frames these are.
///
/// A memory object is promised its frames before it takes them. Nothing else
/// can take a promised frame.
pub(crate) struct FrameAllocator {
    regions: RegionMap,
    /// The part of the current run that was never handed out.
    run: Range<u64>,
    /// Frames in all runs.
    usable: u64,
    /// Those of them never handed out.
    fresh: u64,
    /// Frames ever handed out (fresh or reused).
    allocated: u64,
    /// Frames given back with `free`.
    freed: u64,
    /// Every run, by address, to check a freed frame quickly.
    runs: Vec<Range<u64>>,
    /// Freed frames, one bit for each frame up to the end of usable memory.
    free_map: Vec<u64>,
    /// How many bits are set in `free_map`.
    free_count: u64,
    /// No word of `free_map` before this one has a bit set.
    first_free: usize,
    /// Frames promised to memory objects and not yet taken.
    promised: u64,
    /// Frames promised to page-table builds and not yet taken.
    table_promised: u64,
    /// Frames that memory objects hold or were promised.
    object_frames: u64,
}

impl FrameAllocator {
    /// Reserves the five CPU startup frames before the allocator has handed out any RAM.
    pub(crate) fn reserve_cpu_start(&mut self, start_limit: u64) -> Option<[Frame; 5]> {
        debug_assert_eq!(self.allocated, 0);
        let first = next_run(self.regions, 0)?.start;
        let second = next_run(self.regions, first + FRAME_SIZE)?.start;
        if first >= start_limit || second >= 0x1_0000_0000 || self.available() < 5 {
            return None;
        }

        Some(core::array::from_fn(|_| match self.allocate_kernel() {
            Some(frame) => frame,
            None => panic!("the available startup frames disappeared"),
        }))
    }

    /// # Safety
    ///
    /// Memory in `Usable` regions must be unused by anything else, and at
    /// most one `FrameAllocator` may exist for this memory map.
    pub(crate) unsafe fn new(regions: RegionMap) -> Self {
        let usable = usable_frames(regions);
        Self {
            regions,
            run: 0..0,
            usable,
            fresh: usable,
            allocated: 0,
            freed: 0,
            runs: Vec::new(),
            free_map: Vec::new(),
            free_count: 0,
            first_free: 0,
            promised: 0,
            table_promised: 0,
            object_frames: 0,
        }
    }

    /// Lists the runs, and makes room to remember every frame that is freed.
    /// Called once, when the heap exists. A frame freed before leaks.
    pub(crate) fn track_free_frames(&mut self) -> Result<(), alloc::collections::TryReserveError> {
        let mut end = 0;
        while let Some(run) = next_run(self.regions, end) {
            end = run.end;
            self.runs.try_reserve(1)?;
            self.runs.push(run);
        }
        let words = to_usize((end / FRAME_SIZE).div_ceil(u64::from(u64::BITS)));

        self.free_map.try_reserve_exact(words)?;
        self.free_map.resize(words, 0);
        Ok(())
    }

    /// A frame that is not promised. Its content is whatever it held before.
    pub(crate) fn allocate(&mut self) -> Option<Frame> {
        if self.grantable() == 0 {
            return None;
        }

        self.take()
    }

    /// Boot and device backing may use the emergency reserve.
    pub(crate) fn allocate_kernel(&mut self) -> Option<Frame> {
        if self.available() == 0 {
            return None;
        }

        self.take()
    }

    /// Promises `count` frames to a memory object, all or none.
    pub(crate) fn promise(&mut self, count: u64) -> bool {
        if count > self.available().saturating_sub(FRAME_RESERVE) {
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

    /// Promises `count` frames for page tables, leaving the emergency reserve intact.
    pub(crate) fn promise_tables(&mut self, count: u64) -> bool {
        if count > self.grantable() {
            return false;
        }

        self.table_promised += count;
        true
    }

    /// Takes one of the frames promised for page tables.
    pub(crate) fn take_table_promised(&mut self) -> Option<Frame> {
        let promised = self.table_promised.checked_sub(1)?;
        let frame = self.take()?;

        self.table_promised = promised;
        Some(frame)
    }

    /// Releases `count` unused promised page-table frames.
    pub(crate) fn cancel_table_promise(&mut self, count: u64) {
        assert!(
            count <= self.table_promised,
            "table promise cancellation exceeds promised frames"
        );
        self.table_promised -= count;
    }

    /// Frames promised to memory objects and not yet taken.
    pub(crate) fn promised_frames(&self) -> u64 {
        self.promised
    }

    /// Frames promised to page-table builds and not yet taken.
    pub(crate) fn table_promised_frames(&self) -> u64 {
        self.table_promised
    }

    /// Frames that memory objects hold or were promised.
    pub(crate) fn object_frames(&self) -> u64 {
        self.object_frames
    }

    /// Frames that are neither handed out nor promised.
    pub(crate) fn available(&self) -> u64 {
        (self.free_count + self.fresh).saturating_sub(self.promised + self.table_promised)
    }

    /// Unpromised frames available to ordinary kernel work.
    pub(crate) fn grantable(&self) -> u64 {
        self.available().saturating_sub(EMERGENCY_FRAMES)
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
        if self.free_map.is_empty() {
            return Err(FreeError::NotTracked);
        }
        if !start.is_multiple_of(FRAME_SIZE) || !self.is_usable(start) {
            return Err(FreeError::NotUsable);
        }
        let (index, bit) = free_bit(start);
        let word = self.free_map.get_mut(index).ok_or(FreeError::NotUsable)?;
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

    /// Whether the whole frame at `start` lies in a run.
    fn is_usable(&self, start: u64) -> bool {
        let index = self.runs.partition_point(|run| run.end <= start);
        self.runs.get(index).is_some_and(|run| run.start <= start)
    }

    /// The lowest frame that was never handed out.
    fn take_fresh(&mut self) -> Option<Frame> {
        if self.run.is_empty() {
            self.run = next_run(self.regions, self.run.end)?;
        }

        let start = self.run.start;
        self.run.start += FRAME_SIZE;
        self.fresh = self.fresh.saturating_sub(1);
        Some(Frame { start })
    }

    /// The whole frames this allocator can hand out over its life.
    pub(crate) fn usable_frames(&self) -> u64 {
        self.usable
    }

    pub(crate) fn allocated_frames(&self) -> u64 {
        self.allocated
    }
}

/// The end of the part of a `Usable` region that the allocator uses.
fn usable_end(region: MemoryRegion) -> u64 {
    region.end.min(TRACKED_END)
}

/// Whole frames that the allocator can hand out over its life.
fn usable_frames(regions: RegionMap) -> u64 {
    let mut frames = 0;
    let mut from = 0;
    while let Some(run) = next_run(regions, from) {
        frames += (run.end - run.start) / FRAME_SIZE;
        from = run.end;
    }
    frames
}

/// The lowest run of whole frames at or above `from` that the allocator may
/// hand out. Each frame lies in one `Usable` region, below [`TRACKED_END`],
/// and touches no other kind of region. Frame 0 is never in a run.
///
/// The count of usable frames, the walk that hands them out, and the list that
/// a freed frame is checked against all come from here, so they agree also
/// where regions overlap.
fn next_run(regions: RegionMap, from: u64) -> Option<Range<u64>> {
    let mut from = from.max(FRAME_SIZE);
    loop {
        let mut best: Option<Range<u64>> = None;
        for region in regions.iter() {
            if region.kind != MemoryRegionKind::Usable {
                continue;
            }
            let Some(start) = align_up(region.start.max(from)) else {
                continue;
            };
            let end = align_down(usable_end(region));
            if start < end && best.as_ref().is_none_or(|run| start < run.start) {
                best = Some(start..end);
            }
        }
        let run = best?;

        let first_end = run.start + FRAME_SIZE;
        let mut blocked: Option<u64> = None;
        for region in regions.iter() {
            if region.kind != MemoryRegionKind::Usable
                && region.start < first_end
                && run.start < region.end
            {
                blocked = Some(blocked.map_or(region.end, |end| end.max(region.end)));
            }
        }
        if let Some(end) = blocked {
            from = align_up(end)?;
            continue;
        }

        // What is reserved behind the first frame ends the run.
        let mut end = run.end;
        for region in regions.iter() {
            if region.kind != MemoryRegionKind::Usable
                && region.start < run.end
                && run.start < region.end
            {
                end = end.min(align_down(region.start));
            }
        }
        return Some(run.start..end);
    }
}

/// The word of the free map that holds the frame at `start`, and its bit.
fn free_bit(start: u64) -> (usize, u64) {
    let number = start / FRAME_SIZE;
    let bits = u64::from(u64::BITS);
    (to_usize(number / bits), 1 << (number % bits))
}

const fn align_down(address: u64) -> u64 {
    address & !(FRAME_SIZE - 1)
}

fn align_up(addr: u64) -> Option<u64> {
    Some(addr.checked_add(FRAME_SIZE - 1)? & !(FRAME_SIZE - 1))
}

/// Runs an allocator over regions that overlap in each way firmware could
/// report them. It touches no memory.
#[cfg(feature = "test-memory")]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(crate) fn test_overlapping_regions() {
    use MemoryRegionKind::{FirmwareRam, KernelReserved, OtherReserved, Usable};

    const PAGES: u64 = 0x1000;
    let region = |start, end, kind| MemoryRegion { start, end, kind };
    let regions = RegionMap::synthetic(&[
        // A second usable region repeats the end of the first.
        region(0, 0x5000, Usable),
        region(0x3000, 0x7800, Usable),
        // Reserved memory inside a usable region, from the middle of a frame
        // to the middle of another, and at both of its ends.
        region(0x10_0000, 0x10_0000 + PAGES * FRAME_SIZE, Usable),
        region(0x18_0800, 0x18_2800, FirmwareRam),
        region(0xf_f000, 0x10_2000, KernelReserved),
        region(0x10f_f800, 0x120_0000, OtherReserved),
        // Reserved memory over a whole usable region.
        region(0x200_0000, 0x200_4000, Usable),
        region(0x1ff_0000, 0x201_0000, OtherReserved),
        // The end of the memory that the allocator uses.
        region(TRACKED_END - 0x2000, TRACKED_END + 0x2000, Usable),
    ]);
    // Frames 1 to 6. Of the large region, 2 frames at the front, 3 in the
    // middle, and 1 at the end are reserved. Then the last 2.
    let usable = 6 + (PAGES - 2 - 3 - 1) + 2;
    let is_reserved = |start: u64| {
        regions.iter().any(|region| {
            region.kind != Usable && region.start < start + FRAME_SIZE && start < region.end
        })
    };

    // SAFETY: nothing uses the memory of the frames, and this is the only
    // allocator for this made-up map.
    let mut frames = unsafe { FrameAllocator::new(regions) };
    frames.track_free_frames().expect("a free map");
    assert_eq!(frames.usable_frames(), usable);
    let promised = frames.available() - FRAME_RESERVE;
    assert!(!frames.promise(promised + 1), "the reserve stays");
    assert!(frames.promise(promised));

    // The frames that are not promised, and then the promised ones, are there.
    let mut last = 0;
    let mut take = |frame: Option<Frame>| {
        let frame = frame.expect("a frame that was counted");
        let start = frame.start_address();
        assert!(start > last && start + FRAME_SIZE <= TRACKED_END);
        assert!(!is_reserved(start), "frame {start:#x} is reserved");
        last = start;
        frame
    };
    for _ in 0..FRAME_RESERVE - EMERGENCY_FRAMES {
        let frame = frames.allocate();
        take(frame);
    }
    assert_eq!(frames.allocate(), None, "the emergency reserve stays");
    for _ in 0..EMERGENCY_FRAMES {
        let frame = frames.allocate_kernel();
        take(frame);
    }
    assert_eq!(frames.allocate(), None, "the rest is promised");
    let mut taken = Vec::new();
    for _ in 0..promised {
        let frame = frames.take_promised();
        taken.push(take(frame));
    }
    assert_eq!(frames.take_promised(), None);
    assert_eq!((frames.available(), frames.promised_frames()), (0, 0));

    for frame in taken {
        assert_eq!(frames.free(frame), Ok(()));
    }
    for start in [0, 0x7000, 0x10_1000, 0x18_0000, 0x18_2000, 0x200_1000] {
        let refused = frames.free(Frame { start });
        assert_eq!(refused, Err(FreeError::NotUsable), "{start:#x}");
    }

    const OLD_LIMIT: u64 = 128 * 1024;
    let large = RegionMap::synthetic(&[region(FRAME_SIZE, 1 << 30, Usable)]);
    // SAFETY: this is a separate made-up map; no test accesses any of its frames.
    let mut frames = unsafe { FrameAllocator::new(large) };
    assert!(frames.promise(OLD_LIMIT + 1));

    let grantable = frames.grantable();
    assert!(!frames.promise_tables(grantable + 1));
    assert!(frames.promise_tables(4));
    assert_eq!(frames.table_promised_frames(), 4);
    assert_eq!(frames.grantable(), grantable - 4);
    assert!(frames.take_table_promised().is_some());
    assert_eq!(frames.table_promised_frames(), 3);
    assert_eq!(frames.grantable(), grantable - 4);
    frames.cancel_table_promise(3);
    assert_eq!(frames.table_promised_frames(), 0);
    assert_eq!(frames.grantable(), grantable - 1);
}
