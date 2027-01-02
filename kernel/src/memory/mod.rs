//! Physical memory, kernel paging, and the kernel heap.
//!
//! The frame-ownership, mapping-lifetime, and initialization invariants that
//! this module maintains are documented in `docs/invariants.md`.

pub(crate) mod dma;
mod firmware;
pub(crate) mod frame;
pub(crate) mod heap;
pub(crate) mod mmio;
mod pages;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ops::Range;

#[cfg(feature = "user-page-hooks")]
use crate::arch::paging::PageChange;
use crate::arch::paging::{
    FAST_PLAN_SLOTS, FAST_TABLES_IN_A_HOLD, KernelPageTable, MapError, PLAN_SLOTS_IN_A_HOLD,
    PlanProgress, Reclaimed, Teardown, UserAlias, UserMapping, UserPage, UserRange, UserSource,
    UserWalk,
};
#[cfg(feature = "qemu-test")]
use crate::arch::paging::{UserAccess, UserAddress, UserLeaf};
use crate::arch::{self, RegionMap};
use crate::boot::{BootData, MemoryRegionKind};
use crate::synchronization::{Lock, LockName};
#[cfg(feature = "test-memory")]
pub(crate) use firmware::test_firmware_coverage;
pub(crate) use firmware::{FirmwareCopyError, copy_firmware};
use frame::{FRAME_BYTES, FRAME_SIZE};
pub(crate) use frame::{Frame, FrameAllocator};
pub(crate) use pages::Pages;

/// A `u64` address or size as a `usize` on the kernel's 64-bit targets.
#[expect(
    clippy::cast_possible_truncation,
    reason = "usize is 64 bits wide on kernel targets"
)]
pub(crate) const fn to_usize(value: u64) -> usize {
    const { assert!(size_of::<usize>() == size_of::<u64>()) };
    value as usize
}

/// Errors reported across the memory subsystem boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryError {
    /// `init` was called a second time.
    AlreadyInitialized,
    /// The memory subsystem is used before `init` succeeded.
    NotInitialized,
    /// The bootloader did not map physical memory.
    MissingPhysicalMemoryMapping,
    /// Every usable frame has been handed out.
    OutOfFrames,
    /// The heap has no room for a list of frames.
    OutOfHeap,
    /// A page-table update was refused.
    Map(MapError),
    /// A device-memory range is misaligned, overflows, or overlaps RAM.
    NotDeviceMemory,
    /// The loader's framebuffer does not translate to its promised range.
    InvalidFramebufferMapping,
    /// The MMIO or DMA window is full.
    WindowFull,
}

/// Maps memory errors onto the shared ABI error set.
impl From<MemoryError> for abi::AxiomError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::AlreadyInitialized | MemoryError::NotInitialized => Self::Busy,
            MemoryError::MissingPhysicalMemoryMapping => Self::InvalidArgument,
            MemoryError::OutOfFrames | MemoryError::OutOfHeap | MemoryError::WindowFull => {
                Self::OutOfMemory
            }
            MemoryError::NotDeviceMemory | MemoryError::InvalidFramebufferMapping => {
                Self::InvalidArgument
            }
            MemoryError::Map(error) => error.into(),
        }
    }
}

/// Maps paging errors onto the shared ABI error set.
impl From<MapError> for abi::AxiomError {
    fn from(error: MapError) -> Self {
        match error {
            MapError::OutOfFrames => Self::OutOfMemory,
            MapError::InvalidOffset
            | MapError::InvalidAddress
            | MapError::AlreadyMapped
            | MapError::LargerMapping
            | MapError::UnusableTable
            | MapError::NotMapped
            | MapError::KernelMappingsFrozen => Self::InvalidArgument,
            MapError::InUse => Self::Busy,
        }
    }
}

impl From<MapError> for MemoryError {
    fn from(error: MapError) -> Self {
        match error {
            MapError::OutOfFrames => Self::OutOfFrames,
            MapError::InvalidOffset
            | MapError::InvalidAddress
            | MapError::AlreadyMapped
            | MapError::LargerMapping
            | MapError::UnusableTable
            | MapError::NotMapped
            | MapError::KernelMappingsFrozen
            | MapError::InUse => Self::Map(error),
        }
    }
}

/// Snapshot of memory statistics.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MemoryStats {
    /// Regions in the bootloader memory map.
    pub regions: usize,
    /// Bytes in `Usable` regions.
    pub usable_bytes: u64,
    /// Whole frames that the allocator can hand out over its life.
    pub usable_frames: u64,
    /// Frames ever handed out, including reuse (only grows).
    pub allocated_frames: u64,
    /// Frames handed out and not yet freed.
    pub frames_in_use: u64,
    /// Freed frames waiting for reuse.
    pub free_listed: u64,
    /// Frames promised to memory objects that have not taken them yet.
    #[cfg_attr(
        not(feature = "qemu-test"),
        expect(dead_code, reason = "read by the test cases")
    )]
    pub promised_frames: u64,
    /// Frames promised to page-table builds that have not taken them yet.
    #[cfg_attr(
        not(feature = "qemu-test"),
        expect(dead_code, reason = "read by the test cases")
    )]
    pub table_promised_frames: u64,
    /// Frames that memory objects hold or were promised.
    #[cfg_attr(
        not(feature = "qemu-test"),
        expect(dead_code, reason = "read by the test cases")
    )]
    pub object_frames: u64,
    /// User pages mapped across all address spaces.
    pub user_pages: u64,
    /// Live address spaces.
    pub address_spaces: usize,
    /// Heap capacity in bytes.
    pub heap_size: usize,
    /// Heap bytes currently allocated.
    pub heap_used: usize,
    /// Pages mapped in the MMIO window (device memory, not frames).
    pub mmio_pages: u64,
    /// DMA pages allocated (frames, counted in `frames_in_use`).
    pub dma_pages: u64,
}

impl core::fmt::Display for MemoryStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} KiB usable in {} regions, {}/{} frames in use ({} allocated, {} free-listed), {} user pages in {} address spaces, heap {}/{} KiB used",
            self.usable_bytes / 1024,
            self.regions,
            self.frames_in_use,
            self.usable_frames,
            self.allocated_frames,
            self.free_listed,
            self.user_pages,
            self.address_spaces,
            self.heap_used / 1024,
            self.heap_size / 1024
        )
    }
}

/// Initial slots in the root registry at boot.
const INITIAL_ADDRESS_SPACES: usize = 32;
/// Temporary cap on live registered address-space roots until job quotas replace it.
pub(crate) const MAX_ADDRESS_SPACES: usize = 128;
const ROOT_BITMAP_WORDS: usize = MAX_ADDRESS_SPACES.div_ceil(u64::BITS as usize);

const PLACE_MASK: u64 = FRAME_SIZE - 1;

/// Stable identity of a registered address-space root inside [`MEMORY`].
///
/// The physical root frame is page-aligned, so the low 12 bits carry its stable
/// slot index in the root registry without growing [`AddressSpace`] or
/// `CallerIdentity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RegisteredRoot(u64);

impl RegisteredRoot {
    fn new(root: u64, place: usize) -> Self {
        const { assert!(MAX_ADDRESS_SPACES as u64 <= FRAME_SIZE) };
        assert_eq!(root & PLACE_MASK, 0, "root frame must be page-aligned");
        assert!(place < MAX_ADDRESS_SPACES, "root place must fit cap");
        Self(root | place as u64)
    }

    pub(crate) const fn root(self) -> u64 {
        self.0 & !PLACE_MASK
    }

    #[cfg(feature = "qemu-test")]
    pub(crate) const fn place(self) -> usize {
        self.index()
    }

    const fn index(self) -> usize {
        to_usize(self.0 & PLACE_MASK)
    }
}

/// A virtual address in one registered address space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpaceAddress {
    pub(crate) root: RegisteredRoot,
    pub(crate) virt: u64,
}

/// A page range in one registered address space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpaceRange {
    pub(crate) root: RegisteredRoot,
    pub(crate) span: mapping_table::Span,
}

/// Result of staging and publishing a larger root registry.
pub(crate) enum RootGrowth {
    /// Replaced an older table whose `old_bytes` are already back in the heap.
    Published { old_bytes: usize },
    /// Another CPU published a table at least as large; the staged table is freed.
    Raced,
}

struct SpaceTables {
    root: u64,
    /// Immutable bounds supplied by the address-space owner when it creates the root.
    limits: mapping_table::Span,
    tables: u64,
}

pub(crate) const SPACE_RECORD_BYTES: usize = size_of::<Option<SpaceTables>>();
type SpaceEntries = Box<[Option<SpaceTables>]>;

/// Growable root registry whose installed entries keep their slot indices.
struct SpaceRegistry {
    entries: SpaceEntries,
    /// Bit `i` is set iff slot `i` (`i < entries.len()`) is free.
    free: [u64; ROOT_BITMAP_WORDS],
    live: usize,
    #[cfg(feature = "qemu-test")]
    refuse_growth: bool,
}

fn allocate_spaces(capacity: usize) -> Result<SpaceEntries, MemoryError> {
    let mut entries = Vec::new();
    heap::provision(capacity * SPACE_RECORD_BYTES, || {
        entries.try_reserve_exact(capacity)
    })
    .map_err(|_| MemoryError::OutOfHeap)?;
    entries.resize_with(capacity, || None);
    debug_assert_eq!(entries.capacity(), capacity);
    Ok(entries.into_boxed_slice())
}

impl SpaceRegistry {
    fn new() -> Result<Self, MemoryError> {
        let entries = allocate_spaces(INITIAL_ADDRESS_SPACES)?;
        let mut registry = Self {
            entries,
            free: [0; ROOT_BITMAP_WORDS],
            live: 0,
            #[cfg(feature = "qemu-test")]
            refuse_growth: false,
        };
        for index in 0..INITIAL_ADDRESS_SPACES {
            registry.mark_free(index);
        }
        Ok(registry)
    }

    const fn backing_bytes(&self) -> usize {
        self.entries.len() * SPACE_RECORD_BYTES
    }

    #[cfg(feature = "qemu-test")]
    const fn capacity(&self) -> usize {
        self.entries.len()
    }

    fn bit_slot(&mut self, index: usize) -> (&mut u64, u64) {
        let word = self
            .free
            .get_mut(index / u64::BITS as usize)
            .unwrap_or_else(|| panic!("root registry index fits bitmap"));
        (word, 1 << (index % u64::BITS as usize))
    }

    fn mark_free(&mut self, index: usize) {
        let (word, bit) = self.bit_slot(index);
        *word |= bit;
    }

    fn mark_used(&mut self, index: usize) {
        let (word, bit) = self.bit_slot(index);
        *word &= !bit;
    }

    fn next_free(&self) -> Option<usize> {
        for (word_index, &word) in self.free.iter().enumerate() {
            if word != 0 {
                return Some(word_index * u64::BITS as usize + word.trailing_zeros() as usize);
            }
        }
        None
    }

    fn next_capacity(&self) -> Option<usize> {
        #[cfg(feature = "qemu-test")]
        if self.refuse_growth {
            return None;
        }
        if self.entries.len() >= MAX_ADDRESS_SPACES {
            return None;
        }
        Some((self.entries.len() * 2).min(MAX_ADDRESS_SPACES))
    }

    fn insert(&mut self, place: usize, space: SpaceTables) -> RegisteredRoot {
        let root = space.root;
        let slot = self
            .entries
            .get_mut(place)
            .unwrap_or_else(|| panic!("free root registry place must be in bounds"));
        assert!(slot.is_none(), "free root registry place must be empty");
        *slot = Some(space);
        self.mark_used(place);
        self.live += 1;
        RegisteredRoot::new(root, place)
    }

    fn get(&self, registered: RegisteredRoot) -> Option<&SpaceTables> {
        self.entries
            .get(registered.index())?
            .as_ref()
            .filter(|space| space.root == registered.root())
    }

    fn get_mut(&mut self, registered: RegisteredRoot) -> Option<&mut SpaceTables> {
        self.entries
            .get_mut(registered.index())?
            .as_mut()
            .filter(|space| space.root == registered.root())
    }

    fn take(&mut self, registered: RegisteredRoot) -> Option<SpaceTables> {
        let place = registered.index();
        let slot = self.entries.get_mut(place)?;
        if !slot
            .as_ref()
            .is_some_and(|space| space.root == registered.root())
        {
            return None;
        }
        let space = slot.take()?;
        self.mark_free(place);
        self.live -= 1;
        Some(space)
    }

    fn publish(&mut self, mut next: SpaceEntries) -> Result<SpaceEntries, SpaceEntries> {
        let old_len = self.entries.len();
        let new_len = next.len();
        if new_len <= old_len {
            return Err(next);
        }
        for (slot, existing) in next.iter_mut().zip(self.entries.iter_mut()) {
            *slot = existing.take();
        }
        for index in old_len..new_len {
            self.mark_free(index);
        }
        Ok(core::mem::replace(&mut self.entries, next))
    }

    #[cfg(feature = "qemu-test")]
    fn find_by_root(&self, root: u64) -> Option<RegisteredRoot> {
        self.entries.iter().enumerate().find_map(|(index, slot)| {
            let space = slot.as_ref()?;
            (space.root == root).then(|| RegisteredRoot::new(root, index))
        })
    }
}

struct Memory {
    regions: RegionMap,
    physical_memory_offset: u64,
    framebuffer: Option<Range<u64>>,
    frames: FrameAllocator,
    cpu_start: Option<[Frame; 5]>,
    page_table: KernelPageTable,
    heap: heap::Backing,
    /// Roots of live address spaces; only these (and the kernel's own
    /// table) may be activated.
    spaces: SpaceRegistry,
    user_pages: u64,
    kernel_stack_pages: usize,
    mmio_pages: u64,
    dma_pages: u64,
}

impl Memory {
    fn allows_space_range(&self, range: SpaceRange) -> bool {
        self.spaces
            .get(range.root)
            .is_some_and(|space| space.limits.contains(range.span))
    }

    #[cfg(feature = "qemu-test")]
    fn space(&self, root: u64) -> Option<&SpaceTables> {
        self.spaces
            .find_by_root(root)
            .and_then(|registered| self.spaces.get(registered))
    }

    #[cfg(feature = "qemu-test")]
    fn is_space(&self, root: u64) -> bool {
        self.spaces.find_by_root(root).is_some()
    }
}

static MEMORY: Lock<Option<Memory>> = Lock::new(LockName::Memory, None);

/// Builds the frame allocator from the boot memory map, takes over the
/// active page table, and maps and initializes the heap. Runs once, before
/// any heap allocation.
pub(crate) fn init(data: &BootData) -> Result<(), MemoryError> {
    let mut memory = MEMORY.lock();
    if memory.is_some() {
        return Err(MemoryError::AlreadyInitialized);
    }

    let offset = data
        .physical_memory_offset
        .ok_or(MemoryError::MissingPhysicalMemoryMapping)?;
    let regions = data.regions;

    // SAFETY: `BootData` guarantees that nothing uses a `Usable` region;
    // MEMORY is still empty under the lock, so this is the map's only
    // allocator.
    let mut frames = unsafe { FrameAllocator::new(regions) };
    let start_limit = if cfg!(feature = "test-cpu-start-no-frame") {
        FRAME_SIZE
    } else {
        0x10_0000
    };
    let cpu_start = frames.reserve_cpu_start(start_limit);
    // SAFETY: `BootData` guarantees that all physical memory is mapped at
    // `offset`; MEMORY is empty, so no other KernelPageTable exists.
    let mut page_table = unsafe { KernelPageTable::active(offset) }?;
    let framebuffer = data
        .framebuffer_mapping
        .as_ref()
        .map(|mapping| framebuffer_range(&page_table, mapping))
        .transpose()?;
    let heap = heap::init(&mut page_table, &mut frames)?;
    frames
        .track_free_frames()
        .map_err(|_| MemoryError::OutOfHeap)?;
    let spaces = SpaceRegistry::new()?;

    *memory = Some(Memory {
        regions,
        physical_memory_offset: offset,
        framebuffer,
        frames,
        cpu_start,
        page_table,
        heap,
        spaces,
        user_pages: 0,
        kernel_stack_pages: 0,
        mmio_pages: 0,
        dma_pages: 0,
    });
    Ok(())
}

/// Writes and maps the startup page while nobody can execute it yet.
pub(crate) fn prepare_cpu_start(
    write: impl FnOnce(&mut [u8; FRAME_BYTES], u32, u32),
) -> Option<u8> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    let frames = memory.cpu_start.as_ref()?;
    Some(memory.page_table.prepare_cpu_start(frames, write))
}

/// Returns the startup frames once no CPU can enter or still use their mapping.
pub(crate) fn release_cpu_start() {
    let mut memory = MEMORY.lock();
    if let Some(memory) = memory.as_mut()
        && let Some(frames) = memory.cpu_start.take()
    {
        for frame in frames {
            memory.page_table.fill_frame(&frame, |bytes| bytes.fill(0));
            assert_eq!(memory.frames.free(frame), Ok(()));
        }
    }
}

#[cfg(any(
    feature = "test-smp",
    feature = "test-cpu-start",
    feature = "test-cpu-start-late",
    feature = "test-cpu-start-no-frame"
))]
pub(crate) fn cpu_start_reserved() -> usize {
    MEMORY
        .lock()
        .as_ref()
        .and_then(|memory| memory.cpu_start.as_ref())
        .map_or(0, |frames| frames.len())
}

fn framebuffer_range(
    page_table: &KernelPageTable,
    mapping: &Range<u64>,
) -> Result<Range<u64>, MemoryError> {
    let invalid = MemoryError::InvalidFramebufferMapping;
    let length = mapping.end.checked_sub(mapping.start).ok_or(invalid)?;
    if length == 0 {
        return Err(invalid);
    }

    // The framebuffer handoff trusts the loader's contiguous mapping, so only its ends need translation.
    let start = page_table.translate(mapping.start).ok_or(invalid)?;
    let end = start.checked_add(length).ok_or(invalid)?;
    if page_table.translate(mapping.end - 1) != Some(end - 1) {
        return Err(invalid);
    }
    Ok(start..end)
}

/// The physical memory of the boot screen, if there is one.
pub(crate) fn framebuffer() -> Option<Range<u64>> {
    MEMORY.lock().as_ref()?.framebuffer.clone()
}

/// Current memory statistics.
pub(crate) fn stats() -> Result<MemoryStats, MemoryError> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref().ok_or(MemoryError::NotInitialized)?;
    let usable_bytes = memory
        .regions
        .iter()
        .filter(|region| region.kind == MemoryRegionKind::Usable)
        .map(|region| region.end.saturating_sub(region.start))
        .sum();
    let (heap_size, heap_used) = heap::usage();

    Ok(MemoryStats {
        regions: memory.regions.len(),
        usable_bytes,
        usable_frames: memory.frames.usable_frames(),
        allocated_frames: memory.frames.allocated_frames(),
        frames_in_use: memory.frames.frames_in_use(),
        free_listed: memory.frames.free_listed(),
        promised_frames: memory.frames.promised_frames(),
        table_promised_frames: memory.frames.table_promised_frames(),
        object_frames: memory.frames.object_frames(),
        user_pages: memory.user_pages,
        address_spaces: memory.spaces.live,
        heap_size,
        heap_used,
        mmio_pages: memory.mmio_pages,
        dma_pages: memory.dma_pages,
    })
}

fn retry_heap(retry: &mut heap::Retry) -> bool {
    #[cfg(feature = "test-limits")]
    crate::tests::limits::at_heap_growth();
    let mut memory = MEMORY.lock();
    memory.as_mut().is_some_and(|memory| {
        retry.advance(&mut memory.heap, &mut memory.page_table, &mut memory.frames)
    })
}

#[cfg(feature = "test-smp-unmap")]
pub(crate) fn grow_heap() -> Result<(), MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    memory.heap.grow(&mut memory.page_table, &mut memory.frames)
}

#[cfg(feature = "test-limits")]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(crate) fn test_heap_partial_growth_rollback() -> usize {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().expect("memory is initialized");
    let staged = heap::EXTENT_PAGES as u64 / 2;
    let count = memory.frames.available() - frame::FRAME_RESERVE - staged;
    assert!(memory.frames.promise(count));
    let (capacity, used) = heap::usage();
    let first = heap::HEAP_START + capacity as u64;
    let before = memory.frames.frames_in_use();
    let acquired = memory.frames.allocated_frames();

    let result = memory.heap.grow(&mut memory.page_table, &mut memory.frames);
    assert_eq!(result, Err(MemoryError::OutOfFrames));
    assert_eq!(memory.frames.allocated_frames() - acquired, staged);
    assert_eq!(memory.frames.frames_in_use(), before);
    assert_eq!(heap::usage(), (capacity, used));
    for page in 0..heap::EXTENT_PAGES as u64 {
        assert_eq!(memory.page_table.translate(first + page * FRAME_SIZE), None);
    }
    assert_eq!(
        memory.heap.recount(&memory.page_table) * FRAME_BYTES,
        capacity
    );
    memory.frames.end_promise(count, count);
    memory
        .heap
        .grow(&mut memory.page_table, &mut memory.frames)
        .expect("a complete extent");
    assert_eq!(
        memory.heap.recount(&memory.page_table) * FRAME_BYTES,
        capacity + heap::EXTENT_BYTES
    );
    memory.heap.limit()
}

/// Keeps the current backing fixed for allocation-failure fixtures.
#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-mem-negative",
    feature = "test-msg-negative"
))]
pub(crate) struct FixedHeap;

#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-mem-negative",
    feature = "test-msg-negative"
))]
impl FixedHeap {
    pub(crate) fn new() -> Self {
        assert!(!Self::toggle(), "heap must allow growth before the fixture");
        Self
    }

    fn toggle() -> bool {
        let mut memory = MEMORY.lock();
        let memory = memory
            .as_mut()
            .unwrap_or_else(|| panic!("the test heap is initialized"));
        let refused = memory.heap.refuse_growth;
        memory.heap.refuse_growth = !refused;
        refused
    }
}

#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-mem-negative",
    feature = "test-msg-negative"
))]
impl Drop for FixedHeap {
    fn drop(&mut self) {
        assert!(Self::toggle(), "heap must remain fixed through the fixture");
    }
}

/// Hands out one unused physical frame.
#[cfg(any(
    feature = "test-memory",
    feature = "test-smp-unmap",
    feature = "test-limits"
))]
pub(crate) fn allocate_frame() -> Result<Frame, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    memory.frames.allocate().ok_or(MemoryError::OutOfFrames)
}

/// Takes every frame that is not promised, as page tables and drivers could
/// (the mapping tests).
#[cfg(any(
    feature = "test-mem-negative",
    feature = "test-delegate-negative",
    feature = "test-spawn",
    feature = "test-udev-negative"
))]
pub(crate) fn take_every_frame() -> Vec<Frame> {
    let mut taken = Vec::new();
    while let Some(frame) = MEMORY
        .lock()
        .as_mut()
        .and_then(|memory| memory.frames.allocate_kernel())
    {
        taken.push(frame);
    }
    taken
}

/// Gives back what [`take_every_frame`] took.
#[cfg(any(
    feature = "test-mem-negative",
    feature = "test-delegate-negative",
    feature = "test-spawn",
    feature = "test-udev-negative",
    feature = "test-limits"
))]
pub(crate) fn give_back(taken: Vec<Frame>) {
    for frame in taken {
        let mut memory = MEMORY.lock();
        let freed = memory.as_mut().map(|memory| memory.frames.free(frame));
        assert_eq!(freed, Some(Ok(())), "a taken frame is accepted back");
    }
}

/// Translates a kernel virtual address to its physical address.
#[cfg(feature = "qemu-test")]
pub(crate) fn translate(virt: u64) -> Option<u64> {
    MEMORY.lock().as_ref()?.page_table.translate(virt)
}

/// The bootloader memory map.
pub(crate) fn regions() -> Result<RegionMap, MemoryError> {
    let memory = MEMORY.lock();
    Ok(memory.as_ref().ok_or(MemoryError::NotInitialized)?.regions)
}

/// Whether the initial kernel page table leaves the user window unused.
pub(crate) fn user_window_unmapped() -> Result<bool, MemoryError> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref().ok_or(MemoryError::NotInitialized)?;
    Ok(memory.page_table.user_window_unmapped())
}

/// Maps `pages` fresh kernel data pages starting one page above `base`,
/// leaving the page at `base` unmapped as a guard, and returns the stack top.
///
/// Acquires all frames and leaf tables before installing any PTE, rolling back
/// cleanly on failure so no partial mapping or frame leaks.
pub(crate) fn map_kernel_stack(base: u64, pages: u64) -> Result<u64, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let count = to_usize(pages);
    let mut staged: [Option<Frame>; 4] = [None, None, None, None];
    assert!(count <= staged.len(), "kernel stack exceeds four pages");

    let prepare = (|| {
        for page in 1..=pages {
            memory
                .page_table
                .prepare_unused_kernel_page(base + page * FRAME_SIZE, &mut memory.frames)?;
        }
        for slot in staged.iter_mut().take(count) {
            *slot = Some(memory.frames.allocate().ok_or(MemoryError::OutOfFrames)?);
        }
        Ok(())
    })();
    if let Err(error) = prepare {
        for frame in staged.into_iter().flatten() {
            assert_eq!(memory.frames.free(frame), Ok(()));
        }
        return Err(error);
    }

    memory
        .page_table
        .install_kernel_data(base + FRAME_SIZE, staged.into_iter().flatten());
    memory.kernel_stack_pages += count;
    Ok(base + (pages + 1) * FRAME_SIZE)
}

/// Prepares kernel page tables for `virt` (used at boot for the initial stack window).
pub(crate) fn prepare_kernel_stack_table(virt: u64) -> Result<(), MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    memory
        .page_table
        .prepare_kernel_data(virt, &mut memory.frames)?;
    Ok(())
}

/// Clears leaf PTEs for a batch of kernel stacks under `MEMORY`; caller must run
/// `confirm_all` before [`free_kernel_stack_frames`].
pub(crate) fn unmap_kernel_stack_batch(
    bases: &[u64],
    pages: u64,
    out: &mut [Option<Frame>],
) -> usize {
    let mut memory = MEMORY.lock();
    let memory = memory
        .as_mut()
        .unwrap_or_else(|| panic!("unmap_kernel_stack_batch requires initialized memory"));
    let mut total = 0;
    for &base in bases {
        let rest = out
            .get_mut(total..)
            .unwrap_or_else(|| panic!("stack reclaim frame buffer too small"));
        total += memory
            .page_table
            .unmap_kernel_data((base + FRAME_SIZE, pages), rest);
    }
    memory.kernel_stack_pages -= total;
    total
}

/// Returns unmapped kernel stack frames after `confirm_all`.
pub(crate) fn free_kernel_stack_frames(frames: &mut [Option<Frame>]) {
    let mut memory = MEMORY.lock();
    let memory = memory
        .as_mut()
        .unwrap_or_else(|| panic!("free_kernel_stack_frames requires initialized memory"));
    for frame in frames.iter_mut().filter_map(Option::take) {
        assert_eq!(memory.frames.free(frame), Ok(()));
    }
}

#[cfg(feature = "job-recount")]
pub(crate) fn kernel_stack_pages() -> usize {
    MEMORY.lock().as_ref().map_or(0, |m| m.kernel_stack_pages)
}

/// Current heap backing of the root registry in bytes.
pub(crate) fn root_registry_bytes() -> usize {
    MEMORY
        .lock()
        .as_ref()
        .map_or(0, |memory| memory.spaces.backing_bytes())
}

/// Current slot capacity of the root registry (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn root_registry_capacity() -> usize {
    MEMORY
        .lock()
        .as_ref()
        .map_or(0, |memory| memory.spaces.capacity())
}

/// Prevents the root registry from growing past its current capacity (test kernels).
#[cfg(feature = "qemu-test")]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "test switch for one failure"
)]
pub(crate) fn refuse_root_growth(refuse: bool) -> bool {
    let mut memory = MEMORY.lock();
    let memory = memory
        .as_mut()
        .unwrap_or_else(|| panic!("the test memory subsystem is initialized"));
    core::mem::replace(&mut memory.spaces.refuse_growth, refuse)
}

/// Creates an address space and returns its registered root, asking `grow`
/// to account for any root-registry expansion allocated outside [`MEMORY`].
pub(crate) fn create_address_space_with(
    limits: mapping_table::Span,
    mut grow: impl FnMut(
        usize,
        &mut dyn FnMut() -> Result<RootGrowth, MemoryError>,
    ) -> Result<(), MemoryError>,
) -> Result<RegisteredRoot, MemoryError> {
    if !arch::paging::USER_LIMITS.contains(limits) {
        return Err(MapError::InvalidAddress.into());
    }

    loop {
        let next_capacity = {
            let mut memory = MEMORY.lock();
            let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
            if let Some(place) = memory.spaces.next_free() {
                let root = memory.page_table.create_address_space(&mut memory.frames)?;
                return Ok(memory.spaces.insert(
                    place,
                    SpaceTables {
                        root,
                        limits,
                        tables: 1,
                    },
                ));
            }
            if memory.frames.grantable() == 0 {
                return Err(MemoryError::OutOfFrames);
            }
            memory
                .spaces
                .next_capacity()
                .ok_or(MemoryError::OutOfFrames)?
        };

        let bytes = next_capacity * SPACE_RECORD_BYTES;
        grow(bytes, &mut || {
            let staged = allocate_spaces(next_capacity)?;
            let outcome = {
                let mut memory = MEMORY.lock();
                let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
                memory.spaces.publish(staged)
            };
            match outcome {
                Ok(old) => {
                    let old_bytes = old.len() * SPACE_RECORD_BYTES;
                    drop(old);
                    Ok(RootGrowth::Published { old_bytes })
                }
                Err(unused) => {
                    drop(unused);
                    Ok(RootGrowth::Raced)
                }
            }
        })?;
    }
}

/// Creates an address space and returns its physical root (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn create_address_space(limits: mapping_table::Span) -> Result<u64, MemoryError> {
    create_address_space_with(limits, |_, publish| publish().map(|_| ())).map(RegisteredRoot::root)
}

#[cfg(feature = "qemu-test")]
fn resolve_root(root: u64) -> Result<RegisteredRoot, MemoryError> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref().ok_or(MemoryError::NotInitialized)?;
    memory
        .spaces
        .find_by_root(root)
        .ok_or(MemoryError::Map(MapError::InvalidAddress))
}

/// Destroys an address space that no CPU uses and frees its page tables, in several
/// holds of the memory lock. The owners of its pages can free them afterward (F2).
///
/// # Panics
///
/// If a CPU uses the address space (P7).
#[cfg(any(
    feature = "test-memory",
    feature = "test-mem-negative",
    feature = "test-smp-lock",
    feature = "test-smp-unmap"
))]
pub(crate) fn destroy_address_space(root: u64) -> Result<Reclaimed, MemoryError> {
    reclaim_address_space(forget_address_space(resolve_root(root)?)?, |_| {})
}

/// Frees the tables of a root that was removed from the live registry.
pub(crate) fn reclaim_address_space(
    mut teardown: Teardown,
    mut release: impl FnMut(u64),
) -> Result<Reclaimed, MemoryError> {
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::hold_is_over();

    loop {
        let before = teardown.reclaimed().tables;
        let done = free_page_tables(&mut teardown)?;
        let freed = teardown.reclaimed().tables - before;
        if freed != 0 {
            release(freed);
        }
        if done {
            return Ok(teardown.reclaimed());
        }

        #[cfg(feature = "test-smp-unmap")]
        crate::tests::smp_unmap::hold_is_over();
    }
}

/// Takes `root` out of the live address spaces, so nothing finds a page through it any
/// more. The caller frees its tables.
pub(crate) fn forget_address_space(root: RegisteredRoot) -> Result<Teardown, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if memory.spaces.get(root).is_none() {
        return Err(MemoryError::Map(MapError::InvalidAddress));
    }

    memory.page_table.check_unused(root.root())?;
    let space = memory
        .spaces
        .take(root)
        .unwrap_or_else(|| panic!("the root remains live until it is detached (P7)"));
    Ok(Teardown::new(root.root(), space.tables))
}

/// Frees the next page tables of `teardown`. Returns whether they are all gone.
fn free_page_tables(teardown: &mut Teardown) -> Result<bool, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;

    let before = teardown.reclaimed().pages;
    #[cfg(feature = "test-smp-unmap")]
    let visited = teardown.visited();
    let is_done = memory.page_table.free_tables(teardown, &mut memory.frames);
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::record_parent_slots(teardown.visited() - visited);
    let unmapped = teardown.reclaimed().pages - before;
    memory.user_pages = memory.user_pages.saturating_sub(unmapped);
    Ok(is_done)
}

/// Reconciles allocator ownership with each registered tree and named kernel use.
#[cfg(feature = "job-recount")]
pub(crate) fn recount_frames(
    page_frames: u64,
    (draft_frames, draft_promised, pending_tables): (u64, u64, u64),
) -> (usize, u64) {
    let memory = MEMORY.lock();
    let memory = memory
        .as_ref()
        .unwrap_or_else(|| panic!("recount requires initialized memory"));
    let mut roots = 0;
    let mut tables = 0;
    for (index, slot) in memory.spaces.entries.iter().enumerate() {
        let word = memory
            .spaces
            .free
            .get(index / u64::BITS as usize)
            .copied()
            .unwrap_or_else(|| panic!("root registry index fits bitmap"));
        let bit = (word >> (index % u64::BITS as usize)) & 1 != 0;
        assert_eq!(
            bit,
            slot.is_none(),
            "root registry free bitmap differs from its slots"
        );
        let Some(space) = slot else {
            continue;
        };
        let walked = memory.page_table.walk_user_tables(space.root);
        assert_eq!(
            walked, space.tables,
            "the root registry differs from its page tables"
        );
        roots += 1;
        tables += walked;
    }
    assert_eq!(
        roots, memory.spaces.live,
        "root registry live count differs from its slots"
    );

    let promised = memory.frames.promised_frames();
    assert_eq!(
        promised, draft_promised,
        "promised frames differ from drafts"
    );
    assert_eq!(
        memory.frames.table_promised_frames(),
        pending_tables,
        "promised table frames differ from live changes"
    );
    let allocated_to_pages = memory.frames.object_frames() - promised;
    assert_eq!(
        page_frames + draft_frames,
        allocated_to_pages,
        "page objects differ from supplied frames"
    );
    let heap = memory.heap.recount(&memory.page_table);
    let stacks = memory.kernel_stack_pages;
    let startup = memory.cpu_start.as_ref().map_or(0, |frames| frames.len());
    let kernel =
        (heap + stacks + startup) as u64 + memory.page_table.kernel_tables() + memory.dma_pages;
    assert_eq!(
        memory.frames.frames_in_use(),
        tables + allocated_to_pages + kernel,
        "the frame recount must account for every allocation",
    );
    (roots, tables)
}

/// Private page tables charged to `root`, including the root.
#[cfg(any(
    feature = "job-recount",
    feature = "test-mem-negative",
    feature = "test-jobs-root"
))]
pub(crate) fn user_table_count(root: u64) -> Option<u64> {
    MEMORY
        .lock()
        .as_ref()?
        .space(root)
        .map(|space| space.tables)
}

/// Root of the kernel's own address space.
pub(crate) fn kernel_root() -> Result<u64, MemoryError> {
    let memory = MEMORY.lock();
    Ok(memory
        .as_ref()
        .ok_or(MemoryError::NotInitialized)?
        .page_table
        .kernel_root())
}

/// Physical frame of the user page at `virt` in `root` (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn user_frame(root: u64, virt: u64) -> Option<u64> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(root).then_some(())?;
    memory.page_table.user_frame(root, virt)
}

/// The page-table entry of the user page at `address`, in a live address space
/// (the cases with registers).
#[cfg(feature = "device-hooks")]
pub(crate) fn user_entry_bits(address: UserAddress) -> Option<u64> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(address.root).then_some(())?;
    memory.page_table.user_entry_bits(address)
}

/// Copies from one page at `from`, in a live address space, whether it is present or not
/// (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn peek_user(from: UserAddress, destination: &mut [u8]) -> Option<()> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(from.root).then_some(())?;
    memory.page_table.peek_user(from, destination)
}

/// Copies to one page at `to`, in a live address space, whether it is present and
/// writable or not (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn poke_user(to: UserAddress, source: &[u8]) -> Option<()> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    memory.is_space(to.root).then_some(())?;
    memory.page_table.poke_user(to, source)
}

/// Whether the live address space shares the required kernel mappings.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_mappings_match(root: u64) -> bool {
    let memory = MEMORY.lock();
    memory.as_ref().is_some_and(|memory| {
        memory.is_space(root) && memory.page_table.kernel_mappings_match(root)
    })
}

/// Changes page-table entries only in the live root's own range.
fn with_space_range<R>(
    range: SpaceRange,
    f: impl FnOnce(&mut Memory, UserRange) -> Result<R, MapError>,
) -> Result<R, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if !memory.allows_space_range(range) {
        return Err(MemoryError::Map(MapError::InvalidAddress));
    }
    let user_range = UserRange {
        root: range.root.root(),
        span: range.span,
    };
    Ok(f(memory, user_range)?)
}

/// Compact state for a multi-hold table preflight count over a span.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TablePlan {
    root: RegisteredRoot,
    span: mapping_table::Span,
    start_tables: u64,
    next_virt: u64,
    needed: u64,
}

impl TablePlan {
    const fn is_done(&self) -> bool {
        self.next_virt == self.span.end()
    }
}

/// Result of advancing a [`TablePlan`] by one bounded hold.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlanAdvance {
    Continue,
    Done,
    /// The address space ended or installed tables concurrently; restart.
    Stale,
}

/// Outcome of [`prepare_space_range`].
#[derive(Clone, Copy, Debug)]
pub(crate) enum PrepareTables {
    /// All needed tables were installed in this hold.
    Installed,
    /// `needed` table frames are promised and must be installed in bounded groups.
    Deferred(u64),
    /// Counting exceeded one hold's slot budget; `*plan` holds the cursor and
    /// nothing was marked or promised.
    Continue,
}

/// Checks the exact table count and frame budget before `mark` can change the
/// range table. Promises the needed table frames before `mark` so heap growth
/// inside `mark` cannot take them, and cancels the promise if `mark` fails.
/// Installs small counts in the same hold, or returns [`PrepareTables::Deferred`]
/// for bounded multi-hold installation.
pub(crate) fn prepare_space_range<E: From<MemoryError>>(
    range: SpaceRange,
    plan: &mut Option<TablePlan>,
    mark: impl FnOnce(u64, &mut heap::Provision<'_>) -> Result<(), E>,
) -> Result<PrepareTables, E> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let space = memory
        .spaces
        .get_mut(range.root)
        .filter(|space| space.limits.contains(range.span))
        .ok_or(MemoryError::Map(MapError::InvalidAddress))?;
    let user_range = UserRange {
        root: range.root.root(),
        span: range.span,
    };

    let (needed, visited) = match plan.take() {
        Some(done)
            if done.is_done()
                && done.root == range.root
                && done.span == range.span
                && done.start_tables == space.tables =>
        {
            (done.needed, usize::MAX)
        }
        _ => {
            let mut next_virt = range.span.start();
            let mut needed = 0;
            let grantable = memory.frames.grantable();
            match memory
                .page_table
                .step_plan(
                    user_range,
                    (&mut next_virt, &mut needed, grantable, PLAN_SLOTS_IN_A_HOLD),
                )
                .map_err(MemoryError::from)?
            {
                PlanProgress::Continue => {
                    *plan = Some(TablePlan {
                        root: range.root,
                        span: range.span,
                        start_tables: space.tables,
                        next_virt,
                        needed,
                    });
                    return Ok(PrepareTables::Continue);
                }
                PlanProgress::Done { visited } => (needed, visited),
            }
        }
    };

    if needed != 0 && !memory.frames.promise_tables(needed) {
        return Err(MemoryError::Map(MapError::OutOfFrames).into());
    }

    // `table_promised` already excludes `needed` from `available()`, so heap
    // growth inside `mark` cannot take frames reserved for this change.
    let marked = mark(needed, &mut |bytes, allocate| {
        if allocate() {
            return true;
        }
        let mut retry = heap::Retry::new(bytes);
        while retry.advance(&mut memory.heap, &mut memory.page_table, &mut memory.frames) {
            if allocate() {
                return true;
            }
        }
        false
    });
    if let Err(error) = marked {
        if needed != 0 {
            memory.frames.cancel_table_promise(needed);
        }
        return Err(error);
    }

    if needed == 0 {
        return Ok(PrepareTables::Installed);
    }

    if visited <= FAST_PLAN_SLOTS && needed <= FAST_TABLES_IN_A_HOLD {
        let mut next_virt = range.span.start();
        let mut remaining = needed;
        let progress = memory
            .page_table
            .install_tables_step(
                user_range,
                (&mut next_virt, &mut memory.frames, &mut remaining),
            )
            .unwrap_or_else(|error| {
                panic!("a checked page-table hierarchy changed (G4): {error:?}")
            });
        assert!(
            progress.done && remaining == 0 && progress.added == needed,
            "the fast-path page tables must match the promised budget (G4)"
        );
        space.tables += progress.added;
        return Ok(PrepareTables::Installed);
    }

    Ok(PrepareTables::Deferred(needed))
}

/// Advances a multi-hold table preflight count by one bounded `MEMORY` hold.
pub(crate) fn advance_table_plan(plan: &mut TablePlan) -> Result<PlanAdvance, MemoryError> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref().ok_or(MemoryError::NotInitialized)?;
    let Some(space) = memory.spaces.get(plan.root) else {
        return Ok(PlanAdvance::Stale);
    };
    if space.tables != plan.start_tables {
        return Ok(PlanAdvance::Stale);
    }

    let user_range = UserRange {
        root: plan.root.root(),
        span: plan.span,
    };
    let grantable = memory.frames.grantable();
    match memory.page_table.step_plan(
        user_range,
        (
            &mut plan.next_virt,
            &mut plan.needed,
            grantable,
            PLAN_SLOTS_IN_A_HOLD,
        ),
    )? {
        PlanProgress::Continue => Ok(PlanAdvance::Continue),
        PlanProgress::Done { .. } => Ok(PlanAdvance::Done),
    }
}

/// Installs one bounded group of promised page tables for `range`.
pub(crate) fn install_table_group(
    range: SpaceRange,
    next_virt: &mut u64,
    remaining: &mut u64,
) -> Result<(u64, bool), MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let space = memory
        .spaces
        .get_mut(range.root)
        .ok_or(MemoryError::Map(MapError::InvalidAddress))?;
    let user_range = UserRange {
        root: range.root.root(),
        span: range.span,
    };
    let progress = memory
        .page_table
        .install_tables_step(user_range, (next_virt, &mut memory.frames, remaining))?;
    space.tables += progress.added;
    Ok((progress.added, progress.done))
}

/// Returns unused promised page-table frames to the frame allocator.
pub(crate) fn cancel_table_promise(count: u64) {
    if count == 0 {
        return;
    }
    let mut memory = MEMORY.lock();
    let memory = memory
        .as_mut()
        .unwrap_or_else(|| panic!("cancel_table_promise requires initialized memory"));
    memory.frames.cancel_table_promise(count);
}

#[cfg(any(feature = "test-memory", feature = "test-smp-unmap"))]
pub(crate) fn prepare_user_range<E: From<MemoryError>>(
    range: UserRange,
    mark: impl FnOnce(u64, &mut heap::Provision<'_>) -> Result<(), E>,
) -> Result<(), E> {
    let space_range = SpaceRange {
        root: resolve_root(range.root)?,
        span: range.span,
    };
    let mut mark = Some(mark);
    let mut plan = None;
    loop {
        let prepared = prepare_space_range(space_range, &mut plan, |needed, provision| {
            let f = mark
                .take()
                .unwrap_or_else(|| panic!("prepare_user_range calls mark at most once"));
            f(needed, provision)
        })?;
        match prepared {
            PrepareTables::Installed => return Ok(()),
            PrepareTables::Deferred(mut remaining) => {
                let mut next_virt = range.span.start();
                loop {
                    let (_, done) =
                        install_table_group(space_range, &mut next_virt, &mut remaining)?;
                    if done {
                        cancel_table_promise(remaining);
                        return Ok(());
                    }
                }
            }
            PrepareTables::Continue => {
                if let Some(current) = plan.as_mut() {
                    loop {
                        match advance_table_plan(current)? {
                            PlanAdvance::Continue => {}
                            PlanAdvance::Done => break,
                            PlanAdvance::Stale => {
                                plan = None;
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Temporarily holds grantable frames so only `leave` remain available.
#[cfg(any(feature = "test-mem-negative", feature = "test-tickets-negative"))]
pub(crate) struct LimitGrantableFrames {
    held: Vec<Frame>,
}

#[cfg(any(feature = "test-mem-negative", feature = "test-tickets-negative"))]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
impl LimitGrantableFrames {
    pub(crate) fn leaving(leave: u64) -> Self {
        let count = {
            let memory = MEMORY.lock();
            memory
                .as_ref()
                .expect("initialized memory")
                .frames
                .grantable()
                .saturating_sub(leave)
        };
        let mut held = Vec::new();
        held.try_reserve_exact(to_usize(count))
            .expect("frame list backing");
        let mut memory = MEMORY.lock();
        let frames = &mut memory.as_mut().expect("initialized memory").frames;
        while frames.grantable() > leave {
            held.push(frames.allocate().expect("grantable frame"));
        }
        Self { held }
    }
}

#[cfg(any(feature = "test-mem-negative", feature = "test-tickets-negative"))]
impl Drop for LimitGrantableFrames {
    fn drop(&mut self) {
        let mut memory = MEMORY.lock();
        if let Some(memory) = memory.as_mut() {
            for frame in self.held.drain(..) {
                assert_eq!(memory.frames.free(frame), Ok(()), "test frame freed");
            }
        }
    }
}

/// Maps pages that [`prepare_space_range`] prepared. A memory object owns the
/// frames, and it outlives the mapping (F2). Registers of a device count as user
/// pages too.
pub(crate) fn map_space_range(
    range: SpaceRange,
    source: UserSource<'_>,
    kind: UserPage,
) -> Result<(), MemoryError> {
    with_space_range(range, |memory, user_range| {
        let mapping = UserMapping {
            range: user_range,
            source,
            kind,
        };
        synchronize(&mapping);
        memory.page_table.map_user_range(mapping)?;
        memory.user_pages += user_range.span.length() / FRAME_SIZE;
        Ok(())
    })
}

#[cfg(any(feature = "test-memory", feature = "test-smp-unmap"))]
pub(crate) fn map_user_range(mapping: UserMapping<'_>) -> Result<(), MemoryError> {
    map_space_range(
        SpaceRange {
            root: resolve_root(mapping.range.root)?,
            span: mapping.range.span,
        },
        mapping.source,
        mapping.kind,
    )
}

/// Takes the access away that pages of `kind` do not have. Returns whether
/// an entry changed. The caller confirms the pass before releasing its mark.
pub(crate) fn take_space_access(range: SpaceRange, kind: UserPage) -> Result<bool, MemoryError> {
    with_space_range(range, |memory, user_range| {
        memory.page_table.take_user_access(user_range, kind)
    })
}

/// Gives mapped pages the access of `kind`, which allows all that they
/// allow now. They show `source` before and after.
pub(crate) fn give_space_access(
    range: SpaceRange,
    source: UserSource<'_>,
    kind: UserPage,
) -> Result<(), MemoryError> {
    with_space_range(range, |memory, user_range| {
        let mapping = UserMapping {
            range: user_range,
            source,
            kind,
        };
        synchronize(&mapping);
        memory.page_table.give_user_access(user_range, kind)
    })
}

/// Prepares the frames of `mapping` if its pages become executable.
fn synchronize(mapping: &UserMapping<'_>) {
    if let (UserPage::Code, UserSource::Frames(frames)) = (mapping.kind, mapping.source) {
        arch::synchronize_code(frames);
    }
}

/// Unmaps every page in `range`. Returns whether an entry changed. The
/// caller confirms the pass before releasing its mappings or its mark.
pub(crate) fn unmap_space_range(range: SpaceRange) -> Result<bool, MemoryError> {
    with_space_range(range, |memory, user_range| {
        let unmapped = memory.page_table.unmap_user_range(user_range)?;
        memory.user_pages = memory.user_pages.saturating_sub(unmapped);
        Ok(unmapped != 0)
    })
}

#[cfg(feature = "test-smp-unmap")]
pub(crate) fn unmap_user_range(range: UserRange) -> Result<bool, MemoryError> {
    unmap_space_range(SpaceRange {
        root: resolve_root(range.root)?,
        span: range.span,
    })
}

pub(crate) fn user_alias() -> Result<UserAlias, MemoryError> {
    let memory = MEMORY.lock();
    Ok(memory
        .as_ref()
        .ok_or(MemoryError::NotInitialized)?
        .page_table
        .user_alias())
}

/// The page mapped at `address`, present or absent (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn user_leaf(address: UserAddress) -> Option<UserLeaf> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    if address.root != memory.page_table.kernel_root() && !memory.is_space(address.root) {
        return None;
    }
    memory.page_table.user_leaf(address)
}

/// Effective user access to the page containing `virt` in `root` (test
/// kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn user_access(root: u64, virt: u64) -> Option<UserAccess> {
    user_leaf(UserAddress { root, virt }).map(|leaf| leaf.access)
}

pub(crate) fn read_user_walk(
    walk: &UserWalk<'_>,
    mut address: u64,
    mut destination: &mut [u8],
) -> Option<()> {
    while !destination.is_empty() {
        let count = left_in_page(address).min(destination.len());
        let (now, rest) = core::mem::take(&mut destination).split_at_mut_checked(count)?;
        walk.read_user_page(address, now)?;
        address = address.checked_add(u64::try_from(count).ok()?)?;
        destination = rest;
    }
    Some(())
}

#[cfg(feature = "qemu-test")]
pub(crate) fn read_user_in(from: SpaceAddress, destination: &mut [u8]) -> Option<()> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.spaces.get(from.root)?;
    read_user_walk(
        &memory.page_table.user_walk(from.root.root()),
        from.virt,
        destination,
    )
}

/// Copies the user memory at `from`, in a live address space (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn read_user(from: UserAddress, destination: &mut [u8]) -> Option<()> {
    read_user_in(
        SpaceAddress {
            root: resolve_root(from.root).ok()?,
            virt: from.virt,
        },
        destination,
    )
}

pub(crate) fn write_user_walk(
    walk: &UserWalk<'_>,
    mut address: u64,
    mut source: &[u8],
) -> Option<()> {
    while !source.is_empty() {
        let count = left_in_page(address).min(source.len());
        let (now, rest) = source.split_at_checked(count)?;
        walk.write_user_page(address, now)?;
        address = address.checked_add(u64::try_from(count).ok()?)?;
        source = rest;
    }
    Some(())
}

pub(crate) fn write_user_in(to: SpaceAddress, source: &[u8]) -> Option<()> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.spaces.get(to.root)?;
    write_user_walk(
        &memory.page_table.user_walk(to.root.root()),
        to.virt,
        source,
    )
}

/// Copies `source` to the user memory at `to`, in a live address space (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn write_user(to: UserAddress, source: &[u8]) -> Option<()> {
    write_user_in(
        SpaceAddress {
            root: resolve_root(to.root).ok()?,
            virt: to.virt,
        },
        source,
    )
}

/// Bytes from `virt` to the end of its page.
const fn left_in_page(virt: u64) -> usize {
    FRAME_BYTES - to_usize(virt & (FRAME_SIZE - 1))
}

/// Applies `change` to the user page at `address`, in a live address space
/// (the copy and mapping tests).
#[cfg(feature = "user-page-hooks")]
pub(crate) fn change_user_page(address: UserAddress, change: PageChange) -> Option<()> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    memory.is_space(address.root).then_some(())?;

    memory.page_table.change_user_page(address, change)
}

/// Gives `work` the page tables and the frames in one hold (the case `smp-unmap`).
#[cfg(feature = "test-smp-unmap")]
pub(crate) fn with_page_tables<R>(
    work: impl FnOnce(&mut KernelPageTable, &mut FrameAllocator) -> R,
) -> Option<R> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    Some(work(&mut memory.page_table, &mut memory.frames))
}

/// Whether the user page at `address`, in a live address space, is marked as
/// modified (the copy tests).
#[cfg(any(feature = "test-smp-unmap", feature = "test-user-copy"))]
pub(crate) fn user_page_modified(address: UserAddress) -> Option<bool> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(address.root).then_some(())?;
    memory.page_table.user_page_modified(address)
}
