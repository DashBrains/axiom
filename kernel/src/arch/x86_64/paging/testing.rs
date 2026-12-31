//! Entries that the kernel never writes itself, for the case `smp-unmap`.

use x86_64::structures::paging::PageTableFlags;

use super::{
    EntryName, FrameAllocator, KernelPage, KernelPageTable, LEVEL_SHIFTS, MapError, UserAddress,
};
use crate::memory::Frame;

/// An address in the kernel half that nothing uses. Its level-4 entry exists.
const UNUSED: u64 = super::KERNEL_MANAGED_START + (0x40 << 30);
/// An address of the user half, whose level-4 entry the kernel's own table leaves unused.
const UNUSED_TOP: u64 = 0x40 << 39;
/// A physical address bit that no CPU with less than 52 of them can use.
const RESERVED: u64 = 1 << 51;

impl KernelPageTable {
    /// Maps `page` below a level-3 entry with `bits` in the kernel's own tables, and takes
    /// the entry out again. Returns the refusal, and whether the entry stayed as it was.
    pub(crate) fn map_below(
        &mut self,
        (page, bits): (Frame, u64),
        frames: &mut FrameAllocator,
    ) -> (Result<(), MapError>, bool) {
        let [_, level_3, ..] = LEVEL_SHIFTS;
        let place = EntryName {
            address: UserAddress {
                root: self.kernel_root,
                virt: UNUSED,
            },
            shift: level_3,
        };
        let plant = |tables: &Self, bits| {
            let slot = tables.slot(place)?;
            let old = slot.load().bits();
            slot.plant(bits);
            Some(old)
        };

        let before = plant(self, bits);
        let page = KernelPage {
            virt: UNUSED,
            frame: page,
        };
        let result = self.map_data_page(page, frames);
        let kept = plant(self, 0) == Some(bits) && before == Some(0);
        (result, kept)
    }

    /// Where the kernel's own tables map an address whose level-4 entry is `bits`.
    pub(crate) fn translate_below(&mut self, bits: u64) -> Option<u64> {
        let [level_4, ..] = LEVEL_SHIFTS;
        let slot = self.table(self.kernel_root).slot(UNUSED_TOP, level_4);
        slot.plant(bits);
        let found = self.translate(UNUSED_TOP);
        slot.plant(0);
        found
    }

    /// Sets a reserved bit in the entry of a mapped page. The CPU refuses every access.
    pub(crate) fn reserve_bit(&mut self, address: UserAddress) -> Option<()> {
        let leaf = self.user_leaf(address)?;
        let slot = self.leaf_slot(&leaf);
        slot.plant(slot.load().bits() | RESERVED);
        super::forget_translation(address.virt);
        Some(())
    }
}

/// Entries above level 1 that the kernel must not follow for a new page.
#[derive(Clone, Copy, Debug)]
pub(crate) enum UpperEntry {
    ReadOnlyTable,
    AbsentTable,
    LargerPage,
}

impl UpperEntry {
    /// The bits of such an entry for the frame at `phys`.
    pub(crate) const fn at(self, phys: u64) -> u64 {
        let flags = match self {
            Self::ReadOnlyTable => PageTableFlags::PRESENT,
            Self::AbsentTable => PageTableFlags::WRITABLE,
            Self::LargerPage => PageTableFlags::PRESENT
                .union(PageTableFlags::WRITABLE)
                .union(PageTableFlags::HUGE_PAGE),
        };
        phys | flags.bits()
    }
}
