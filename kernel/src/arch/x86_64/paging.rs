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
//! lower-level tables. Its lower half holds only the private user tables. Once the
//! first address space exists, the kernel half is frozen: new kernel
//! mappings may only go under level-4 entries that already exist, so every
//! address space keeps seeing every kernel mapping (invariant P6).
//!
//! - `entries` has the tables. Entries change with atomic operations, because the
//!   page walkers of other CPUs use them meanwhile.
//! - `user_bytes` copies from and to the pages of programs, which can change them
//!   during a copy.
//! - `roots` loads a root and publishes which CPU uses it.

mod entries;
pub(super) mod roots;
#[cfg(feature = "test-smp-unmap")]
mod testing;
mod user_bytes;

use core::arch::x86_64::__cpuid;

use x86_64::structures::paging::{PageSize, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use abi::memory::Permissions;
use abi::user;
use mapping_table::Span;

use super::gdt;

use crate::memory::frame::FRAME_BYTES;
use crate::memory::{Frame, FrameAllocator};
use entries::{ENTRIES, Entry, PhysicalMemory, Slot, Table};
pub(crate) use roots::switch_root;
pub(crate) use roots::{
    Confirmation, answer as answer_confirmation, confirm, confirm_all, confirm_removal,
};
#[cfg(feature = "test-smp-unmap")]
pub(crate) use roots::{active as active_root, can_use as is_published_on, is_published};
#[cfg(feature = "test-smp-unmap")]
pub(crate) use testing::UpperEntry;
use user_bytes::UserBytes;
#[cfg(feature = "test-smp-unmap")]
pub(crate) use user_bytes::Words;

/// First level-4 index of the kernel (upper canonical) half.
const KERNEL_HALF: usize = 256;
/// The first address of the kernel half.
const KERNEL_HALF_START: u64 = 0xffff_8000_0000_0000;
/// Marks a leaf entry in the user window whose page is mapped but absent: no
/// access can use it now. The CPU ignores the bit, because `PRESENT` is
/// clear. The entry keeps the page's frame and permissions.
const ABSENT: PageTableFlags = PageTableFlags::BIT_9;

/// Base page geometry used by the frame allocator and user ABI.
pub(crate) const PAGE_SIZE: u64 = Size4KiB::SIZE;
/// Virtual bytes covered by one leaf table of base pages.
pub(crate) const LEAF_TABLE_BYTES: usize = ENTRIES * FRAME_BYTES;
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

impl UserPage {
    /// The page for `permissions`, which are mappable. `None` if the program cannot use
    /// it at all.
    pub(crate) const fn new(permissions: Permissions) -> Option<Self> {
        if permissions.contains(Permissions::EXECUTE) {
            Some(Self::Code)
        } else if permissions.contains(Permissions::WRITE) {
            Some(Self::Data)
        } else if permissions.contains(Permissions::READ) {
            Some(Self::ReadOnly)
        } else {
            None
        }
    }

    /// The access of a present page of this kind.
    pub(crate) const fn access(self) -> UserAccess {
        UserAccess {
            writable: matches!(self, Self::Data),
            executable: matches!(self, Self::Code),
        }
    }
}

impl UserAccess {
    /// Whether a present page with this access allows the one permission in `access`.
    pub(crate) const fn allows(self, access: Permissions) -> bool {
        (self.writable || !access.contains(Permissions::WRITE))
            && (self.executable || !access.contains(Permissions::EXECUTE))
    }

    /// Whether every access that this allows is one that `other` allows.
    pub(crate) const fn is_within(self, other: Self) -> bool {
        (other.writable || !self.writable) && (other.executable || !self.executable)
    }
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
    /// Physical address of the level-1 table that maps the page.
    table: u64,
    /// Physical address of the page's frame.
    frame: u64,
    /// The address that was looked up.
    virt: u64,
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
    /// The page becomes writable, which its record does not allow.
    #[cfg(feature = "test-smp-unmap")]
    Widen,
    /// The page becomes executable, which its record does not allow.
    #[cfg(feature = "test-smp-unmap")]
    Execute,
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
/// The largest user range on x86-64. The low 64 KiB and the last page of
/// the lower quarter of the canonical address space are outside it.
pub(crate) const USER_LIMITS: Span = {
    const START: u64 = 0x1_0000;
    const END: u64 = (1 << 46) - PAGE_SIZE;
    match Span::new(START, END - START) {
        Some(limits) => limits,
        None => panic!("the user limits are whole pages"),
    }
};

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

/// Page tables that one hold of the memory lock builds or frees at most.
const TABLES_IN_A_HOLD: usize = 32;

/// Parent slots inspected in one hold during teardown, including empty slots.
const SLOTS_IN_A_HOLD: usize = 2048;

/// Parent slots inspected in one hold when counting needed page tables.
pub(crate) const PLAN_SLOTS_IN_A_HOLD: usize = 1024;

/// Parent slots inspected in one hold when installing page tables.
const INSTALL_SLOTS_IN_A_HOLD: usize = 1024;

/// Maximum counted slots to also install in the same hold.
pub(crate) const FAST_PLAN_SLOTS: usize = 256;

/// Maximum needed tables to install in the same hold as counting.
pub(crate) const FAST_TABLES_IN_A_HOLD: u64 = 16;

/// Result of one bounded counting step.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PlanProgress {
    /// Count finished after inspecting `visited` parent slots in this hold.
    Done { visited: usize },
    /// Hold slot budget reached; resume in a later hold.
    Continue,
}

/// Result of one bounded installation step.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InstallProgress {
    pub(crate) added: u64,
    pub(crate) done: bool,
}

/// One level of the postorder walk. Only the walk owns these tables.
#[derive(Debug, Default)]
struct TableCursor {
    phys: u64,
    next: usize,
}

/// How far the page tables of an address space are freed.
#[derive(Debug)]
pub(crate) struct Teardown {
    /// Root, then the current level-3 and level-2 tables.
    path: [TableCursor; 3],
    depth: usize,
    tables: u64,
    reclaimed: Reclaimed,
    #[cfg(feature = "test-smp-unmap")]
    visited: usize,
}

impl Teardown {
    /// Nothing is freed yet.
    pub(crate) fn new(root: u64, tables: u64) -> Self {
        Self {
            path: [
                TableCursor {
                    phys: root,
                    next: 0,
                },
                TableCursor::default(),
                TableCursor::default(),
            ],
            depth: 0,
            tables,
            reclaimed: Reclaimed::default(),
            #[cfg(feature = "test-smp-unmap")]
            visited: 0,
        }
    }

    #[cfg(feature = "test-smp-unmap")]
    pub(crate) const fn visited(&self) -> usize {
        self.visited
    }

    pub(crate) const fn reclaimed(&self) -> Reclaimed {
        self.reclaimed
    }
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
    /// An entry above the page is in use, but it is no huge page and points at no
    /// writable table.
    UnusableTable,
    /// No frame or space in the table budget was left for an intermediate page table.
    OutOfFrames,
    /// The page to unmap is not mapped.
    NotMapped,
    /// A new kernel-half level-4 entry was requested after address spaces
    /// started sharing the kernel half (P6).
    KernelMappingsFrozen,
    /// The address space is the kernel's own.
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

/// The kernel's page-table hierarchy and access to address spaces. At most
/// one exists.
pub(crate) struct KernelPageTable {
    memory: PhysicalMemory,
    /// Physical address of the kernel's own level-4 table (the boot CR3).
    kernel_root: u64,
    kernel_half_frozen: bool,
    #[cfg(feature = "job-recount")]
    kernel_tables: u64,
}

impl KernelPageTable {
    /// An identity mapping of only the startup page, with the same kernel half.
    pub(crate) fn prepare_cpu_start(
        &mut self,
        [page, top, directory_pointer, directory, leaf]: &[Frame; 5],
        write: impl FnOnce(&mut [u8; FRAME_BYTES], u32, u32),
    ) -> u8 {
        let physical = page.start_address();
        for table in [top, directory_pointer, directory, leaf] {
            self.fill_frame(table, |bytes| bytes.fill(0));
        }
        for ((parent, child), level) in [
            (top, directory_pointer),
            (directory_pointer, directory),
            (directory, leaf),
            (leaf, page),
        ]
        .into_iter()
        .zip(LEVEL_SHIFTS)
        {
            let flags = if level == PAGE_SHIFT {
                PageTableFlags::PRESENT
            } else {
                PageTableFlags::PRESENT | PageTableFlags::WRITABLE
            };
            let frame = PhysFrame::containing_address(PhysAddr::new(child.start_address()));
            fill_checked(
                self.table(parent.start_address()).slot(physical, level),
                Entry::new(frame, flags),
            );
        }
        for (target, source) in self
            .table(top.start_address())
            .slots()
            .iter()
            .zip(self.table(self.kernel_root).slots())
            .skip(KERNEL_HALF)
        {
            fill_checked(target, source.load());
        }
        let page_address =
            u32::try_from(physical).unwrap_or_else(|_| panic!("startup page above 1 MiB"));
        let startup_root = u32::try_from(top.start_address())
            .unwrap_or_else(|_| panic!("startup root above 4 GiB"));
        self.fill_frame(page, |bytes| write(bytes, page_address, startup_root));
        u8::try_from(physical / PAGE_SIZE).unwrap_or_else(|_| panic!("startup page above 1 MiB"))
    }

    /// # Safety
    ///
    /// All physical memory must be mapped at `physical_memory_offset`, and no
    /// other `KernelPageTable` or reference to the active level-4 table may
    /// exist.
    pub(crate) unsafe fn active(physical_memory_offset: u64) -> Result<Self, MapError> {
        let offset =
            VirtAddr::try_new(physical_memory_offset).map_err(|_| MapError::InvalidOffset)?;
        // SAFETY: the mapping is complete (caller contract), and the bootloader's
        // mappings are never changed (P2).
        let memory = unsafe { PhysicalMemory::new(offset) };
        roots::publish_active(gdt::cpu_index());

        Ok(Self {
            memory,
            kernel_root: roots::active(),
            kernel_half_frozen: false,
            #[cfg(feature = "job-recount")]
            kernel_tables: 0,
        })
    }

    /// Physical address of the kernel's own level-4 table.
    pub(crate) fn kernel_root(&self) -> u64 {
        self.kernel_root
    }

    /// Physical address backing `virt` in the kernel's own tables, if mapped.
    pub(crate) fn translate(&self, virt: u64) -> Option<u64> {
        VirtAddr::try_new(virt).ok()?;
        let [level_4, lower @ ..] = LEVEL_SHIFTS;
        // The bit of a huge page is reserved at level 4, so there is a table or nothing.
        let top = self.table(self.kernel_root).slot(virt, level_4).load();
        let mut table = top.next_table()?;

        for shift in lower {
            let entry = self.table(table).slot(virt, shift).load();
            if !entry.flags().contains(PageTableFlags::PRESENT) {
                return None;
            }
            if shift != PAGE_SHIFT
                && let Some(next) = entry.next_table()
            {
                table = next;
                continue;
            }

            // A page of 4 KiB, or a huge one, whose entry uses the low bits of the
            // address for something else.
            let within = (1 << shift) - 1;
            return Some((entry.address() & !within) | (virt & within));
        }
        None
    }

    /// The table at `phys`, which is the root of a live hierarchy, or which a present
    /// entry of one points at.
    fn table(&self, phys: u64) -> &Table {
        // SAFETY: the callers follow entries from the kernel's root or from the root of
        // a live address space (see above). Only `free_tables` frees tables, and it has
        // `&mut self`, so no borrow from outside it is left. Inside it, no reference to a
        // table is used after that table was freed (see there).
        unsafe { self.memory.table(phys) }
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
        self.check_kernel_page(page.virt)?;
        let entry = Entry::new(
            physical_frame(&page.frame)?,
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE,
        );

        // The caller owns `page.frame` exclusively (see `Frame`) and gives it to this
        // mapping for the kernel's lifetime unless this returns an error.
        self.map_kernel_entry((page.virt, entry), frames)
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
        self.check_kernel_page(page.virt)?;
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE
            | UNCACHED;

        // `phys` is device memory outside every RAM region, so the mapping aliases no
        // memory Rust code owns.
        let entry = Entry::new(device_frame(page.phys)?, flags);
        self.map_kernel_entry((page.virt, entry), frames)
    }

    /// Puts `entry` into the kernel's own tables, for a page that
    /// [`Self::check_kernel_page`] allows. It refuses to replace an existing mapping, so
    /// no live page changes its backing. New tables come from `frames`. An entry that is
    /// in use never changes, also not one that points at a table (P2). No CPU keeps an
    /// entry that is not present, so nothing needs a flush.
    fn map_kernel_entry(
        &mut self,
        (virt, entry): (u64, Entry),
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let table = self.prepare_kernel_data(virt, frames)?;
        self.table(table)
            .slot(virt, PAGE_SHIFT)
            .fill(entry)
            .map_err(|_| MapError::AlreadyMapped)
    }

    /// Prepares the parent tables for a kernel page without mapping its leaf.
    pub(crate) fn prepare_kernel_data(
        &mut self,
        virt: u64,
        frames: &mut FrameAllocator,
    ) -> Result<u64, MapError> {
        self.check_kernel_page(virt)?;
        const PARENT: PageTableFlags = PageTableFlags::PRESENT.union(PageTableFlags::WRITABLE);

        let mut table = self.kernel_root;
        for shift in LEVEL_SHIFTS
            .into_iter()
            .take_while(|&shift| shift > PAGE_SHIFT)
        {
            let mut above = self.table(table).slot(virt, shift).load();
            if above.is_unused() {
                above = self.new_table(PARENT, frames)?;
                #[cfg(feature = "job-recount")]
                {
                    self.kernel_tables += 1;
                }
                fill_checked(self.table(table).slot(virt, shift), above);
            }

            if above.is_huge_page() {
                return Err(MapError::LargerMapping);
            }
            table = above
                .next_table()
                .filter(|_| above.flags().contains(PARENT))
                .ok_or(MapError::UnusableTable)?;
        }

        Ok(table)
    }

    /// Prepares the parent tables and refuses a page that is mapped already.
    pub(crate) fn prepare_unused_kernel_page(
        &mut self,
        virt: u64,
        frames: &mut FrameAllocator,
    ) -> Result<(), MapError> {
        let table = self.prepare_kernel_data(virt, frames)?;
        if !self.table(table).slot(virt, PAGE_SHIFT).load().is_unused() {
            return Err(MapError::AlreadyMapped);
        }
        Ok(())
    }

    /// Installs a run of leaves whose parent tables and frames were acquired
    /// in advance. The caller owns the entire virtual range exclusively.
    pub(crate) fn install_kernel_data(
        &mut self,
        start: u64,
        frames: impl IntoIterator<Item = Frame>,
    ) {
        let mut virt = start;
        for frame in frames {
            let leaf = self
                .slot(EntryName {
                    address: UserAddress {
                        root: self.kernel_root,
                        virt,
                    },
                    shift: PAGE_SHIFT,
                })
                .unwrap_or_else(|| panic!("prepared kernel page has no leaf table"));
            let flags =
                PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
            let physical = physical_frame(&frame)
                .unwrap_or_else(|_| panic!("frame allocator returned an invalid address"));
            fill_checked(leaf, Entry::new(physical, flags));
            virt += PAGE_SIZE;
        }
    }

    /// Clears `pages` present kernel data leaves starting at `start`, returning
    /// their frames in `out`. Parent tables stay installed (P6); the caller must
    /// run [`confirm_all`] before handing the frames back to the allocator.
    pub(crate) fn unmap_kernel_data(
        &mut self,
        (start, pages): (u64, u64),
        out: &mut [Option<Frame>],
    ) -> usize {
        let mut count = 0;
        for page in 0..pages {
            let virt = start + page * PAGE_SIZE;
            let leaf = self
                .slot(EntryName {
                    address: UserAddress {
                        root: self.kernel_root,
                        virt,
                    },
                    shift: PAGE_SHIFT,
                })
                .unwrap_or_else(|| panic!("unmapped kernel stack page has no leaf table"));
            let entry = leaf.take();
            assert!(
                entry.flags().contains(PageTableFlags::PRESENT),
                "kernel stack page was not present"
            );
            // SAFETY: leaf PTE was just cleared from the sole shared kernel table;
            // caller runs `confirm_all` before freeing the frame.
            let frame = unsafe { Frame::reclaim(entry.address()) };
            if let Some(dst) = out.get_mut(count) {
                *dst = Some(frame);
                count += 1;
            }
        }
        count
    }

    /// Counts present leaves in a prepared window aligned to a leaf table.
    #[cfg(feature = "job-recount")]
    pub(crate) fn count_kernel_pages(&self, start: u64, bytes: usize) -> usize {
        assert!(start.is_multiple_of(LEAF_TABLE_BYTES as u64));
        (0..bytes)
            .step_by(LEAF_TABLE_BYTES)
            .map(|offset| {
                let virt = start + offset as u64;
                let name = EntryName {
                    address: UserAddress {
                        root: self.kernel_root,
                        virt,
                    },
                    shift: PAGE_SHIFT,
                };
                let table = self
                    .table_of(name)
                    .unwrap_or_else(|| panic!("prepared heap table is missing"));
                let valid = ((bytes - offset) / FRAME_BYTES).min(ENTRIES);
                let (window, tail) = table.slots().split_at(valid);
                assert!(
                    tail.iter()
                        .all(|slot| !slot.load().flags().contains(PageTableFlags::PRESENT)),
                    "a heap page exceeds the window"
                );
                window
                    .iter()
                    .filter(|slot| slot.load().flags().contains(PageTableFlags::PRESENT))
                    .count()
            })
            .sum()
    }

    /// An entry with `flags` for a new and empty table, which belongs to whoever puts
    /// the entry into another table.
    fn new_table(
        &mut self,
        flags: PageTableFlags,
        frames: &mut FrameAllocator,
    ) -> Result<Entry, MapError> {
        let frame = frames.allocate().ok_or(MapError::OutOfFrames)?;
        self.new_table_from(flags, frame)
    }

    fn new_table_from(&mut self, flags: PageTableFlags, frame: Frame) -> Result<Entry, MapError> {
        self.fill_frame(&frame, |bytes| bytes.fill(0));
        Ok(Entry::new(physical_frame(&frame)?, flags))
    }

    /// Refuses an address that is not canonical and page-aligned, and one under a
    /// level-4 entry of the kernel half that does not exist yet, once address
    /// spaces share the kernel half (P6).
    fn check_kernel_page(&self, virt: u64) -> Result<(), MapError> {
        let is_page = VirtAddr::try_new(virt).is_ok_and(|virt| virt.is_aligned(PAGE_SIZE));
        if !is_page {
            return Err(MapError::InvalidAddress);
        }

        let creates_entry = virt >= KERNEL_HALF_START && !self.is_level_4_entry_present(virt);
        if self.kernel_half_frozen && creates_entry {
            return Err(MapError::KernelMappingsFrozen);
        }
        Ok(())
    }

    /// Whether the kernel's own table leaves the user window unused (U1).
    pub(crate) fn user_window_unmapped(&self) -> bool {
        !self.is_level_4_entry_present(user::WINDOW_START)
    }

    /// Whether the level-4 entry for `virt` of the kernel's own table is present.
    fn is_level_4_entry_present(&self, virt: u64) -> bool {
        let [level_4, ..] = LEVEL_SHIFTS;
        let slot = self.table(self.kernel_root).slot(virt, level_4);
        slot.load().flags().contains(PageTableFlags::PRESENT)
    }

    /// Runs `fill` on the contents of `frame` through the physical-memory
    /// alias, before the frame is mapped anywhere (invariant U3).
    pub(crate) fn fill_frame(&mut self, frame: &Frame, fill: impl FnOnce(&mut [u8; FRAME_BYTES])) {
        let alias = self.memory.at(frame.start_address());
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
        self.fill_frame(&frame, |bytes| bytes.fill(0));

        let kernel = self.table(self.kernel_root).slots();
        for (target, source) in self
            .table(root)
            .slots()
            .iter()
            .zip(kernel)
            .skip(KERNEL_HALF)
        {
            fill_checked(target, source.load());
        }
        self.kernel_half_frozen = true;

        // The frame now belongs to the address space (its token goes out of
        // scope here); `destroy_address_space` reclaims it.
        Ok(root)
    }

    /// Counts the installed private tables without the registry's cached count.
    #[cfg(feature = "job-recount")]
    pub(crate) fn walk_user_tables(&self, root: u64) -> u64 {
        self.walk_tables(root, 4)
    }

    #[cfg(feature = "job-recount")]
    fn walk_tables(&self, phys: u64, level: u8) -> u64 {
        if level == 1 {
            return 1;
        }

        let slots = if level == 4 { KERNEL_HALF } else { ENTRIES };
        1 + self
            .table(phys)
            .slots()
            .iter()
            .take(slots)
            .filter_map(|slot| slot.load().next_table())
            .map(|child| self.walk_tables(child, level - 1))
            .sum::<u64>()
    }

    /// Tables allocated for kernel mappings since the bootloader handed over.
    #[cfg(feature = "job-recount")]
    pub(crate) const fn kernel_tables(&self) -> u64 {
        self.kernel_tables
    }

    /// Advances a bounded preflight count of missing private tables over `range`
    /// starting at `*next_virt`. Missing subtrees are counted in constant time
    /// without descending, and counting stops as soon as `*needed > max_needed`.
    #[inline(never)]
    pub(crate) fn step_plan(
        &self,
        range: UserRange,
        (next_virt, needed, max_needed, slot_limit): (&mut u64, &mut u64, u64, usize),
    ) -> Result<PlanProgress, MapError> {
        self.check_user_range(range)?;
        let end = range.span.end();
        let mut virt = *next_virt;
        let mut visited = 0usize;
        let mut l3_cache: Option<(u64, u64)> = None;
        let mut l2_cache: Option<(u64, u64)> = None;

        while virt < end {
            if visited >= slot_limit {
                *next_virt = virt;
                return Ok(PlanProgress::Continue);
            }

            let l4_key = virt >> LEVEL_SHIFTS[0];
            let l3_phys = match l3_cache {
                Some((cached, phys)) if cached == l4_key => phys,
                _ => {
                    visited += 1;
                    let entry = self.table_slot(range.root, l4_key).load();
                    if entry.is_unused() {
                        let slot_end = ((l4_key + 1) << LEVEL_SHIFTS[0]).min(end);
                        *needed += missing_subtree(0, virt, slot_end);
                        if *needed > max_needed {
                            return Err(MapError::OutOfFrames);
                        }
                        virt = slot_end;
                        l3_cache = None;
                        l2_cache = None;
                        continue;
                    }
                    let phys = entry.next_table().ok_or(MapError::LargerMapping)?;
                    l3_cache = Some((l4_key, phys));
                    l2_cache = None;
                    phys
                }
            };

            let l3_key = virt >> LEVEL_SHIFTS[1];
            let l2_phys = match l2_cache {
                Some((cached, phys)) if cached == l3_key => phys,
                _ => {
                    visited += 1;
                    let entry = self.table_slot(l3_phys, l3_key & 0x1ff).load();
                    if entry.is_unused() {
                        let slot_end = ((l3_key + 1) << LEVEL_SHIFTS[1]).min(end);
                        *needed += missing_subtree(1, virt, slot_end);
                        if *needed > max_needed {
                            return Err(MapError::OutOfFrames);
                        }
                        virt = slot_end;
                        l2_cache = None;
                        continue;
                    }
                    let phys = entry.next_table().ok_or(MapError::LargerMapping)?;
                    l2_cache = Some((l3_key, phys));
                    phys
                }
            };

            let l2_key = virt >> LEVEL_SHIFTS[2];
            visited += 1;
            let entry = self.table_slot(l2_phys, l2_key & 0x1ff).load();
            if entry.is_unused() {
                *needed += 1;
                if *needed > max_needed {
                    return Err(MapError::OutOfFrames);
                }
            } else if entry.next_table().is_none() {
                return Err(MapError::LargerMapping);
            }
            virt = ((l2_key + 1) << LEVEL_SHIFTS[2]).min(end);
        }

        *next_virt = end;
        Ok(PlanProgress::Done { visited })
    }

    /// Installs up to `TABLES_IN_A_HOLD` missing private page tables over
    /// `range` starting at `*next_virt`, bounded by `INSTALL_SLOTS_IN_A_HOLD`
    /// inspected slots. Every installed table consumes one frame from `budget`
    /// and from `frames`'s promised table frames; never builds above `budget`.
    #[inline(never)]
    pub(crate) fn install_tables_step(
        &mut self,
        range: UserRange,
        (next_virt, frames, budget): (&mut u64, &mut FrameAllocator, &mut u64),
    ) -> Result<InstallProgress, MapError> {
        self.check_user_range(range)?;
        let end = range.span.end();
        let mut virt = *next_virt;
        let mut added = 0usize;
        let mut visited = 0usize;
        let mut l3_cache: Option<(u64, u64)> = None;
        let mut l2_cache: Option<(u64, u64)> = None;

        while virt < end {
            if visited >= INSTALL_SLOTS_IN_A_HOLD {
                *next_virt = virt;
                return Ok(InstallProgress {
                    added: added as u64,
                    done: false,
                });
            }

            let l4_key = virt >> LEVEL_SHIFTS[0];
            let l3_phys = match l3_cache {
                Some((cached, phys)) if cached == l4_key => phys,
                _ => {
                    visited += 1;
                    let Some(phys) = self
                        .ensure_parent_slot((range.root, l4_key), (&mut added, frames, budget))?
                    else {
                        *next_virt = virt;
                        return Ok(InstallProgress {
                            added: added as u64,
                            done: false,
                        });
                    };
                    l3_cache = Some((l4_key, phys));
                    l2_cache = None;
                    phys
                }
            };

            let l3_key = virt >> LEVEL_SHIFTS[1];
            let l2_phys = match l2_cache {
                Some((cached, phys)) if cached == l3_key => phys,
                _ => {
                    visited += 1;
                    let Some(phys) = self.ensure_parent_slot(
                        (l3_phys, l3_key & 0x1ff),
                        (&mut added, frames, budget),
                    )?
                    else {
                        *next_virt = virt;
                        return Ok(InstallProgress {
                            added: added as u64,
                            done: false,
                        });
                    };
                    l2_cache = Some((l3_key, phys));
                    phys
                }
            };

            let l2_key = virt >> LEVEL_SHIFTS[2];
            visited += 1;
            if self
                .ensure_parent_slot((l2_phys, l2_key & 0x1ff), (&mut added, frames, budget))?
                .is_none()
            {
                *next_virt = virt;
                return Ok(InstallProgress {
                    added: added as u64,
                    done: false,
                });
            }
            virt = ((l2_key + 1) << LEVEL_SHIFTS[2]).min(end);
        }

        *next_virt = end;
        Ok(InstallProgress {
            added: added as u64,
            done: true,
        })
    }

    fn table_slot(&self, phys: u64, index: u64) -> &Slot {
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        self.table(phys)
            .slots()
            .get(index)
            .unwrap_or_else(|| panic!("page-table slot index must fit 512 entries"))
    }

    /// Returns `Ok(Some(child))` when the slot points to a child table (installing
    /// one from `budget` if unused), or `Ok(None)` when the hold's table cap is full.
    fn ensure_parent_slot(
        &mut self,
        (phys, index): (u64, u64),
        (added, frames, budget): (&mut usize, &mut FrameAllocator, &mut u64),
    ) -> Result<Option<u64>, MapError> {
        const PARENT: PageTableFlags = PageTableFlags::PRESENT
            .union(PageTableFlags::USER_ACCESSIBLE)
            .union(PageTableFlags::WRITABLE);

        let entry = self.table_slot(phys, index).load();
        if !entry.is_unused() {
            return Ok(Some(entry.next_table().ok_or(MapError::LargerMapping)?));
        }
        if *added == TABLES_IN_A_HOLD {
            return Ok(None);
        }

        *budget = budget
            .checked_sub(1)
            .unwrap_or_else(|| panic!("page-table installation exceeded its promised budget (G4)"));
        let frame = frames
            .take_table_promised()
            .unwrap_or_else(|| panic!("a promised table frame disappeared (G4)"));
        let table = self.new_table_from(PARENT, frame)?;
        fill_checked(self.table_slot(phys, index), table);
        *added += 1;
        Ok(Some(table.address()))
    }

    /// Maps pages whose tables exist (U1, U2). The frames stay with the memory
    /// object that owns them. No CPU caches the absence of a page, so nothing
    /// needs a flush.
    ///
    /// # Errors
    ///
    /// As for [`Self::check_user_range`];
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
            self.slot(name)
                .ok_or(MapError::NotMapped)?
                .fill(Entry::new(frame, flags))
                .map_err(|_| MapError::AlreadyMapped)?;
        }
        Ok(())
    }

    /// Unmaps every page in `range` that is mapped, present or absent, and
    /// drops the local translations. Returns how many entries were cleared.
    /// The caller must confirm the removal pass before releasing frames (F2).
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] and [`MapError::InvalidAddress`], as for
    /// [`Self::check_user_range`].
    pub(crate) fn unmap_user_range(&mut self, range: UserRange) -> Result<u64, MapError> {
        self.check_user_range(range)?;

        let mut unmapped = 0;
        for name in entries_in(range, PAGE_SHIFT) {
            if let Some(slot) = self.slot(name)
                && !slot.take().is_unused()
            {
                unmapped += 1;
            }
        }

        forget_translations(range);
        Ok(unmapped)
    }

    /// Takes the access away that pages of `kind` do not have. Every page in
    /// `range` is mapped, present or absent, and stays as it is otherwise.
    /// Reports whether an entry changed. The caller confirms the removal pass.
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] and [`MapError::InvalidAddress`], as for
    /// [`Self::check_user_range`]; [`MapError::NotMapped`]. Pages before it
    /// have changed.
    pub(crate) fn take_user_access(
        &mut self,
        range: UserRange,
        kind: UserPage,
    ) -> Result<bool, MapError> {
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
            .map(drop)
    }

    /// Applies `change` to the flags of every page in `range`. If an entry
    /// changed, the local CPU forgets the range. This also holds for access
    /// that a page gains, since it could otherwise fault once more.
    fn change_user_flags(
        &mut self,
        range: UserRange,
        change: impl Fn(PageTableFlags) -> PageTableFlags,
    ) -> Result<bool, MapError> {
        self.check_user_range(range)?;

        let mut has_changed = false;
        for name in entries_in(range, PAGE_SHIFT) {
            has_changed |= self
                .slot(name)
                .and_then(|slot| slot.change(&change))
                .ok_or(MapError::NotMapped)?;
        }

        if has_changed {
            forget_translations(range);
        }
        Ok(has_changed)
    }

    /// Refuses the kernel's own table and a range outside the x86-64 user limits.
    fn check_user_range(&self, range: UserRange) -> Result<(), MapError> {
        if range.root == self.kernel_root {
            return Err(MapError::InUse);
        }
        if !USER_LIMITS.contains(range.span) {
            return Err(MapError::InvalidAddress);
        }
        Ok(())
    }

    /// The place that `name` names. `None` if a table above it is missing. The
    /// root is a live address space.
    fn slot(&self, name: EntryName) -> Option<&Slot> {
        let table = self.table_of(name)?;
        Some(table.slot(name.address.virt, name.shift))
    }

    /// The table that has the place of `name`.
    fn table_of(&self, name: EntryName) -> Option<&Table> {
        let EntryName { address, shift } = name;
        let mut table = address.root;

        for above in LEVEL_SHIFTS.into_iter().take_while(|&above| above > shift) {
            table = self
                .table(table)
                .slot(address.virt, above)
                .load()
                .next_table()?;
        }
        Some(self.table(table))
    }

    pub(crate) fn user_alias(&self) -> UserAlias {
        UserAlias(self.memory)
    }

    pub(crate) fn user_walk(&self, root: u64) -> UserWalk<'_> {
        UserWalk {
            memory: self.memory,
            root,
            lifetime: core::marker::PhantomData,
        }
    }
}

/// The fixed physical alias, which the kernel never changes.
#[derive(Clone, Copy)]
pub(crate) struct UserAlias(PhysicalMemory);

impl UserAlias {
    /// # Safety
    ///
    /// The caller keeps the root, its tables and the mapped frames alive, and
    /// excludes mapping changes for the whole walk.
    pub(crate) unsafe fn walk(&self, root: u64) -> UserWalk<'_> {
        UserWalk {
            memory: self.0,
            root,
            lifetime: core::marker::PhantomData,
        }
    }
}

/// The user half of a live root, through the kernel's physical alias.
pub(crate) struct UserWalk<'a> {
    memory: PhysicalMemory,
    root: u64,
    lifetime: core::marker::PhantomData<&'a ()>,
}

impl<'a> UserWalk<'a> {
    fn table(&self, address: u64) -> &'a Table {
        // SAFETY: a live root or one of its present non-huge parents supplied
        // the address. The owner of the walk keeps the table alive.
        unsafe { self.memory.table(address) }
    }

    /// The page mapped at `address`. `None` unless every table of the walk is
    /// present and user-accessible and the leaf is a user-accessible 4 KiB
    /// page, present or absent (U6).
    pub(crate) fn leaf(&self, virt: u64) -> Option<UserLeaf> {
        #[cfg(feature = "test-delegate-end")]
        crate::tests::delegate_end::observe_user_leaf(UserAddress {
            root: self.root,
            virt,
        });
        if !(USER_LIMITS.start()..USER_LIMITS.end()).contains(&virt) {
            return None;
        }
        let mut access = UserAccess {
            writable: true,
            executable: true,
        };
        let mut table = self.root;

        for shift in LEVEL_SHIFTS
            .into_iter()
            .take_while(|&shift| shift > PAGE_SHIFT)
        {
            let entry = self.table(table).slot(virt, shift).load();
            table = entry.next_table()?;
            access = narrow(access, entry.flags())?;
        }

        let entry = self.table(table).slot(virt, PAGE_SHIFT).load();
        let is_present = entry.flags().contains(PageTableFlags::PRESENT);
        if !is_present && !entry.flags().contains(ABSENT) {
            return None;
        }

        Some(UserLeaf {
            access: narrow(access, entry.flags())?,
            is_present,
            has_registers: entry.flags().intersects(UNCACHED),
            table,
            frame: entry.address(),
            virt,
        })
    }

    /// Copies the user memory at `address` into `destination`, through the
    /// physical alias. Reads nothing and returns `None` if the bytes cross a
    /// page boundary, or if the page is unmapped or absent.
    pub(crate) fn read_user_page(&self, virt: u64, destination: &mut [u8]) -> Option<()> {
        #[cfg(feature = "test-smp-unmap")]
        crate::tests::smp_unmap::observe_read_user_page(self.root, virt);
        let leaf = self.leaf(virt)?;
        self.present_bytes(&leaf, destination.len())?
            .copy_to(destination)
    }

    /// Loads the word at `address` through the physical alias, in one atomic
    /// access. So it sees a whole store of a program on another CPU, or none of
    /// it. `None` if the address is no multiple of 4, or if the page is unmapped
    /// or absent.
    pub(crate) fn load_user_word(&self, virt: u64) -> Option<u32> {
        let leaf = self.leaf(virt)?;
        // The object lock orders this load after the store of a program that has
        // woken in an earlier hold.
        self.present_bytes(&leaf, size_of::<u32>())?.load_u32()
    }

    /// Copies `source` to the user memory at `address`, through the physical
    /// alias, and marks the page as modified, as a write by the program would.
    /// Writes nothing and returns `None` if the bytes cross a page boundary, or
    /// if the page is unmapped, absent, or read-only.
    pub(crate) fn write_user_page(&self, virt: u64, source: &[u8]) -> Option<()> {
        let leaf = self.leaf(virt)?;
        if !leaf.access.writable {
            return None;
        }
        self.present_bytes(&leaf, source.len())?.copy_from(source)?;

        self.leaf_slot(&leaf).mark_written();
        Some(())
    }

    /// `length` bytes from the address that `leaf` was found for.
    /// `None` if the page is absent or shows registers, or if the bytes do not fit
    /// in it.
    fn present_bytes(&self, leaf: &UserLeaf, length: usize) -> Option<UserBytes<'a>> {
        if !leaf.is_present || leaf.has_registers {
            return None;
        }
        self.bytes(leaf, length)
    }

    /// As [`Self::present_bytes`], for a page of ordinary memory, present or absent.
    fn bytes(&self, leaf: &UserLeaf, length: usize) -> Option<UserBytes<'a>> {
        let within = leaf.virt % PAGE_SIZE;
        let end = within.checked_add(u64::try_from(length).ok()?)?;
        if end > PAGE_SIZE {
            return None;
        }

        let start = self.memory.at(leaf.frame + within).as_mut_ptr::<u8>();
        // SAFETY: the bytes are in one frame of RAM that a user mapping shows, and the
        // physical alias maps all RAM. A mapped page is never filled through
        // `fill_frame` (U3), so the kernel reaches it only this way. The memory object
        // keeps the frame alive for this walk, whose owner excludes mapping changes.
        Some(unsafe { UserBytes::new(start, length) })
    }

    /// The place that `leaf` was read from.
    fn leaf_slot(&self, leaf: &UserLeaf) -> &'a Slot {
        self.table(leaf.table).slot(leaf.virt, PAGE_SHIFT)
    }
}

impl KernelPageTable {
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_leaf(&self, address: UserAddress) -> Option<UserLeaf> {
        self.user_walk(address.root).leaf(address.virt)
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
        self.user_walk(address.root)
            .leaf_slot(&leaf)
            .change(|flags| match change {
                PageChange::Leave => (flags - PageTableFlags::PRESENT) | ABSENT,
                PageChange::Arrive => (flags - ABSENT) | PageTableFlags::PRESENT,
                PageChange::Protect => flags - PageTableFlags::WRITABLE,
                PageChange::Clean => flags - PageTableFlags::DIRTY,
                #[cfg(feature = "test-smp-unmap")]
                PageChange::Widen => flags | PageTableFlags::WRITABLE,
                #[cfg(feature = "test-smp-unmap")]
                PageChange::Execute => flags - PageTableFlags::NO_EXECUTE,
            })?;

        forget_translations(UserRange {
            root: address.root,
            span: Span::new(address.virt & !(PAGE_SIZE - 1), PAGE_SIZE)?,
        });
        Some(())
    }

    /// Whether the user page at `address` is marked as modified.
    #[cfg(any(feature = "test-smp-unmap", feature = "test-user-copy"))]
    pub(crate) fn user_page_modified(&self, address: UserAddress) -> Option<bool> {
        let leaf = self.user_leaf(address)?;
        let flags = self.user_walk(address.root).leaf_slot(&leaf).load().flags();
        Some(flags.contains(PageTableFlags::DIRTY))
    }

    /// The page-table entry of the page at `address`, present or absent, as the
    /// CPU reads it (test kernels).
    #[cfg(feature = "device-hooks")]
    pub(crate) fn user_entry_bits(&self, address: UserAddress) -> Option<u64> {
        let leaf = self.user_leaf(address)?;
        Some(self.user_walk(address.root).leaf_slot(&leaf).load().bits())
    }

    /// Physical frame of the user page mapped at `virt` in `root`, present or
    /// absent (test kernels: shows address spaces don't share user frames).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn user_frame(&self, root: u64, virt: u64) -> Option<u64> {
        self.user_leaf(UserAddress { root, virt })
            .map(|leaf| leaf.frame)
    }

    /// Copies from the memory of a program, also from an absent page, whose bytes are the
    /// content it arrives with (test kernels). `None` if the bytes cross a page
    /// boundary, or if the page is not mapped user-accessible or shows registers.
    #[cfg(feature = "qemu-test")]
    pub(crate) fn peek_user(&self, address: UserAddress, destination: &mut [u8]) -> Option<()> {
        self.test_bytes(address, destination.len())?
            .copy_to(destination)
    }

    /// Copies to the memory of a program, also to an absent or a read-only page, and
    /// leaves the marks of the page as they are (test kernels: the mailbox of the
    /// syscall proxy). `None` as for [`Self::peek_user`].
    #[cfg(feature = "qemu-test")]
    pub(crate) fn poke_user(&mut self, address: UserAddress, source: &[u8]) -> Option<()> {
        self.test_bytes(address, source.len())?.copy_from(source)
    }

    #[cfg(feature = "qemu-test")]
    fn test_bytes(&self, address: UserAddress, length: usize) -> Option<UserBytes<'_>> {
        let leaf = self.user_leaf(address)?;
        if leaf.has_registers {
            return None;
        }
        self.user_walk(address.root).bytes(&leaf, length)
    }

    /// Whether `root`'s kernel half is identical to the kernel's (P6).
    #[cfg(feature = "qemu-test")]
    pub(crate) fn kernel_mappings_match(&self, root: u64) -> bool {
        let slots = |root| self.table(root).slots().iter().skip(KERNEL_HALF);
        slots(root)
            .zip(slots(self.kernel_root))
            .all(|(own, kernel)| own.load() == kernel.load())
    }

    /// Checks that the tables of the address space `root` can be freed.
    ///
    /// # Errors
    ///
    /// [`MapError::InUse`] for the kernel's own table.
    ///
    /// # Panics
    ///
    /// If a CPU uses the root or is about to. The threads of the address space have
    /// stopped, no CPU stands on the stack of one, and an idle CPU has the kernel's
    /// root (S5, P7). A CPU that still walks these tables would go on in memory that
    /// belongs to somebody else.
    pub(crate) fn check_unused(&self, root: u64) -> Result<(), MapError> {
        if root == self.kernel_root {
            return Err(MapError::InUse);
        }
        assert!(
            !roots::is_used(root),
            "the page tables at {root:#x} go while a CPU uses them (P7)"
        );
        Ok(())
    }

    /// Goes on with `teardown`: frees at most `TABLES_IN_A_HOLD` tables and unmaps
    /// their pages. Returns whether nothing is left, not even the root (F2). The owner
    /// of the pages can free them afterward. The shared kernel half is never touched.
    pub(crate) fn free_tables(
        &mut self,
        teardown: &mut Teardown,
        frames: &mut FrameAllocator,
    ) -> bool {
        let mut freed = 0;
        for _ in 0..SLOTS_IN_A_HOLD {
            if freed == TABLES_IN_A_HOLD {
                break;
            }
            let [root, level_3, level_2] = &mut teardown.path;
            let (cursor, limit) = match teardown.depth {
                0 => (&mut *root, KERNEL_HALF),
                1 => (&mut *level_3, ENTRIES),
                2 => (&mut *level_2, ENTRIES),
                _ => panic!("the user page-table walk has three parent levels"),
            };

            if cursor.next == limit {
                let phys = cursor.phys;
                if teardown.depth == 0 {
                    free_table(phys, teardown, frames);
                    let reclaimed = teardown.reclaimed;
                    assert_eq!(
                        reclaimed.tables + reclaimed.refused,
                        teardown.tables,
                        "the charged and detached page tables agree (G5)"
                    );
                    return true;
                }
                teardown.depth -= 1;
                free_table(phys, teardown, frames);
                freed += 1;
                continue;
            }

            let slot = self
                .table(cursor.phys)
                .slots()
                .get(cursor.next)
                .unwrap_or_else(|| panic!("a teardown cursor must name an entry"));

            cursor.next += 1;
            #[cfg(feature = "test-smp-unmap")]
            {
                teardown.visited += 1;
            }
            if slot.load().is_unused() {
                continue;
            }
            let Some(phys) = slot.take().next_table() else {
                panic!("a private parent entry must point at a table (P6)");
            };

            match teardown.depth {
                0 => *level_3 = TableCursor { phys, next: 0 },
                1 => *level_2 = TableCursor { phys, next: 0 },
                _ => {
                    teardown.reclaimed.pages += self.table(phys).used();
                    free_table(phys, teardown, frames);
                    freed += 1;
                    continue;
                }
            }
            teardown.depth += 1;
        }
        false
    }
}

/// Frees the page table at `phys` of an address space that `check_unused` has allowed to
/// go. Nothing points at it any more.
fn free_table(phys: u64, teardown: &mut Teardown, frames: &mut FrameAllocator) {
    // SAFETY: the allocator handed the frame out as a page table of this address space,
    // its only parent entry is gone, no CPU uses the root and so none walks it, and no
    // other token exists for it (F4).
    let frame = unsafe { Frame::reclaim(phys) };
    match frames.free(frame) {
        Ok(()) => teardown.reclaimed.tables += 1,
        Err(_) => teardown.reclaimed.refused += 1,
    }
}

/// Fills a place that is unused for sure, because only the kernel changes entries, and
/// it holds the memory lock.
fn fill_checked(slot: &Slot, entry: Entry) {
    if let Err(found) = slot.fill(entry) {
        panic!("an unused page-table entry is in use (P2): {found:?}");
    }
}

/// Number of aligned chunks of size `1 << shift` touched by `[start, end)`.
const fn aligned_count(start: u64, end: u64, shift: u32) -> u64 {
    ((end - 1) >> shift) - (start >> shift) + 1
}

/// Exact number of missing tables below an unused parent slot at `depth`.
const fn missing_subtree(depth: usize, sub_start: u64, sub_end: u64) -> u64 {
    match depth {
        0 => {
            1 + aligned_count(sub_start, sub_end, LEVEL_SHIFTS[1])
                + aligned_count(sub_start, sub_end, LEVEL_SHIFTS[2])
        }
        1 => 1 + aligned_count(sub_start, sub_end, LEVEL_SHIFTS[2]),
        2 => 1,
        _ => panic!("the user page-table walk has three parent levels"),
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

/// Drops the running CPU's translations for a changed group. The caller
/// confirms the entire removal pass before it releases what was mapped.
fn forget_translations(range: UserRange) {
    if roots::active() != range.root {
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

/// Makes the running CPU forget its translation of the page at `virt` in the active
/// address space. The entry has more access than the translation, or a page now.
pub(crate) fn forget_translation(virt: u64) {
    x86_64::instructions::tlb::flush(VirtAddr::new_truncate(virt));
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::translation_dropped(virt);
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
