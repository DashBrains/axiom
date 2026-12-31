//! Page tables whose entries change with atomic operations.
//!
//! The page walker of any CPU can read an entry at any moment, and it can set the
//! accessed and the dirty bit between a load and a store of the kernel. So no entry is
//! loaded, changed, and stored back: a change goes in only if the entry is still the
//! one that it was made from, and a removal takes the entry out in one operation. No
//! `&mut` covers a table that a root can reach.

use core::sync::atomic::{AtomicU64, Ordering};

use x86_64::VirtAddr;
use x86_64::structures::paging::{PageTableFlags, PhysFrame};

use crate::memory::to_usize;

/// Entries of a table of any level.
pub(super) const ENTRIES: usize = 512;
/// The bits of an entry that hold a physical address.
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;
/// What the CPU sets in the entry of a page that a program writes to.
const WRITTEN: PageTableFlags = PageTableFlags::ACCESSED.union(PageTableFlags::DIRTY);

/// What an entry held when it was loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Entry(u64);

impl Entry {
    const UNUSED: Self = Self(0);

    pub(super) const fn new(frame: PhysFrame, flags: PageTableFlags) -> Self {
        Self(frame.start_address().as_u64() | flags.bits())
    }

    pub(super) const fn is_unused(self) -> bool {
        self.0 == Self::UNUSED.0
    }

    pub(super) const fn flags(self) -> PageTableFlags {
        PageTableFlags::from_bits_truncate(self.0 & !ADDRESS)
    }

    /// Physical address of the table or the page that the entry points at.
    pub(super) const fn address(self) -> u64 {
        self.0 & ADDRESS
    }

    /// Physical address of the next table. `None` if there is none, or if the entry of
    /// a table above level 1 maps a huge page. In a level-1 entry the same bit is part
    /// of the cache mode.
    pub(super) const fn next_table(self) -> Option<u64> {
        let flags = self.flags();
        if flags.contains(PageTableFlags::PRESENT) && !flags.contains(PageTableFlags::HUGE_PAGE) {
            Some(self.address())
        } else {
            None
        }
    }

    /// Whether the entry of a table above level 1 maps a huge page.
    pub(super) const fn is_huge_page(self) -> bool {
        self.flags()
            .contains(PageTableFlags::PRESENT.union(PageTableFlags::HUGE_PAGE))
    }

    /// All bits, as the CPU reads them (test kernels).
    #[cfg(any(feature = "device-hooks", feature = "test-smp-unmap"))]
    pub(super) const fn bits(self) -> u64 {
        self.0
    }

    const fn with_flags(self, flags: PageTableFlags) -> Self {
        Self(self.address() | flags.bits())
    }
}

/// The place of an entry in a table.
///
/// Stores use release, so whoever finds the entry also finds a new table empty and the
/// page filled. The walker of a CPU needs nothing more on x86-64.
#[repr(transparent)]
pub(super) struct Slot(AtomicU64);

impl Slot {
    pub(super) fn load(&self) -> Entry {
        Entry(self.0.load(Ordering::Acquire))
    }

    /// Puts `entry` into an unused place.
    ///
    /// # Errors
    ///
    /// The entry that is there. Nothing changed.
    pub(super) fn fill(&self, entry: Entry) -> Result<(), Entry> {
        self.0
            .compare_exchange(
                Entry::UNUSED.0,
                entry.0,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(Entry)
    }

    /// Makes the place unused and returns what was there.
    pub(super) fn take(&self) -> Entry {
        Entry(self.0.swap(Entry::UNUSED.0, Ordering::AcqRel))
    }

    /// Applies `change` to the flags. Returns whether they changed, and `None` if the
    /// place is unused. A bit that a CPU sets meanwhile stays, because `change` then
    /// runs again.
    pub(super) fn change(&self, change: impl Fn(PageTableFlags) -> PageTableFlags) -> Option<bool> {
        let mut old = self.load();
        loop {
            if old.is_unused() {
                return None;
            }
            let new = old.with_flags(change(old.flags()));
            if new == old {
                return Some(false);
            }

            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::before_exchange(&self.0);
            // The kernel changes entries only under the memory lock, so this fails only
            // when a CPU has set the accessed or the dirty bit, at most once for each.
            match self
                .0
                .compare_exchange(old.0, new.0, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(true),
                Err(now) => old = Entry(now),
            }
        }
    }

    /// Marks the page of the entry, which is in use, as modified, as a write by the
    /// program would.
    pub(super) fn mark_written(&self) {
        self.0.fetch_or(WRITTEN.bits(), Ordering::AcqRel);
    }

    /// Stores any bits, also ones that the kernel never writes.
    #[cfg(feature = "test-smp-unmap")]
    pub(super) fn plant(&self, bits: u64) {
        self.0.store(bits, Ordering::Release);
    }
}

/// A page table of any level.
#[repr(C, align(4096))]
pub(super) struct Table([Slot; ENTRIES]);

impl Table {
    /// The place of the entry for `virt`, in a table whose entries have `shift` address
    /// bits below them.
    #[expect(
        clippy::indexing_slicing,
        reason = "the index is below the number of entries"
    )]
    pub(super) fn slot(&self, virt: u64, shift: u32) -> &Slot {
        &self.0[to_usize(virt >> shift) % ENTRIES]
    }

    pub(super) const fn slots(&self) -> &[Slot] {
        &self.0
    }

    /// How many entries are in use.
    pub(super) fn used(&self) -> u64 {
        let used = self.0.iter().filter(|slot| !slot.load().is_unused());
        used.count() as u64
    }
}

/// The mapping of all physical memory at a fixed offset, through which the kernel
/// reaches page tables and the pages of programs.
#[derive(Clone, Copy, Debug)]
pub(super) struct PhysicalMemory {
    offset: VirtAddr,
}

impl PhysicalMemory {
    /// # Safety
    ///
    /// All physical memory is mapped at `offset`, writable, for as long as the kernel
    /// runs.
    pub(super) const unsafe fn new(offset: VirtAddr) -> Self {
        Self { offset }
    }

    /// Where the kernel sees the physical address `phys`.
    pub(super) fn at(self, phys: u64) -> VirtAddr {
        self.offset + phys
    }

    /// The page table at `phys`.
    ///
    /// # Safety
    ///
    /// `phys` is the root of a page-table hierarchy, or a present entry above level 1
    /// that maps no huge page points at it. The table is not freed while the reference
    /// lives.
    pub(super) unsafe fn table<'a>(self, phys: u64) -> &'a Table {
        // SAFETY: the physical alias maps all memory (see `new`), so this is the table's
        // frame, which is page-aligned. Every access to a table that a root can reach is
        // atomic, and `Table` allows changes behind a shared reference. The caller
        // keeps the table alive.
        unsafe { &*self.at(phys).as_ptr::<Table>() }
    }
}
