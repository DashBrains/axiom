//! Kernel paging on top of the bootloader's page tables, plus per-process
//! address spaces.
//!
//! The bootloader maps all physical memory at a fixed offset, and page tables
//! are reached through that mapping. The kernel's own hierarchy (the boot
//! CR3) holds only kernel mappings. Those are add-only (the heap, the ring-0
//! stack pool), and the bootloader's are never changed.
//!
//! Each address space has its own level-4 table. Its kernel half (entries
//! 256–511) is a copy of the kernel's entries, which point at the same
//! lower-level tables. Its user half holds only the user window. Once the
//! first address space exists, the kernel half is frozen: new kernel
//! mappings may only go under level-4 entries that already exist, so every
//! address space keeps seeing every kernel mapping (invariant P6).

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::{
    FrameAllocator as TableFrameSource, Mapper, OffsetPageTable, Page, PageSize, PageTable,
    PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use abi::user;

use crate::memory::frame::FRAME_BYTES;
use crate::memory::{Frame, FrameAllocator};
/// First level-4 index of the kernel (upper canonical) half.
const KERNEL_HALF: usize = 256;
const ENTRIES: usize = 512;
const USER_WINDOW_INDEX: u16 = 1;

/// Base page geometry used by the frame allocator and user ABI.
pub(crate) const PAGE_SIZE: u64 = Size4KiB::SIZE;
/// Start of the managed kernel mapping window, at level-4 entry 510.
pub(crate) const KERNEL_MANAGED_START: u64 = 0xffff_ff00_0000_0000;

/// Permissions of a page mapped into the user window (invariant U2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserPage {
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
pub(crate) struct UserAccess {
    pub writable: bool,
    pub executable: bool,
}

/// A page of RAM to map into the kernel half, and the frame that backs it.
pub(crate) struct KernelPage {
    pub(crate) virt: u64,
    pub(crate) frame: Frame,
}

/// A page of device memory to map into the kernel half. `phys` is not RAM.
pub(crate) struct DevicePage {
    pub(crate) virt: u64,
    pub(crate) phys: u64,
}

/// A frame to map as a page of the user window of the address space `root`.
pub(crate) struct UserFrameMapping {
    pub(crate) root: u64,
    pub(crate) virt: u64,
    pub(crate) frame: Frame,
    pub(crate) kind: UserPage,
}

/// What destroying an address space gave back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reclaimed {
    /// User pages unmapped and freed.
    pub pages: u64,
    /// Page-table frames freed, including the level-4 table.
    pub tables: u64,
    /// Frames the allocator refused (leaked, never reused).
    pub refused: u64,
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
    LargerMapping,
    /// No frame was left for an intermediate page table.
    OutOfFrames,
    /// The page to unmap is not mapped.
    NotMapped,
    /// A new kernel-half level-4 entry was requested after address spaces
    /// started sharing the kernel half (P6).
    KernelMappingsFrozen,
    /// The address space is the active one, or the kernel's own.
    InUse,
}

fn map_to_error(error: MapToError<Size4KiB>) -> MapError {
    match error {
        MapToError::FrameAllocationFailed => MapError::OutOfFrames,
        MapToError::ParentEntryHugePage => MapError::LargerMapping,
        MapToError::PageAlreadyMapped(_) => MapError::AlreadyMapped,
    }
}

/// The kernel's page-table hierarchy and access to address spaces. At most
/// one exists.
pub(crate) struct KernelPageTable {
    mapper: OffsetPageTable<'static>,
    /// Physical address of the kernel's own level-4 table (the boot CR3).
    kernel_root: u64,
    kernel_half_frozen: bool,
}

impl KernelPageTable {
    /// # Safety
    ///
    /// All physical memory must be mapped at `physical_memory_offset`, and no
    /// other `KernelPageTable` or reference to the active level-4 table may
    /// exist.
    pub(crate) unsafe fn active(physical_memory_offset: u64) -> Result<Self, MapError> {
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
        Ok(Self {
            mapper,
            kernel_root: root.start_address().as_u64(),
            kernel_half_frozen: false,
        })
    }

    /// Physical address of the kernel's own level-4 table.
    pub(crate) fn kernel_root(&self) -> u64 {
        self.kernel_root
    }

    /// Physical address backing `virt` in the kernel's own tables, if mapped.
    #[cfg(feature = "test-memory")]
    pub(crate) fn translate(&self, virt: u64) -> Option<u64> {
        use x86_64::structures::paging::Translate;

        let virt = VirtAddr::try_new(virt).ok()?;
        self.mapper.translate_addr(virt).map(PhysAddr::as_u64)
    }

    /// Maps the 4 KiB page at `page.virt` to `page.frame` as kernel-only,
    /// writable, no-execute data. Intermediate tables come from `frames`.
    /// Refuses to replace an existing mapping, and, once the kernel half is
    /// frozen, to create a new kernel-half level-4 entry (P6).
    ///
    /// On success the mapping owns the frame; on error it goes back to
    /// `frames`, so a refused mapping never leaks it (F2).
    ///
    /// # Errors
    ///
    /// [`MapError::InvalidAddress`] if the address is not canonical and
    /// page-aligned; [`MapError::KernelMappingsFrozen`],
    /// [`MapError::AlreadyMapped`], [`MapError::LargerMapping`], or
    /// [`MapError::OutOfFrames`] as the page table refuses the mapping.
    pub(crate) fn map_data_page(
        &mut self,
        page: KernelPage,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let result = self.map_data_frame(&page, frames);
        if result.is_err() {
            free_unmapped(page.frame, frames);
        }

        // On success the mapping owns the frame; no token remains (F4).
        result
    }

    fn map_data_frame(
        &mut self,
        page: &KernelPage,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let virt = self.kernel_page(page.virt)?;
        let phys = physical_frame(&page.frame)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

        // SAFETY: the caller owns `page.frame` exclusively (see `Frame`) and
        // gives it to this mapping for the kernel's lifetime unless this
        // returns an error; `map_to` refuses to replace an existing mapping,
        // so no live page changes its backing; new intermediate tables come
        // from unused frames (see `TableFrames`).
        let flush = unsafe {
            self.mapper
                .map_to(virt, phys, flags, &mut TableFrames(frames))
        }
        .map_err(map_to_error)?;
        flush.flush();
        Ok(())
    }

    /// Maps the 4 KiB page at `page.virt` to device memory at `page.phys`:
    /// kernel-only, writable, no-execute, and uncached (PCD and PWT select
    /// UC with the default PAT). `page.phys` is not RAM: the caller checks it
    /// against the memory map, and no `Frame` token exists for it (D1).
    ///
    /// # Errors
    ///
    /// The same refusals as [`Self::map_data_page`], and
    /// [`MapError::InvalidAddress`] if `page.phys` is not a canonical
    /// physical, page-aligned address.
    pub(crate) fn map_mmio_page(
        &mut self,
        page: DevicePage,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let virt = self.kernel_page(page.virt)?;
        let phys = PhysAddr::try_new(page.phys).map_err(|_| MapError::InvalidAddress)?;
        let frame = PhysFrame::<Size4KiB>::from_start_address(phys)
            .map_err(|_| MapError::InvalidAddress)?;
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE
            | PageTableFlags::NO_CACHE
            | PageTableFlags::WRITE_THROUGH;

        // SAFETY: `phys` is device memory outside every RAM region, so the
        // mapping aliases no memory Rust code owns; `map_to` refuses to
        // replace an existing mapping; new intermediate tables come from
        // unused frames (see `TableFrames`).
        let flush = unsafe {
            self.mapper
                .map_to(virt, frame, flags, &mut TableFrames(frames))
        }
        .map_err(map_to_error)?;
        flush.flush();
        Ok(())
    }

    /// The kernel-half page at `virt`, if the address is canonical, aligned,
    /// and allowed to be mapped now.
    fn kernel_page(&self, virt: u64) -> Result<Page<Size4KiB>, MapError> {
        let virt = VirtAddr::try_new(virt).map_err(|_| MapError::InvalidAddress)?;
        self.check_kernel_half(virt)?;

        Page::from_start_address(virt).map_err(|_| MapError::InvalidAddress)
    }

    /// Refuses a kernel-half address under a level-4 entry that does not
    /// exist yet, once address spaces share the kernel half (P6).
    fn check_kernel_half(&self, virt: VirtAddr) -> Result<(), MapError> {
        let index = virt.p4_index();
        let creates_entry =
            usize::from(index) >= KERNEL_HALF && !self.level_4_entry_present(u16::from(index));
        if self.kernel_half_frozen && creates_entry {
            return Err(MapError::KernelMappingsFrozen);
        }
        Ok(())
    }

    /// Whether the kernel's own table leaves the user window unused (U1).
    pub(crate) fn user_window_unmapped(&self) -> bool {
        !self.level_4_entry_present(USER_WINDOW_INDEX)
    }

    /// Whether level-4 entry `index` of the kernel's own table is present.
    fn level_4_entry_present(&self, index: u16) -> bool {
        self.mapper
            .level_4_table()
            .iter()
            .nth(usize::from(index))
            .is_some_and(|entry| entry.flags().contains(PageTableFlags::PRESENT))
    }

    /// Runs `fill` on the contents of `frame` through the physical-memory
    /// alias, before the frame is mapped anywhere (invariant U3).
    pub(crate) fn fill_frame(&mut self, frame: &Frame, fill: impl FnOnce(&mut [u8; FRAME_BYTES])) {
        let alias = self.mapper.phys_offset() + frame.start_address();
        // SAFETY: the physical alias maps all RAM, so `alias` is the frame's
        // 4 KiB. The caller holds the frame's token and has not mapped it yet,
        // so no other reference to this memory exists; `&mut self` also
        // prevents concurrent page-table changes while the borrow lives.
        let bytes = unsafe { &mut *alias.as_mut_ptr::<[u8; FRAME_BYTES]>() };
        fill(bytes);
    }

    /// Creates an address space: a fresh level-4 table whose kernel half
    /// copies the kernel's entries and whose user half is empty. Freezes the
    /// kernel half (P6). Returns the table's physical address.
    pub(crate) fn create_address_space(
        &mut self,
        frames: &mut FrameAllocator,
    ) -> Result<u64, MapError> {
        let frame = frames.allocate().ok_or(MapError::OutOfFrames)?;
        let root = frame.start_address();
        let offset = self.mapper.phys_offset();

        // SAFETY: the frame was just handed out, so its token is the only
        // reference to it; the physical alias maps it at `offset + root`, and
        // it is distinct from the kernel's level-4 table read below.
        let table = unsafe { &mut *(offset + root).as_mut_ptr::<PageTable>() };
        table.zero();

        let kernel = self.mapper.level_4_table();
        for (target, source) in table.iter_mut().zip(kernel.iter()).skip(KERNEL_HALF) {
            *target = source.clone();
        }
        self.kernel_half_frozen = true;

        // The frame now belongs to the address space (its token goes out of
        // scope here); `destroy_address_space` reclaims it.
        Ok(root)
    }

    /// Maps `mapping.frame` at `mapping.virt` in the user window of the
    /// address space `mapping.root` with `mapping.kind` permissions (U1, U2).
    /// Parent tables get `USER_ACCESSIBLE`. Refuses addresses outside the
    /// window and pages that are already mapped.
    ///
    /// On success the mapping owns the frame; on error it goes back to
    /// `frames`, so a refused mapping never leaks it (F2).
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] for the kernel's own table;
    /// [`MapError::InvalidAddress`] outside the user window or for an
    /// unaligned page; [`MapError::AlreadyMapped`], [`MapError::LargerMapping`],
    /// or [`MapError::OutOfFrames`] as the page table refuses the mapping.
    pub(crate) fn map_user_page(
        &mut self,
        mapping: UserFrameMapping,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let result = self.map_user_frame(&mapping, frames);
        if result.is_err() {
            free_unmapped(mapping.frame, frames);
        }

        // On success the mapping owns the frame; no token remains (F4).
        result
    }

    fn map_user_frame(
        &mut self,
        mapping: &UserFrameMapping,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let UserFrameMapping {
            root, virt, kind, ..
        } = *mapping;
        if root == self.kernel_root {
            return Err(MapError::InUse);
        }
        if !user::is_page(virt) {
            return Err(MapError::InvalidAddress);
        }

        let page = Page::<Size4KiB>::from_start_address(VirtAddr::new(virt))
            .map_err(|_| MapError::InvalidAddress)?;
        let phys = physical_frame(&mapping.frame)?;
        let base = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        let flags = match kind {
            UserPage::Code => base,
            UserPage::Data => base | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE,
            UserPage::ReadOnly => base | PageTableFlags::NO_EXECUTE,
        };
        let parent_flags = base | PageTableFlags::WRITABLE;
        let offset = self.mapper.phys_offset();

        // SAFETY: `root` is an address-space level-4 table (the caller only
        // passes roots from `create_address_space`), reached through the
        // physical alias. `&mut self` excludes any other page-table access,
        // and a user-window address only walks that table's entry 1 subtree,
        // never the shared kernel half.
        let table = unsafe { &mut *(offset + root).as_mut_ptr::<PageTable>() };
        // SAFETY: as above; the alias maps every table at `offset + phys`.
        let mut mapper = unsafe { OffsetPageTable::new(table, offset) };
        // SAFETY: the window is only ever mapped in address spaces (U1), and
        // `map_to_with_table_flags` refuses to replace an existing mapping.
        // The caller owns the frame exclusively and has initialized it (U3);
        // intermediate tables come from unused frames.
        let flush = unsafe {
            mapper.map_to_with_table_flags(
                page,
                phys,
                flags,
                parent_flags,
                &mut TableFrames(frames),
            )
        }
        .map_err(map_to_error)?;
        // If `root` is not active, this invalidation is harmless; its TLB
        // entries were dropped when CR3 last switched away from it.
        flush.flush();
        Ok(())
    }

    /// Effective user access to the page containing `virt` in the address
    /// space `root`. `None` unless every level of the walk is present and
    /// user-accessible and the leaf is a 4 KiB page (U6).
    pub(crate) fn user_access(&self, root: u64, virt: u64) -> Option<UserAccess> {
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
        let mut table_phys = root;

        for (level, index) in indices.into_iter().enumerate() {
            // SAFETY: `table_phys` is `root` or a present, non-huge entry's
            // next-level table, which the physical alias maps; the shared
            // borrow of `self` keeps the tables from changing meanwhile.
            let table = unsafe { &*(offset + table_phys).as_ptr::<PageTable>() };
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
            table_phys = entry.addr().as_u64();
        }
        None
    }

    /// Physical frame backing the user page at `virt` in `root`, if mapped
    /// user-accessible (test kernels: shows address spaces don't share
    /// user frames).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_frame(&self, root: u64, virt: u64) -> Option<u64> {
        self.user_access(root, virt)?;
        let offset = self.mapper.phys_offset();
        let virt = VirtAddr::try_new(virt).ok()?;
        let mut table_phys = root;
        for index in [
            virt.p4_index(),
            virt.p3_index(),
            virt.p2_index(),
            virt.p1_index(),
        ] {
            // SAFETY: `user_access` just proved every level present and
            // non-huge; the tables are reached through the physical alias.
            let table = unsafe { &*(offset + table_phys).as_ptr::<PageTable>() };
            table_phys = table[index].addr().as_u64();
        }
        Some(table_phys)
    }

    /// The bytes of the user page at `virt` in `root`, through the physical
    /// alias (test kernels: the syscall proxy's mailbox). `None` if the page
    /// is not mapped user-accessible.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_page_mut(&mut self, root: u64, virt: u64) -> Option<&mut [u8; FRAME_BYTES]> {
        let frame = self.user_frame(root, virt)?;
        let alias = self.mapper.phys_offset() + frame;

        // SAFETY: `frame` backs a mapped user page, and the physical alias
        // maps all RAM. The only other access is from ring 3 in the page's
        // address space, and on one CPU no user thread runs while kernel
        // code does; `&mut self` excludes concurrent page-table changes for
        // as long as the borrow lives.
        Some(unsafe { &mut *alias.as_mut_ptr::<[u8; FRAME_BYTES]>() })
    }

    /// Whether `root`'s kernel half is identical to the kernel's (P6).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn kernel_mappings_match(&self, root: u64) -> bool {
        let offset = self.mapper.phys_offset();
        // SAFETY: `root` is an address-space level-4 table reached through
        // the physical alias; the shared borrow of `self` keeps it unchanged.
        let table = unsafe { &*(offset + root).as_ptr::<PageTable>() };
        let kernel = self.mapper.level_4_table();
        table
            .iter()
            .zip(kernel.iter())
            .skip(KERNEL_HALF)
            .all(|(a, b)| a.addr() == b.addr() && a.flags() == b.flags())
    }

    /// Destroys the inactive address space `root`: frees every user page,
    /// every user-half page table, and the level-4 table (F2).
    /// The shared kernel half is never touched.
    pub(crate) fn destroy_address_space(
        &mut self,
        root: u64,
        frames: &mut FrameAllocator,
    ) -> Result<Reclaimed, MapError> {
        let (active, _) = Cr3::read();
        if root == self.kernel_root || root == active.start_address().as_u64() {
            return Err(MapError::InUse);
        }
        let mut teardown = Teardown {
            offset: self.mapper.phys_offset(),
            frames,
            reclaimed: Reclaimed::default(),
        };

        // SAFETY: `root` is an inactive address-space table (checked above;
        // switching CR3 away from it already dropped its TLB entries), reached
        // through the physical alias; `&mut self` excludes other access.
        let level_4 = unsafe { &mut *(teardown.offset + root).as_mut_ptr::<PageTable>() };
        for entry in level_4.iter_mut().take(KERNEL_HALF) {
            if entry.flags().contains(PageTableFlags::PRESENT) {
                teardown.free_subtree(entry.addr().as_u64(), 3);
                entry.set_unused();
            }
        }

        teardown.free_frame(root, FreedFrame::Table);
        Ok(teardown.reclaimed)
    }
}

/// Loads `root` into CR3 without the page-table lock (used by the scheduler
/// on every switch).
///
/// # Safety
///
/// A frame-aligned `root` must be the kernel's own table or a live address
/// space whose kernel half matches the kernel's, so the running code,
/// stack, and data stay mapped across the switch.
///
/// # Panics
///
/// If `root` is not a frame-aligned physical address. Every root comes from
/// `create_address_space` or is the kernel's own (P7), so this means the
/// scheduler's state is corrupt; carrying on would validate user pointers
/// against an address space that is not the active one.
pub(crate) unsafe fn switch_root(root: u64) {
    let frame = PhysAddr::try_new(root)
        .ok()
        .and_then(|phys| PhysFrame::from_start_address(phys).ok());
    let Some(frame) = frame else {
        panic!("switch_root: {root:#x} is not a page-table frame (P7)");
    };

    let (current, flags) = Cr3::read();
    if current != frame {
        // SAFETY: forwarded from this function's contract; writing CR3
        // flushes every non-global TLB entry.
        unsafe { Cr3::write(frame, flags) };
    }
}

/// What a freed frame was, for the count of what an address space gave back.
#[derive(Clone, Copy)]
enum FreedFrame {
    Page,
    Table,
}

/// The state of destroying one inactive address space: the physical alias,
/// the allocator the frames return to, and the running count.
struct Teardown<'a> {
    offset: VirtAddr,
    frames: &'a mut FrameAllocator,
    reclaimed: Reclaimed,
}

impl Teardown<'_> {
    /// Frees the page table at `table_phys` (level 3, 2, or 1) and everything
    /// below it: leaf frames at level 1, then the table itself.
    fn free_subtree(&mut self, table_phys: u64, level: u8) {
        // SAFETY: `table_phys` came from a present entry of an inactive,
        // exclusively accessed address space (see `destroy_address_space`).
        let table = unsafe { &mut *(self.offset + table_phys).as_mut_ptr::<PageTable>() };
        for entry in table.iter_mut().take(ENTRIES) {
            let flags = entry.flags();
            if !flags.contains(PageTableFlags::PRESENT) {
                continue;
            }

            let next = entry.addr().as_u64();
            if flags.contains(PageTableFlags::HUGE_PAGE) {
                // Never created in the user window; leave it rather than guess.
                self.reclaimed.refused += 1;
            } else if level == 1 {
                self.free_frame(next, FreedFrame::Page);
            } else {
                self.free_subtree(next, level - 1);
            }
            entry.set_unused();
        }

        self.free_frame(table_phys, FreedFrame::Table);
    }

    fn free_frame(&mut self, start: u64, kind: FreedFrame) {
        // SAFETY: the frame was handed out by the allocator for this address
        // space (a user page or one of its tables), its only mapping or parent
        // entry is being cleared, the space is inactive so no TLB entry refers
        // to it, and no other token exists for it (F4).
        let frame = unsafe { Frame::reclaim(start) };
        match (self.frames.free(frame), kind) {
            (Ok(()), FreedFrame::Page) => self.reclaimed.pages += 1,
            (Ok(()), FreedFrame::Table) => self.reclaimed.tables += 1,
            (Err(_), FreedFrame::Page | FreedFrame::Table) => self.reclaimed.refused += 1,
        }
    }
}

/// Takes back a frame whose mapping was refused. No page-table entry refers
/// to it, so it is free again (F2).
fn free_unmapped(frame: Frame, frames: &mut FrameAllocator) {
    // `free` refuses only a frame it cannot reuse, and counts it as leaked
    // (F6); the caller has nothing more to do about that.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a refused free is already counted as a leak"
    )]
    let _ = frames.free(frame);
}

fn physical_frame(frame: &Frame) -> Result<PhysFrame, MapError> {
    let phys = PhysAddr::try_new(frame.start_address()).map_err(|_| MapError::InvalidAddress)?;
    PhysFrame::from_start_address(phys).map_err(|_| MapError::InvalidAddress)
}

/// Supplies intermediate page-table frames from the kernel frame allocator.
struct TableFrames<'a>(&'a mut FrameAllocator);

// SAFETY: `FrameAllocator` hands out each frame to one owner at a time (F2),
// so every frame returned here is unused; it becomes a page table.
unsafe impl TableFrameSource<Size4KiB> for TableFrames<'_> {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let frame = self.0.allocate()?;
        PhysFrame::from_start_address(PhysAddr::try_new(frame.start_address()).ok()?).ok()
    }
}
