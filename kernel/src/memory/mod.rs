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

use core::ops::Range;

#[cfg(feature = "user-page-hooks")]
use crate::arch::paging::PageChange;
#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
use crate::arch::paging::{
    KernelPage, KernelPageTable, MapError, Reclaimed, Teardown, UserAddress, UserLeaf, UserMapping,
    UserPage, UserRange, UserSource,
};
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

/// Most address spaces alive at once, a limit of its own until jobs remove it.
/// It can be reached with most kernel objects still free. An ended process gives
/// its address space back before it is settled, so it does not count here after that.
pub(crate) const MAX_ADDRESS_SPACES: usize = 32;

struct SpaceTables {
    root: u64,
    /// Immutable bounds supplied by the address-space owner when it creates the root.
    limits: mapping_table::Span,
    tables: u64,
}

pub(crate) const SPACE_RECORD_BYTES: usize = size_of::<Option<SpaceTables>>();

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
    spaces: [Option<SpaceTables>; MAX_ADDRESS_SPACES],
    user_pages: u64,
    mmio_pages: u64,
    dma_pages: u64,
}

impl Memory {
    fn space(&self, root: u64) -> Option<&SpaceTables> {
        self.spaces
            .iter()
            .flatten()
            .find(|space| space.root == root)
    }

    fn is_space(&self, root: u64) -> bool {
        self.space(root).is_some()
    }

    fn allows_user_range(&self, range: UserRange) -> bool {
        self.space(range.root)
            .is_some_and(|space| space.limits.contains(range.span))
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

    *memory = Some(Memory {
        regions,
        physical_memory_offset: offset,
        framebuffer,
        frames,
        cpu_start,
        page_table,
        heap,
        spaces: [const { None }; MAX_ADDRESS_SPACES],
        user_pages: 0,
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
        object_frames: memory.frames.object_frames(),
        user_pages: memory.user_pages,
        address_spaces: memory.spaces.iter().flatten().count(),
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
    feature = "test-limits",
    feature = "test-mem-negative",
    feature = "test-msg-negative"
))]
pub(crate) struct FixedHeap;

#[cfg(any(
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
pub(crate) fn take_every_frame() -> alloc::vec::Vec<Frame> {
    let mut taken = alloc::vec::Vec::new();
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
pub(crate) fn give_back(taken: alloc::vec::Vec<Frame>) {
    for frame in taken {
        let mut memory = MEMORY.lock();
        let freed = memory.as_mut().map(|memory| memory.frames.free(frame));
        assert_eq!(freed, Some(Ok(())), "a taken frame is accepted back");
    }
}

/// Translates a kernel virtual address to its physical address.
#[cfg(any(feature = "test-memory", feature = "test-cpu-start"))]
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
/// A failure part-way leaves the pages mapped so far in place: kernel
/// mappings are never removed (P3). The frame being mapped when it fails
/// goes back to the allocator.
pub(crate) fn map_kernel_stack(base: u64, pages: u64) -> Result<u64, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;

    for page in 1..=pages {
        let frame = memory.frames.allocate().ok_or(MemoryError::OutOfFrames)?;
        let virt = base + page * FRAME_SIZE;
        memory
            .page_table
            .map_data_page(KernelPage { virt, frame }, &mut memory.frames)?;
    }

    Ok(base + (pages + 1) * FRAME_SIZE)
}

/// Creates an address space and returns its root.
pub(crate) fn create_address_space(limits: mapping_table::Span) -> Result<u64, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if !arch::paging::USER_LIMITS.contains(limits) {
        return Err(MapError::InvalidAddress.into());
    }
    let slot = memory
        .spaces
        .iter_mut()
        .find(|slot| slot.is_none())
        .ok_or(MemoryError::OutOfFrames)?;
    let root = memory.page_table.create_address_space(&mut memory.frames)?;

    *slot = Some(SpaceTables {
        root,
        limits,
        tables: 1,
    });
    Ok(root)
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
    reclaim_address_space(forget_address_space(root)?, |_| {})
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
pub(crate) fn forget_address_space(root: u64) -> Result<Teardown, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let slot = memory
        .spaces
        .iter_mut()
        .find(|slot| slot.as_ref().is_some_and(|space| space.root == root))
        .ok_or(MemoryError::Map(MapError::InvalidAddress))?;

    memory.page_table.check_unused(root)?;
    let space = slot
        .take()
        .unwrap_or_else(|| panic!("the root remains live until it is detached (P7)"));
    Ok(Teardown::new(root, space.tables))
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
    (draft_frames, draft_promised): (u64, u64),
) -> (usize, u64) {
    use crate::process::usermode::{KERNEL_STACK_BYTES, KERNEL_STACK_SLOTS};
    use cpu_state::MAX_CPUS;

    let memory = MEMORY.lock();
    let memory = memory
        .as_ref()
        .unwrap_or_else(|| panic!("recount requires initialized memory"));
    let mut roots = 0;
    let mut tables = 0;
    for space in memory.spaces.iter().flatten() {
        let walked = memory.page_table.walk_user_tables(space.root);
        assert_eq!(
            walked, space.tables,
            "the root registry differs from its page tables"
        );
        roots += 1;
        tables += walked;
    }

    let promised = memory.frames.promised_frames();
    assert_eq!(
        promised, draft_promised,
        "promised frames differ from drafts"
    );
    let allocated_to_pages = memory.frames.object_frames() - promised;
    assert_eq!(
        page_frames + draft_frames,
        allocated_to_pages,
        "page objects differ from supplied frames"
    );
    let heap = memory.heap.recount(&memory.page_table);
    let stacks = (KERNEL_STACK_SLOTS + MAX_CPUS - 1) * KERNEL_STACK_BYTES / FRAME_BYTES;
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
#[cfg(any(feature = "test-mem-negative", feature = "test-jobs-root"))]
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
fn with_user_range<R>(
    range: UserRange,
    f: impl FnOnce(&mut Memory) -> Result<R, MapError>,
) -> Result<R, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if !memory.allows_user_range(range) {
        return Err(MemoryError::Map(MapError::InvalidAddress));
    }
    Ok(f(memory)?)
}

/// Checks the table and frame budget before `mark` can change the range
/// table. If `mark` succeeds, installs every table under the same memory lock.
pub(crate) fn prepare_user_range<E: From<MemoryError>>(
    range: UserRange,
    mark: impl FnOnce(u64, &mut heap::Provision<'_>) -> Result<(), E>,
) -> Result<(), E> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let space = memory
        .spaces
        .iter_mut()
        .flatten()
        .find(|space| space.root == range.root && space.limits.contains(range.span))
        .ok_or(MemoryError::Map(MapError::InvalidAddress))?;

    let spare = (arch::paging::MAX_USER_TABLES - space.tables).min(memory.frames.grantable());
    let needed = memory
        .page_table
        .needed_user_tables(range, spare)
        .map_err(MemoryError::from)?;
    // A range record can need heap space in this hold. Provisioning keeps
    // FRAME_RESERVE intact, which covers all possible pending table frames.
    mark(needed, &mut |bytes, allocate| {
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
    })?;

    let added = memory
        .page_table
        .install_user_tables(range, &mut memory.frames);
    assert_eq!(
        added, needed,
        "the prepared page tables must match the budget (G4)"
    );
    space.tables += added;
    Ok(())
}

/// Maps pages that [`prepare_user_range`] prepared. A memory object owns the
/// frames, and it outlives the mapping (F2). Registers of a device count as user
/// pages too.
pub(crate) fn map_user_range(mapping: UserMapping<'_>) -> Result<(), MemoryError> {
    with_user_range(mapping.range, |memory| {
        synchronize(&mapping);
        memory.page_table.map_user_range(mapping)?;
        memory.user_pages += mapping.range.span.length() / FRAME_SIZE;
        Ok(())
    })
}

/// Takes the access away that pages of `kind` do not have. Returns whether
/// an entry changed. The caller confirms the pass before releasing its mark.
pub(crate) fn take_user_access(range: UserRange, kind: UserPage) -> Result<bool, MemoryError> {
    with_user_range(range, |memory| {
        memory.page_table.take_user_access(range, kind)
    })
}

/// Gives mapped pages the access of `mapping.kind`, which allows all that they
/// allow now. They show `mapping.source` before and after.
pub(crate) fn give_user_access(mapping: UserMapping<'_>) -> Result<(), MemoryError> {
    with_user_range(mapping.range, |memory| {
        synchronize(&mapping);
        memory
            .page_table
            .give_user_access(mapping.range, mapping.kind)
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
pub(crate) fn unmap_user_range(range: UserRange) -> Result<bool, MemoryError> {
    with_user_range(range, |memory| {
        let unmapped = memory.page_table.unmap_user_range(range)?;
        memory.user_pages = memory.user_pages.saturating_sub(unmapped);
        Ok(unmapped != 0)
    })
}

/// The page mapped at `address`, present or absent. The root is a live address
/// space or the kernel's own table.
pub(crate) fn user_leaf(address: UserAddress) -> Option<UserLeaf> {
    #[cfg(feature = "test-delegate-end")]
    crate::tests::delegate_end::observe_user_leaf(address);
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

/// Copies the user memory at `from`, in a live address space, into
/// `destination`, through the physical alias (U7). `None` if a page of the
/// range is unmapped or absent, or shows registers.
pub(crate) fn read_user(mut from: UserAddress, mut destination: &mut [u8]) -> Option<()> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(from.root).then_some(())?;

    while !destination.is_empty() {
        let count = left_in_page(from.virt).min(destination.len());
        let (now, rest) = core::mem::take(&mut destination).split_at_mut_checked(count)?;
        memory.page_table.read_user_page(from, now)?;
        from.virt = from.virt.checked_add(u64::try_from(count).ok()?)?;
        destination = rest;
    }
    Some(())
}

/// Loads the word at `from`, in a live address space, in one atomic access through
/// the physical alias (U7). `None` if its page is unmapped or absent or shows
/// registers, or if the address is no multiple of 4.
pub(crate) fn load_user_word(from: UserAddress) -> Option<u32> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    memory.is_space(from.root).then_some(())?;

    memory.page_table.load_user_word(from)
}

/// Copies `source` to the user memory at `to`, in a live address space,
/// through the physical alias, and marks each page as modified (U7). `None` if
/// a page of the range is unmapped, absent, or read-only, or shows registers.
pub(crate) fn write_user(mut to: UserAddress, mut source: &[u8]) -> Option<()> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    memory.is_space(to.root).then_some(())?;

    while !source.is_empty() {
        let count = left_in_page(to.virt).min(source.len());
        let (now, rest) = source.split_at_checked(count)?;
        memory.page_table.write_user_page(to, now)?;
        to.virt = to.virt.checked_add(u64::try_from(count).ok()?)?;
        source = rest;
    }
    Some(())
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
