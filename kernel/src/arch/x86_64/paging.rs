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

use core::arch::x86_64::__cpuid;
use core::sync::atomic::{AtomicU32, Ordering};

use x86_64::registers::control::Cr3;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::page_table::PageTableEntry;
use x86_64::structures::paging::{
    FrameAllocator as TableFrameSource, Mapper, OffsetPageTable, Page, PageSize, PageTable,
    PageTableFlags, PageTableIndex, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use abi::user;
use mapping_table::Span;

use crate::memory::frame::FRAME_BYTES;
use crate::memory::{Frame, FrameAllocator, to_usize};

/// First level-4 index of the kernel (upper canonical) half.
const KERNEL_HALF: usize = 256;
const ENTRIES: usize = 512;
const USER_WINDOW_INDEX: u16 = 1;
/// Marks a leaf entry in the user window whose page is mapped but absent: no
/// access can use it now. The CPU ignores the bit, because `PRESENT` is
/// clear. The entry keeps the page's frame and permissions.
const ABSENT: PageTableFlags = PageTableFlags::BIT_9;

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

/// An address in the user half of the address space `root`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UserAddress {
    pub(crate) root: u64,
    pub(crate) virt: u64,
}

/// A page mapped in the user window, as a page-table walk finds it.
pub(crate) struct UserLeaf {
    pub(crate) access: UserAccess,
    /// Whether an access can use the page now. If not, a system call that
    /// needs the page waits for it (U7).
    pub(crate) is_present: bool,
    /// Whether the page shows registers of a device. The kernel never reads or
    /// writes one for a program, because its own mapping of the address is
    /// cached (D12).
    pub(crate) has_registers: bool,
    /// Physical address of the level-1 table that maps the page, and the
    /// page's entry in it.
    table: u64,
    index: PageTableIndex,
    /// Physical address of the page's frame.
    frame: u64,
    /// Offset in the page of the address that was looked up.
    within: u64,
}

/// What a test does to a mapped user page, as if another thread or the
/// memory manager had done it.
#[cfg(feature = "user-page-hooks")]
#[derive(Clone, Copy, Debug)]
pub(crate) enum PageChange {
    /// The page becomes absent. Its frame keeps the content.
    Leave,
    /// An absent page becomes present.
    Arrive,
    /// The page becomes read-only.
    Protect,
    /// The page's modified bit is cleared.
    Clean,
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

/// Whole pages of the user window of the address space `root`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UserRange {
    pub(crate) root: u64,
    pub(crate) span: Span,
}

/// What the pages of a mapping show, in order.
#[derive(Clone, Copy, Debug)]
pub(crate) enum UserSource<'a> {
    /// Frames of RAM, which a memory object owns.
    Frames(&'a [Frame]),
    /// Registers of a device from this physical address on. They are mapped
    /// uncached and never executable (D12).
    Registers(u64),
}

/// Pages to map: `source` at the pages of `range`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UserMapping<'a> {
    pub(crate) range: UserRange,
    pub(crate) source: UserSource<'a>,
    pub(crate) kind: UserPage,
}

/// Names a page-table entry: the one for `address` in the table whose entries
/// have `shift` address bits below them.
#[derive(Clone, Copy, Debug)]
struct EntryName {
    address: UserAddress,
    shift: u32,
}

/// Address bits below an entry of a level-4, 3, 2, and 1 table.
const LEVEL_SHIFTS: [u32; 4] = [39, 30, 21, PAGE_SHIFT];
const PAGE_SHIFT: u32 = PAGE_SIZE.trailing_zeros();
/// From this many pages on, dropping every translation costs less than
/// dropping them one by one.
const FLUSH_ALL_FROM: u64 = 64;

/// What destroying an address space gave back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reclaimed {
    /// User pages unmapped. Their frames belong to memory objects.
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

/// `access`, reduced to what an entry with `flags` also grants. `None` for an
/// entry that is not user-accessible.
fn narrow(access: UserAccess, flags: PageTableFlags) -> Option<UserAccess> {
    if !flags.contains(PageTableFlags::USER_ACCESSIBLE) {
        return None;
    }

    Some(UserAccess {
        writable: access.writable && flags.contains(PageTableFlags::WRITABLE),
        executable: access.executable && !flags.contains(PageTableFlags::NO_EXECUTE),
    })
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
        let frame = device_frame(page.phys)?;
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE
            | UNCACHED;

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

    /// Adds the page tables that mappings in `range` need, all or none. They
    /// stay until the address space goes.
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] for the kernel's own table;
    /// [`MapError::InvalidAddress`] outside the user window;
    /// [`MapError::OutOfFrames`] or [`MapError::LargerMapping`].
    pub(crate) fn prepare_user_range(
        &mut self,
        range: UserRange,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        self.check_user_range(range)?;
        let parents = LEVEL_SHIFTS.iter().take(LEVEL_SHIFTS.len() - 1);

        let missing = parents
            .clone()
            .flat_map(|&shift| entries_in(range, shift))
            .filter(|&name| self.user_entry(name).is_none_or(|entry| entry.is_unused()))
            .count();
        if missing as u64 > frames.available() {
            return Err(MapError::OutOfFrames);
        }

        for name in parents.flat_map(|&shift| entries_in(range, shift)) {
            self.add_table(name, frames)?;
        }
        Ok(())
    }

    /// Makes the entry point at a table, a new and empty one if there is none.
    fn add_table(&mut self, name: EntryName, frames: &mut FrameAllocator) -> Result<(), MapError> {
        let entry = self.user_entry(name).ok_or(MapError::LargerMapping)?;
        if !entry.is_unused() {
            return Ok(());
        }

        let frame = frames.allocate().ok_or(MapError::OutOfFrames)?;
        self.fill_frame(&frame, |bytes| bytes.fill(0));
        let table = physical_frame(&frame)?;
        let flags =
            PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::WRITABLE;
        // The frame now belongs to the address space, and `Teardown`
        // reclaims it.
        if let Some(entry) = self.user_entry(name) {
            entry.set_frame(table, flags);
        }
        Ok(())
    }

    /// Maps pages whose tables exist (U1, U2). The frames stay with the memory
    /// object that owns them. No CPU caches the absence of a page, so nothing
    /// needs a flush.
    ///
    /// # Errors
    ///
    /// As for [`Self::prepare_user_range`];
    /// [`MapError::AlreadyMapped`] for a page in use;
    /// [`MapError::NotMapped`] if a page has no table or no frame. Pages
    /// before it are mapped.
    pub(crate) fn map_user_range(&mut self, mapping: UserMapping<'_>) -> Result<(), MapError> {
        let UserMapping {
            range,
            source,
            kind,
        } = mapping;
        self.check_user_range(range)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | access_flags(kind);
        let flags = match source {
            UserSource::Frames(_) => flags,
            UserSource::Registers(_) => flags | UNCACHED | PageTableFlags::NO_EXECUTE,
        };

        for (index, name) in entries_in(range, PAGE_SHIFT).enumerate() {
            let frame = match source {
                UserSource::Frames(frames) => {
                    physical_frame(frames.get(index).ok_or(MapError::NotMapped)?)?
                }
                UserSource::Registers(start) => device_frame(start + index as u64 * PAGE_SIZE)?,
            };
            let entry = self.user_entry(name).ok_or(MapError::NotMapped)?;
            if !entry.is_unused() {
                return Err(MapError::AlreadyMapped);
            }
            entry.set_frame(frame, flags);
        }
        Ok(())
    }

    /// Unmaps every page in `range` that is mapped, present or absent, and
    /// makes every CPU forget it. Returns how many there were. Afterward the
    /// owner can free their frames (F2).
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] and [`MapError::InvalidAddress`], as for
    /// [`Self::prepare_user_range`].
    pub(crate) fn unmap_user_range(&mut self, range: UserRange) -> Result<u64, MapError> {
        self.check_user_range(range)?;

        let mut unmapped = 0;
        for name in entries_in(range, PAGE_SHIFT) {
            if let Some(entry) = self.user_entry(name)
                && !entry.is_unused()
            {
                entry.set_unused();
                unmapped += 1;
            }
        }

        forget_translations(range);
        Ok(unmapped)
    }

    /// Takes the access away that pages of `kind` do not have, and makes every
    /// CPU forget it. Every page in `range` is mapped, present or absent, and
    /// stays as it is otherwise.
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] and [`MapError::InvalidAddress`], as for
    /// [`Self::prepare_user_range`]; [`MapError::NotMapped`]. Pages before it
    /// have changed.
    pub(crate) fn take_user_access(
        &mut self,
        range: UserRange,
        kind: UserPage,
    ) -> Result<(), MapError> {
        let allowed = access_flags(kind);
        self.change_user_flags(range, |mut flags| {
            if !allowed.contains(PageTableFlags::WRITABLE) {
                flags.remove(PageTableFlags::WRITABLE);
            }
            flags | (allowed & PageTableFlags::NO_EXECUTE)
        })
    }

    /// Gives every page in `range` exactly the access of `kind`, after
    /// [`Self::take_user_access`].
    ///
    /// # Errors
    ///
    /// As for [`Self::take_user_access`].
    pub(crate) fn give_user_access(
        &mut self,
        range: UserRange,
        kind: UserPage,
    ) -> Result<(), MapError> {
        self.change_user_flags(range, |flags| (flags - ACCESS) | access_flags(kind))
    }

    /// Applies `change` to the flags of every page in `range`. If an entry
    /// changed, every CPU forgets the range. This also holds for access that a
    /// page gains: a CPU could keep the old entry and fault once more.
    fn change_user_flags(
        &mut self,
        range: UserRange,
        change: impl Fn(PageTableFlags) -> PageTableFlags,
    ) -> Result<(), MapError> {
        self.check_user_range(range)?;

        let mut has_changed = false;
        for name in entries_in(range, PAGE_SHIFT) {
            let entry = self
                .user_entry(name)
                .filter(|entry| !entry.is_unused())
                .ok_or(MapError::NotMapped)?;
            let old = entry.flags();
            let new = change(old);
            if new != old {
                entry.set_flags(new);
                has_changed = true;
            }
        }

        if has_changed {
            forget_translations(range);
        }
        Ok(())
    }

    /// Refuses the kernel's own table and a range outside the user window.
    fn check_user_range(&self, range: UserRange) -> Result<(), MapError> {
        if range.root == self.kernel_root {
            return Err(MapError::InUse);
        }
        if range.span.start() < user::WINDOW_START || range.span.end() > user::WINDOW_END {
            return Err(MapError::InvalidAddress);
        }
        Ok(())
    }

    /// The entry that `name` names. `None` if a table above it is missing. The
    /// root is a live address space, and the address lies in the user window.
    fn user_entry(&mut self, name: EntryName) -> Option<&mut PageTableEntry> {
        let EntryName { address, shift } = name;
        let offset = self.mapper.phys_offset();
        let mut table = address.root;

        for above in LEVEL_SHIFTS.into_iter().take_while(|&above| above > shift) {
            // SAFETY: `table` is `root` or the table a present, non-huge entry
            // points at, reached through the physical alias; `&mut self`
            // excludes any other page-table access.
            let entries = unsafe { &*(offset + table).as_ptr::<PageTable>() };
            let entry = &entries[table_index(address.virt, above)];
            if !entry.flags().contains(PageTableFlags::PRESENT)
                || entry.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                return None;
            }
            table = entry.addr().as_u64();
        }

        // SAFETY: as above. The borrow of `self` lasts as long as the entry's.
        let entries = unsafe { &mut *(offset + table).as_mut_ptr::<PageTable>() };
        Some(&mut entries[table_index(address.virt, shift)])
    }

    /// The page mapped at `address`. `None` unless every table of the walk is
    /// present and user-accessible and the leaf is a user-accessible 4 KiB
    /// page, present or absent (U6).
    pub(crate) fn user_leaf(&self, address: UserAddress) -> Option<UserLeaf> {
        let virt = VirtAddr::try_new(address.virt).ok()?;
        let offset = self.mapper.phys_offset();
        let mut access = UserAccess {
            writable: true,
            executable: true,
        };
        let mut table = address.root;

        for index in [virt.p4_index(), virt.p3_index(), virt.p2_index()] {
            // SAFETY: `table` is `root` or a present, non-huge entry's
            // next-level table, which the physical alias maps; the shared
            // borrow of `self` keeps the tables from changing meanwhile.
            let entries = unsafe { &*(offset + table).as_ptr::<PageTable>() };
            let entry = &entries[index];
            // Bit 7 says "huge page" only here. In a level-1 entry it is part
            // of the cache mode.
            if !entry.flags().contains(PageTableFlags::PRESENT)
                || entry.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                return None;
            }
            access = narrow(access, entry.flags())?;
            table = entry.addr().as_u64();
        }

        let index = virt.p1_index();
        // SAFETY: as above; `table` is the level-1 table of the walk.
        let entries = unsafe { &*(offset + table).as_ptr::<PageTable>() };
        let entry = &entries[index];
        let is_present = entry.flags().contains(PageTableFlags::PRESENT);
        if !is_present && !entry.flags().contains(ABSENT) {
            return None;
        }

        Some(UserLeaf {
            access: narrow(access, entry.flags())?,
            is_present,
            has_registers: entry.flags().intersects(UNCACHED),
            table,
            index,
            frame: entry.addr().as_u64(),
            within: u64::from(virt.page_offset()),
        })
    }

    /// Copies the user memory at `address` into `destination`, through the
    /// physical alias. Reads nothing and returns `None` if the bytes cross a
    /// page boundary, or if the page is unmapped or absent.
    pub(crate) fn read_user_page(
        &self,
        address: UserAddress,
        destination: &mut [u8],
    ) -> Option<()> {
        let leaf = self.user_leaf(address)?;
        let alias = self.present_bytes(&leaf, destination.len())?;

        // SAFETY: `present_bytes` returned the physical alias of this many
        // bytes of one frame, which a user mapping owns; no Rust reference to
        // user frames exists, and the destination is a kernel buffer. On one
        // CPU no user code runs during the copy.
        unsafe {
            core::ptr::copy_nonoverlapping(
                alias.as_ptr::<u8>(),
                destination.as_mut_ptr(),
                destination.len(),
            );
        }
        Some(())
    }

    /// Loads the word at `address` through the physical alias, in one atomic
    /// access. So it sees a whole store of a program on another CPU, or none of
    /// it. `None` if the address is no multiple of 4, or if the page is unmapped
    /// or absent.
    pub(crate) fn load_user_word(&self, address: UserAddress) -> Option<u32> {
        let leaf = self.user_leaf(address)?;
        let word = self
            .present_bytes(&leaf, size_of::<AtomicU32>())?
            .as_mut_ptr::<u32>();
        if !word.is_aligned() {
            return None;
        }

        // SAFETY: `present_bytes` returned the physical alias of four bytes of one
        // frame, which a user mapping owns, and they are aligned. No Rust
        // reference to user frames exists. Programs can change the word meanwhile,
        // which an atomic load allows.
        let word = unsafe { AtomicU32::from_ptr(word) };
        // The object lock orders this load after the store of a program that has
        // woken in an earlier hold.
        Some(word.load(Ordering::Relaxed))
    }

    /// Copies `source` to the user memory at `address`, through the physical
    /// alias, and marks the page as modified, as a write by the program would.
    /// Writes nothing and returns `None` if the bytes cross a page boundary, or
    /// if the page is unmapped, absent, or read-only.
    pub(crate) fn write_user_page(&mut self, address: UserAddress, source: &[u8]) -> Option<()> {
        let leaf = self.user_leaf(address)?;
        if !leaf.access.writable {
            return None;
        }
        let alias = self.present_bytes(&leaf, source.len())?;

        // SAFETY: as in `read_user_page`, with the source a kernel buffer;
        // `&mut self` excludes concurrent page-table changes.
        unsafe {
            core::ptr::copy_nonoverlapping(source.as_ptr(), alias.as_mut_ptr::<u8>(), source.len());
        }

        let entry = self.user_leaf_entry(&leaf);
        let flags = entry.flags() | PageTableFlags::ACCESSED | PageTableFlags::DIRTY;
        entry.set_flags(flags);
        Some(())
    }

    /// The physical alias of `length` bytes from the address that `leaf` was
    /// found for.
    /// `None` if the page is absent or shows registers, or if the bytes do not fit
    /// in it.
    fn present_bytes(&self, leaf: &UserLeaf, length: usize) -> Option<VirtAddr> {
        let end = leaf.within.checked_add(u64::try_from(length).ok()?)?;
        if !leaf.is_present || leaf.has_registers || end > PAGE_SIZE {
            return None;
        }

        Some(self.mapper.phys_offset() + leaf.frame + leaf.within)
    }

    /// The page-table entry that `leaf` was read from.
    fn user_leaf_entry(&mut self, leaf: &UserLeaf) -> &mut PageTableEntry {
        let table = self.mapper.phys_offset() + leaf.table;

        // SAFETY: `leaf.table` is a live level-1 table of an address space
        // (see `user_leaf`), reached through the physical alias; `&mut self`
        // excludes any other page-table access while the entry is borrowed.
        let entries = unsafe { &mut *table.as_mut_ptr::<PageTable>() };
        &mut entries[leaf.index]
    }

    /// Applies `change` to the page mapped at `address`, in an active address
    /// space or not. `None` if no page is mapped there.
    #[cfg(feature = "user-page-hooks")]
    pub(crate) fn change_user_page(
        &mut self,
        address: UserAddress,
        change: PageChange,
    ) -> Option<()> {
        let leaf = self.user_leaf(address)?;
        let entry = self.user_leaf_entry(&leaf);
        let mut flags = entry.flags();
        match change {
            PageChange::Leave => {
                flags.remove(PageTableFlags::PRESENT);
                flags.insert(ABSENT);
            }
            PageChange::Arrive => {
                flags.remove(ABSENT);
                flags.insert(PageTableFlags::PRESENT);
            }
            PageChange::Protect => flags.remove(PageTableFlags::WRITABLE),
            PageChange::Clean => flags.remove(PageTableFlags::DIRTY),
        }
        entry.set_flags(flags);

        forget_translations(UserRange {
            root: address.root,
            span: Span::new(address.virt & !(PAGE_SIZE - 1), PAGE_SIZE)?,
        });
        Some(())
    }

    /// Whether the user page at `address` is marked as modified.
    #[cfg(feature = "test-user-copy")]
    pub(crate) fn user_page_modified(&mut self, address: UserAddress) -> Option<bool> {
        let leaf = self.user_leaf(address)?;
        let flags = self.user_leaf_entry(&leaf).flags();
        Some(flags.contains(PageTableFlags::DIRTY))
    }

    /// The page-table entry of the page at `address`, present or absent, as the
    /// CPU reads it (test kernels).
    #[cfg(feature = "device-hooks")]
    pub(crate) fn user_entry_bits(&mut self, address: UserAddress) -> Option<u64> {
        let leaf = self.user_leaf(address)?;
        let entry = self.user_leaf_entry(&leaf);
        Some(entry.addr().as_u64() | entry.flags().bits())
    }

    /// Physical frame of the user page mapped at `virt` in `root`, present or
    /// absent (test kernels: shows address spaces don't share user frames).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_frame(&self, root: u64, virt: u64) -> Option<u64> {
        self.user_leaf(UserAddress { root, virt })
            .map(|leaf| leaf.frame)
    }

    /// The bytes of the user page at `virt` in `root`, through the physical
    /// alias (test kernels: the syscall proxy's mailbox). An absent page's
    /// bytes are the content it arrives with. `None` if the page is not
    /// mapped user-accessible.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_page_mut(&mut self, root: u64, virt: u64) -> Option<&mut [u8; FRAME_BYTES]> {
        let leaf = self.user_leaf(UserAddress { root, virt })?;
        if leaf.has_registers {
            return None;
        }
        let alias = self.mapper.phys_offset() + leaf.frame;

        // SAFETY: `leaf.frame` backs a mapped user page, and the physical alias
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

    /// Destroys the inactive address space `root`: unmaps every user page and
    /// frees every user-half page table and the level-4 table (F2). The
    /// owner of the pages can free them afterward. The shared kernel half is
    /// never touched.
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

        teardown.free_table(root);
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

/// Every entry with `shift` address bits below it that covers a page of
/// `range`.
fn entries_in(range: UserRange, shift: u32) -> impl Iterator<Item = EntryName> + Clone {
    let UserRange { root, span } = range;
    let last = (span.end() - 1) >> shift;
    (span.start() >> shift..=last).map(move |number| {
        let virt = number << shift;
        EntryName {
            address: UserAddress { root, virt },
            shift,
        }
    })
}

/// The index of the entry for `virt` in a table whose entries have `shift`
/// address bits below them.
fn table_index(virt: u64, shift: u32) -> usize {
    to_usize(virt >> shift) % ENTRIES
}

/// The cache mode UC, which both bits select with the types that the kernel sets
/// (`protection`). Only pages of device memory have it.
const UNCACHED: PageTableFlags = PageTableFlags::NO_CACHE.union(PageTableFlags::WRITE_THROUGH);

/// The flags that say what a program can do with a page.
const ACCESS: PageTableFlags = PageTableFlags::WRITABLE.union(PageTableFlags::NO_EXECUTE);

/// The part of [`ACCESS`] that a page of `kind` has (U2).
const fn access_flags(kind: UserPage) -> PageTableFlags {
    match kind {
        UserPage::Code => PageTableFlags::empty(),
        UserPage::Data => ACCESS,
        UserPage::ReadOnly => PageTableFlags::NO_EXECUTE,
    }
}

/// See [`crate::arch::synchronize_code`]. Nothing to do on x86-64: the
/// instruction caches follow writes to physical memory by themselves. A CPU can
/// only have fetched ahead through an old address, and it drops that work at
/// the `iretq` that returns to the program.
pub(crate) const fn synchronize_code(_frames: &[Frame]) {}

/// Makes every CPU forget its translations of `range`, whose entries have
/// changed. Only then can a frame that lost its last mapping be used again.
///
/// This is the one place that knows which CPUs can hold a translation. One CPU
/// runs, and it drops all translations of an address space when it leaves
/// it, so a space that is not active has none.
fn forget_translations(range: UserRange) {
    let (active, _) = Cr3::read();
    if active.start_address().as_u64() != range.root {
        return;
    }

    if range.span.length() / PAGE_SIZE >= FLUSH_ALL_FROM {
        x86_64::instructions::tlb::flush_all();
        return;
    }
    for name in entries_in(range, PAGE_SHIFT) {
        x86_64::instructions::tlb::flush(VirtAddr::new_truncate(name.address.virt));
    }
}

/// The state of destroying one inactive address space: the physical alias,
/// the allocator the frames return to, and the running count.
struct Teardown<'a> {
    offset: VirtAddr,
    frames: &'a mut FrameAllocator,
    reclaimed: Reclaimed,
}

impl Teardown<'_> {
    /// Frees the page table at `table_phys` (level 3, 2, or 1) and every table
    /// below it, and unmaps the pages.
    fn free_subtree(&mut self, table_phys: u64, level: u8) {
        // SAFETY: `table_phys` came from a present entry of an inactive,
        // exclusively accessed address space (see `destroy_address_space`).
        let table = unsafe { &mut *(self.offset + table_phys).as_mut_ptr::<PageTable>() };
        for entry in table.iter_mut().take(ENTRIES) {
            let flags = entry.flags();
            // An absent user page is mapped too.
            let is_mapped =
                flags.contains(PageTableFlags::PRESENT) || (level == 1 && flags.contains(ABSENT));
            if !is_mapped {
                continue;
            }

            let next = entry.addr().as_u64();
            if level > 1 && flags.contains(PageTableFlags::HUGE_PAGE) {
                // Never created in the user window; leave it rather than guess.
                self.reclaimed.refused += 1;
            } else if level == 1 {
                self.reclaimed.pages += 1;
            } else {
                self.free_subtree(next, level - 1);
            }
            entry.set_unused();
        }

        self.free_table(table_phys);
    }

    fn free_table(&mut self, start: u64) {
        // SAFETY: the allocator handed the frame out as a page table of this
        // address space, its only parent entry is being cleared, the space is
        // inactive so no CPU walks it, and no other token exists for it (F4).
        let frame = unsafe { Frame::reclaim(start) };
        match self.frames.free(frame) {
            Ok(()) => self.reclaimed.tables += 1,
            Err(_) => self.reclaimed.refused += 1,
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

/// The page of device memory at `phys`.
fn device_frame(phys: u64) -> Result<PhysFrame, MapError> {
    let phys = PhysAddr::try_new(phys).map_err(|_| MapError::InvalidAddress)?;
    PhysFrame::from_start_address(phys).map_err(|_| MapError::InvalidAddress)
}

/// The end of the physical addresses that this CPU has. A device can name a base
/// above them, and a page table cannot hold that.
pub(crate) fn physical_end() -> u64 {
    const LAST_EXTENDED_LEAF: u32 = 0x8000_0000;
    const ADDRESS_SIZES: u32 = 0x8000_0008;
    /// The width of a CPU without that leaf (SDM volume 3A, 4.1.4).
    const DEFAULT_BITS: u32 = 36;
    /// The widest address that an entry of a page table holds.
    const ENTRY_BITS: u32 = 52;

    // A CPU answers to a leaf above its last one with the data of another leaf.
    let bits = if __cpuid(LAST_EXTENDED_LEAF).eax >= ADDRESS_SIZES {
        __cpuid(ADDRESS_SIZES).eax & 0xff
    } else {
        DEFAULT_BITS
    };
    1 << bits.min(ENTRY_BITS)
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
