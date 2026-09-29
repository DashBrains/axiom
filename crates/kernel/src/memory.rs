//! Physical memory, kernel paging, and the kernel heap.
//!
//! The frame-ownership, mapping-lifetime, and initialization invariants that
//! this module maintains are documented in `docs/invariants.md`.

pub mod frame;
pub mod heap;

use bootloader_api::BootInfo;
use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use spin::Mutex;

use crate::arch::paging::{KernelPageTable, MapError};
pub use frame::{Frame, FrameAllocator};

/// Errors reported across the memory subsystem boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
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
}

/// Maps memory errors onto the shared ABI error set.
impl From<MemoryError> for abi::AxiomError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::AlreadyInitialized | MemoryError::NotInitialized => Self::Busy,
            MemoryError::MissingPhysicalMemoryMapping => Self::InvalidArgument,
            MemoryError::OutOfFrames => Self::OutOfMemory,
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
            | MapError::HugePage => Self::InvalidArgument,
        }
    }
}

impl From<MapError> for MemoryError {
    fn from(error: MapError) -> Self {
        match error {
            MapError::OutOfFrames => Self::OutOfFrames,
            other => Self::Map(other),
        }
    }
}

/// Snapshot of memory statistics (the data source for the future `mem`
/// shell command).
#[derive(Debug, Clone, Copy)]
pub struct MemoryStats {
    /// Regions in the bootloader memory map.
    pub regions: usize,
    /// Bytes in `Usable` regions.
    pub usable_bytes: u64,
    /// Whole frames in `Usable` regions, excluding physical frame 0.
    pub usable_frames: u64,
    /// Frames handed out so far (heap backing and page tables included).
    pub allocated_frames: u64,
    /// Heap capacity in bytes.
    pub heap_size: usize,
    /// Heap bytes currently allocated.
    pub heap_used: usize,
}

impl core::fmt::Display for MemoryStats {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{} KiB usable in {} regions, {}/{} frames allocated, heap {}/{} KiB used",
            self.usable_bytes / 1024,
            self.regions,
            self.allocated_frames,
            self.usable_frames,
            self.heap_used / 1024,
            self.heap_size / 1024
        )
    }
}

struct Memory {
    regions: &'static [MemoryRegion],
    frames: FrameAllocator,
    page_table: KernelPageTable,
}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// Builds the frame allocator from the boot memory map, takes over the
/// active page table, and maps and initializes the heap. Runs once, before
/// any heap allocation.
pub fn init(boot_info: &'static BootInfo) -> Result<(), MemoryError> {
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
    });
    Ok(())
}

/// Current memory statistics.
pub fn stats() -> Result<MemoryStats, MemoryError> {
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
        heap_size,
        heap_used,
    })
}

/// Hands out one unused physical frame.
#[allow(
    dead_code,
    reason = "memory API; only the test-memory case uses it so far"
)]
pub fn allocate_frame() -> Result<Frame, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    memory.frames.allocate().ok_or(MemoryError::OutOfFrames)
}

/// Translates a kernel virtual address to its physical address.
#[allow(
    dead_code,
    reason = "memory API; only the test-memory case uses it so far"
)]
pub fn translate(virt: u64) -> Option<u64> {
    MEMORY.lock().as_ref()?.page_table.translate(virt)
}

/// The bootloader memory map.
#[allow(
    dead_code,
    reason = "memory API; only the test-memory case uses it so far"
)]
pub fn regions() -> Result<&'static [MemoryRegion], MemoryError> {
    let memory = MEMORY.lock();
    Ok(memory.as_ref().ok_or(MemoryError::NotInitialized)?.regions)
}
