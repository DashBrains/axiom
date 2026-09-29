//! Kernel paging on top of the bootloader's page tables.
//!
//! The bootloader maps all physical memory at a fixed offset, and page tables
//! are reached through that mapping. Kernel mappings are add-only (the heap,
//! the ring-0 entry stack), and the bootloader's are never changed. The only
//! mappings ever removed are user pages, inside the user window (ADR 0009).

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::mapper::{MapToError, UnmapError};
use x86_64::structures::paging::{
    FrameAllocator as TableFrameSource, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags,
    PhysFrame, Size4KiB, Translate,
};
use x86_64::{PhysAddr, VirtAddr};

use abi::user;

use crate::memory::{Frame, FrameAllocator};

const PAGE_SIZE: usize = 4096;

/// Permissions of a page mapped into the user window (invariant U2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserPage {
    /// Read and execute; never writable.
    Code,
    /// Read and write; never executable.
    Data,
    /// Read only; never writable or executable.
    ReadOnly,
}

/// Effective access to a user page: the permissions granted at all four
/// levels of the page-table walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserAccess {
    pub writable: bool,
    pub executable: bool,
}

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
    /// The page to unmap is not mapped.
    NotMapped,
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

impl KernelPageTable {
    /// Whether level-4 entry `index` is present.
    pub fn level_4_entry_present(&self, index: u16) -> bool {
        self.mapper.level_4_table()[usize::from(index)]
            .flags()
            .contains(PageTableFlags::PRESENT)
    }

    /// Runs `fill` on the contents of `frame` through the physical-memory
    /// alias, before the frame is mapped anywhere (invariant U3).
    pub fn fill_frame(&mut self, frame: &Frame, fill: impl FnOnce(&mut [u8; PAGE_SIZE])) {
        let alias = self.mapper.phys_offset() + frame.start_address();
        // SAFETY: the physical alias maps all RAM, so `alias` is the frame's
        // 4 KiB. The caller holds the frame's token and has not mapped it yet,
        // so no other reference to this memory exists; `&mut self` also
        // prevents concurrent page-table changes while the borrow lives.
        let bytes = unsafe { &mut *alias.as_mut_ptr::<[u8; PAGE_SIZE]>() };
        fill(bytes);
    }

    /// Maps `frame` at `virt` in the user window with `kind` permissions
    /// (invariants U1, U2). Parent tables get `USER_ACCESSIBLE`, so the leaf's
    /// flags alone decide access. Refuses addresses outside the window and
    /// pages that are already mapped.
    pub fn map_user_page(
        &mut self,
        virt: u64,
        frame: Frame,
        kind: UserPage,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        if !user::is_page(virt) {
            return Err(MapError::InvalidAddress);
        }
        let page = Page::<Size4KiB>::from_start_address(VirtAddr::new(virt))
            .map_err(|_| MapError::InvalidAddress)?;
        let phys =
            PhysAddr::try_new(frame.start_address()).map_err(|_| MapError::InvalidAddress)?;
        let phys = PhysFrame::from_start_address(phys).map_err(|_| MapError::InvalidAddress)?;
        let base = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        let flags = match kind {
            UserPage::Code => base,
            UserPage::Data => base | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE,
            UserPage::ReadOnly => base | PageTableFlags::NO_EXECUTE,
        };
        let parent_flags = base | PageTableFlags::WRITABLE;
        // SAFETY: `virt` is in the user window, which no kernel mapping uses
        // (U1), and `map_to_with_table_flags` refuses to replace an existing
        // mapping. `frame` is exclusively owned and has been initialized by the
        // caller (U3); intermediate tables come from unused frames.
        let flush = unsafe {
            self.mapper.map_to_with_table_flags(
                page,
                phys,
                flags,
                parent_flags,
                &mut TableFrames(frames),
            )
        }
        .map_err(|error| match error {
            MapToError::FrameAllocationFailed => MapError::OutOfFrames,
            MapToError::ParentEntryHugePage => MapError::HugePage,
            MapToError::PageAlreadyMapped(_) => MapError::AlreadyMapped,
        })?;
        flush.flush();
        Ok(())
    }

    /// Unmaps a user page. Its frame is not returned to the allocator (frames
    /// are never reused before M9), so it cannot become aliased.
    pub fn unmap_user_page(&mut self, virt: u64) -> Result<(), MapError> {
        if !user::is_page(virt) {
            return Err(MapError::InvalidAddress);
        }
        let page = Page::<Size4KiB>::from_start_address(VirtAddr::new(virt))
            .map_err(|_| MapError::InvalidAddress)?;
        let (_frame, flush) = self.mapper.unmap(page).map_err(|error| match error {
            UnmapError::PageNotMapped => MapError::NotMapped,
            UnmapError::ParentEntryHugePage => MapError::HugePage,
            UnmapError::InvalidFrameAddress(_) => MapError::InvalidAddress,
        })?;
        flush.flush();
        Ok(())
    }

    /// Effective user access to the page containing `virt`: `None` unless
    /// every level of the walk is present and user-accessible and the leaf is
    /// a 4 KiB page (invariant U6).
    pub fn user_access(&self, virt: u64) -> Option<UserAccess> {
        let virt = VirtAddr::try_new(virt).ok()?;
        let offset = self.mapper.phys_offset();
        let indices = [
            virt.p4_index(),
            virt.p3_index(),
            virt.p2_index(),
            virt.p1_index(),
        ];
        let required = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        let mut access = UserAccess {
            writable: true,
            executable: true,
        };
        let mut table: &PageTable = self.mapper.level_4_table();
        for (level, index) in indices.into_iter().enumerate() {
            let entry = &table[index];
            let flags = entry.flags();
            if !flags.contains(required) || flags.contains(PageTableFlags::HUGE_PAGE) {
                return None;
            }
            access.writable &= flags.contains(PageTableFlags::WRITABLE);
            access.executable &= !flags.contains(PageTableFlags::NO_EXECUTE);
            if level == indices.len() - 1 {
                return Some(access);
            }
            let next = offset + entry.addr().as_u64();
            // SAFETY: a present, non-huge entry above level 1 points at a page
            // table, which the physical alias maps at `offset + phys`; the
            // shared borrow of `self` keeps the tables from changing meanwhile.
            table = unsafe { &*next.as_ptr::<PageTable>() };
        }
        None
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
