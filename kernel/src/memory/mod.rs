//! Physical memory, kernel paging, and the kernel heap.
//!
//! The frame-ownership, mapping-lifetime, and initialization invariants that
//! this module maintains are documented in `docs/invariants.md`.

pub(crate) mod dma;
pub(crate) mod frame;
pub(crate) mod heap;
pub(crate) mod mmio;

use bootloader_api::BootInfo;
use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use spin::Mutex;

use crate::arch::paging::{
    KernelPage, KernelPageTable, MapError, Reclaimed, UserAccess, UserFrameMapping, UserPage,
};
use frame::{FRAME_BYTES, FRAME_SIZE};
pub(crate) use frame::{Frame, FrameAllocator};

/// Start of the kernel-managed region: level-4 entry 510. The bootloader's
/// dynamic range ends just below it.
pub(crate) const KERNEL_MANAGED_START: u64 = 0xffff_ff00_0000_0000;

/// A `u64` address or size as a `usize`. The kernel targets x86_64 only,
/// where the two are the same width.
#[expect(
    clippy::cast_possible_truncation,
    reason = "usize is 64 bits wide on the only target"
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
    /// A page-table update was refused.
    Map(MapError),
    /// A device-memory range is misaligned, overflows, or overlaps RAM.
    NotDeviceMemory,
    /// The MMIO or DMA window is full.
    WindowFull,
}

/// Maps memory errors onto the shared ABI error set.
impl From<MemoryError> for abi::AxiomError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::AlreadyInitialized | MemoryError::NotInitialized => Self::Busy,
            MemoryError::MissingPhysicalMemoryMapping => Self::InvalidArgument,
            MemoryError::OutOfFrames | MemoryError::WindowFull => Self::OutOfMemory,
            MemoryError::NotDeviceMemory => Self::InvalidArgument,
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
            | MapError::HugePage
            | MapError::NotMapped
            | MapError::KernelHalfFrozen => Self::InvalidArgument,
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
            | MapError::HugePage
            | MapError::NotMapped
            | MapError::KernelHalfFrozen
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
    /// Whole frames in `Usable` regions, excluding physical frame 0.
    pub usable_frames: u64,
    /// Frames ever handed out, including reuse (only grows).
    pub allocated_frames: u64,
    /// Frames handed out and not yet freed.
    pub frames_in_use: u64,
    /// Freed frames waiting for reuse.
    pub free_listed: usize,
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

/// Most address spaces alive at once.
pub(crate) const MAX_ADDRESS_SPACES: usize = 16;

struct Memory {
    regions: &'static [MemoryRegion],
    frames: FrameAllocator,
    page_table: KernelPageTable,
    /// Roots of live address spaces; only these (and the kernel's own
    /// table) may be activated.
    spaces: [u64; MAX_ADDRESS_SPACES],
    space_count: usize,
    user_pages: u64,
    mmio_pages: u64,
    dma_pages: u64,
}

impl Memory {
    fn is_space(&self, root: u64) -> bool {
        self.spaces
            .get(..self.space_count)
            .is_some_and(|spaces| spaces.contains(&root))
    }
}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// Builds the frame allocator from the boot memory map, takes over the
/// active page table, and maps and initializes the heap. Runs once, before
/// any heap allocation.
pub(crate) fn init(boot_info: &'static BootInfo) -> Result<(), MemoryError> {
    let mut memory = MEMORY.lock();
    if memory.is_some() {
        return Err(MemoryError::AlreadyInitialized);
    }

    let offset = boot_info
        .physical_memory_offset
        .into_option()
        .ok_or(MemoryError::MissingPhysicalMemoryMapping)?;
    let regions: &'static [MemoryRegion] = &boot_info.memory_regions;

    // SAFETY: the bootloader reports the kernel image, boot info, its page
    // tables, and stacks as non-usable, so `Usable` frames are unused; MEMORY
    // is still empty under the lock, so this is the map's only allocator.
    let mut frames = unsafe { FrameAllocator::new(regions) };
    // SAFETY: BOOTLOADER_CONFIG asks the bootloader to map all physical
    // memory at `offset`; MEMORY is empty, so no other KernelPageTable exists.
    let mut page_table = unsafe { KernelPageTable::active(offset) }?;
    heap::init(&mut page_table, &mut frames)?;

    *memory = Some(Memory {
        regions,
        frames,
        page_table,
        spaces: [0; MAX_ADDRESS_SPACES],
        space_count: 0,
        user_pages: 0,
        mmio_pages: 0,
        dma_pages: 0,
    });
    Ok(())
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
        user_pages: memory.user_pages,
        address_spaces: memory.space_count,
        heap_size,
        heap_used,
        mmio_pages: memory.mmio_pages,
        dma_pages: memory.dma_pages,
    })
}

/// Hands out one unused physical frame.
#[cfg(feature = "test-memory")]
pub(crate) fn allocate_frame() -> Result<Frame, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    memory.frames.allocate().ok_or(MemoryError::OutOfFrames)
}

/// Translates a kernel virtual address to its physical address.
#[cfg(feature = "test-memory")]
pub(crate) fn translate(virt: u64) -> Option<u64> {
    MEMORY.lock().as_ref()?.page_table.translate(virt)
}

/// The bootloader memory map.
#[cfg(any(feature = "test-memory", feature = "test-block"))]
pub(crate) fn regions() -> Result<&'static [MemoryRegion], MemoryError> {
    let memory = MEMORY.lock();
    Ok(memory.as_ref().ok_or(MemoryError::NotInitialized)?.regions)
}

/// Whether level-4 entry `index` is present in the active page table.
pub(crate) fn level_4_entry_present(index: u16) -> Result<bool, MemoryError> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref().ok_or(MemoryError::NotInitialized)?;
    Ok(memory.page_table.level_4_entry_present(index))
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
pub(crate) fn create_address_space() -> Result<u64, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if memory.space_count >= MAX_ADDRESS_SPACES {
        return Err(MemoryError::OutOfFrames);
    }
    let root = memory.page_table.create_address_space(&mut memory.frames)?;

    if let Some(slot) = memory.spaces.get_mut(memory.space_count) {
        *slot = root;
        memory.space_count += 1;
    }
    Ok(root)
}

/// Destroys an inactive address space, returning every frame it used.
pub(crate) fn destroy_address_space(root: u64) -> Result<Reclaimed, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let count = memory.space_count;
    let index = memory
        .spaces
        .get(..count)
        .and_then(|spaces| spaces.iter().position(|&space| space == root))
        .ok_or(MemoryError::Map(MapError::InvalidAddress))?;

    let reclaimed = memory
        .page_table
        .destroy_address_space(root, &mut memory.frames)?;
    memory.spaces.swap(index, count - 1);
    memory.space_count -= 1;
    memory.user_pages = memory.user_pages.saturating_sub(reclaimed.pages);
    Ok(reclaimed)
}

/// Physical address of the kernel's own level-4 table.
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

/// Runs `f` on the user page at `virt` in the live address space `root`
/// (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn with_user_page(
    root: u64,
    virt: u64,
    f: impl FnOnce(&mut [u8; FRAME_BYTES]),
) -> Option<()> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut()?;
    memory.is_space(root).then_some(())?;
    memory.page_table.user_page_mut(root, virt).map(f)
}

/// Whether the live address space `root` shares the kernel's kernel half.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_half_matches(root: u64) -> bool {
    let memory = MEMORY.lock();
    memory
        .as_ref()
        .is_some_and(|memory| memory.is_space(root) && memory.page_table.kernel_half_matches(root))
}

/// Where a user page goes and how it is mapped.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UserMapping {
    /// The address space's root.
    pub root: u64,
    pub virt: u64,
    pub kind: UserPage,
}

/// Allocates a frame, zeroes it, initializes it with `fill` through the
/// physical alias, and maps it as `mapping` says (U3).
pub(crate) fn map_user_page(
    mapping: UserMapping,
    fill: impl FnOnce(&mut [u8; FRAME_BYTES]),
) -> Result<(), MemoryError> {
    let UserMapping { root, virt, kind } = mapping;
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if !memory.is_space(root) {
        return Err(MemoryError::Map(MapError::InvalidAddress));
    }

    let frame = memory.frames.allocate().ok_or(MemoryError::OutOfFrames)?;
    memory.page_table.fill_frame(&frame, |bytes| {
        bytes.fill(0);
        fill(bytes);
    });
    let mapping = UserFrameMapping {
        root,
        virt,
        frame,
        kind,
    };
    memory
        .page_table
        .map_user_page(mapping, &mut memory.frames)?;

    memory.user_pages += 1;
    Ok(())
}

/// Effective user access to the page containing `virt` in the address
/// space (or kernel table) `root`.
pub(crate) fn user_access(root: u64, virt: u64) -> Option<UserAccess> {
    let memory = MEMORY.lock();
    let memory = memory.as_ref()?;
    if root != memory.page_table.kernel_root() && !memory.is_space(root) {
        return None;
    }
    memory.page_table.user_access(root, virt)
}
