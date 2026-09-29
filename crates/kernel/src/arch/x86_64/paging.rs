//! Kernel paging on top of the bootloader's page tables.
//!
//! The bootloader maps all physical memory at a fixed offset, and page tables
//! are reached through that mapping. The kernel only adds mappings (so far,
//! the heap); it never changes or removes the bootloader's.

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::{
    FrameAllocator as TableFrameSource, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags,
    PhysFrame, Size4KiB, Translate,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::memory::{Frame, FrameAllocator};

/// Reasons a page-table update is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// The physical-memory offset is not a canonical virtual address.
    InvalidOffset,
    /// The address is not canonical or not page-aligned.
    InvalidAddress,
    /// The page is already mapped; existing mappings are never replaced.
    AlreadyMapped,
    /// A huge page already covers the address.
    HugePage,
    /// No frame was left for an intermediate page table.
    OutOfFrames,
}

/// The active page-table hierarchy. At most one exists.
pub struct KernelPageTable {
    mapper: OffsetPageTable<'static>,
}

impl KernelPageTable {
    /// # Safety
    ///
    /// All physical memory must be mapped at `physical_memory_offset`, and no
    /// other `KernelPageTable` or reference to the active level-4 table may
    /// exist.
    pub unsafe fn active(physical_memory_offset: u64) -> Result<Self, MapError> {
        let offset =
            VirtAddr::try_new(physical_memory_offset).map_err(|_| MapError::InvalidOffset)?;
        let (root, _) = Cr3::read();
        let root_virt = offset + root.start_address().as_u64();
        // SAFETY: physical memory is mapped at `offset` (caller contract), so
        // `root_virt` is the active level-4 table, and the caller guarantees
        // no other reference to it exists.
        let root_table: &'static mut PageTable = unsafe { &mut *root_virt.as_mut_ptr() };
        // SAFETY: every page-table frame is reachable at `offset + phys`
        // through the same complete physical-memory mapping.
        let mapper = unsafe { OffsetPageTable::new(root_table, offset) };
        Ok(Self { mapper })
    }

    /// Physical address backing `virt`, if mapped.
    pub fn translate(&self, virt: u64) -> Option<u64> {
        let virt = VirtAddr::try_new(virt).ok()?;
        self.mapper.translate_addr(virt).map(PhysAddr::as_u64)
    }

    /// Maps the 4 KiB page at `virt` to `frame` as kernel-only, writable,
    /// no-execute data. Intermediate tables come from `frames`. Refuses to
    /// replace an existing mapping.
    pub fn map_data_page(
        &mut self,
        virt: u64,
        frame: Frame,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let virt = VirtAddr::try_new(virt).map_err(|_| MapError::InvalidAddress)?;
        let page =
            Page::<Size4KiB>::from_start_address(virt).map_err(|_| MapError::InvalidAddress)?;
        let phys =
            PhysAddr::try_new(frame.start_address()).map_err(|_| MapError::InvalidAddress)?;
        let phys = PhysFrame::from_start_address(phys).map_err(|_| MapError::InvalidAddress)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        // SAFETY: `frame` is exclusively owned (see `Frame`) and passes to
        // this mapping for the kernel's lifetime; `map_to` refuses to replace
        // an existing mapping, so no live page changes its backing; new
        // intermediate tables come from unused frames (see `TableFrames`).
        let flush = unsafe {
            self.mapper
                .map_to(page, phys, flags, &mut TableFrames(frames))
        }
        .map_err(|error| match error {
            MapToError::FrameAllocationFailed => MapError::OutOfFrames,
            MapToError::ParentEntryHugePage => MapError::HugePage,
            MapToError::PageAlreadyMapped(_) => MapError::AlreadyMapped,
        })?;
        flush.flush();
        Ok(())
    }
}

/// Supplies intermediate page-table frames from the kernel frame allocator.
struct TableFrames<'a>(&'a mut FrameAllocator);

// SAFETY: `FrameAllocator` hands out each usable frame at most once, so every
// frame returned here is unused; it becomes a page table permanently.
unsafe impl TableFrameSource<Size4KiB> for TableFrames<'_> {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let frame = self.0.allocate()?;
        PhysFrame::from_start_address(PhysAddr::try_new(frame.start_address()).ok()?).ok()
    }
}
