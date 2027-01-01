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
/// Makes a level-2 entry invalid on every CPU: an entry for a 2 MiB page must have a zero
/// in bit 13. An address bit above the limit of the CPU would depend on the host.
const RESERVED: u64 = PageTableFlags::HUGE_PAGE.bits() | 1 << 13;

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

    /// Sets a reserved bit in the level-2 entry above a page that no CPU has used yet. The
    /// CPU refuses every access, and keeps no translation of such an entry.
    /// Returns the entry as it was, for [`Self::restore_level_2`].
    pub(crate) fn reserve_bit(&mut self, address: UserAddress) -> Option<u64> {
        let old = self.slot(level_2(address))?.load().bits();
        self.restore_level_2(address, old | RESERVED)?;
        Some(old)
    }

    pub(crate) fn restore_level_2(&mut self, address: UserAddress, bits: u64) -> Option<()> {
        self.slot(level_2(address))?.plant(bits);
        Some(())
    }
}

const fn level_2(address: UserAddress) -> EntryName {
    let [_, _, shift, _] = LEVEL_SHIFTS;
    EntryName { address, shift }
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
