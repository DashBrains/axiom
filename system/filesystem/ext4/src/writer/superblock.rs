//! Changes to the primary superblock.

use crate::checksum;
use crate::features::{NEEDS_RECOVERY, ORPHAN_FILE, ORPHAN_PRESENT};
use crate::mistake::{Mistake, planted};
use crate::superblock::{SUPERBLOCK_BYTES, Superblock};

/// Whether the volume is in use. The recovery flag and `orphan_present` always
/// change together.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum InUse {
    Yes,
    No,
}

/// The free counts of the whole volume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Totals {
    pub(super) free_blocks: u64,
    pub(super) free_inodes: u32,
}

impl Totals {
    fn read(sb: &Superblock<'_>) -> Self {
        Self {
            free_blocks: u64::from(sb.le32::<0x0c>()) | (u64::from(sb.le32::<0x158>()) << 32),
            free_inodes: sb.le32::<0x10>(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Change {
    InUse(InUse, Totals),
    Totals(Totals),
    /// The first inode of the orphan list, or 0.
    FirstOrphan(u32),
    /// Metadata of the volume is damaged.
    Errors,
}

impl Change {
    /// True if the superblock already has these totals.
    pub(super) fn is_done(self, sb: &Superblock<'_>) -> bool {
        match self {
            Self::Totals(totals) => Totals::read(sb) == totals,
            Self::InUse(..) | Self::FirstOrphan(_) | Self::Errors => false,
        }
    }

    pub(super) fn apply(self, record: &mut [u8; SUPERBLOCK_BYTES]) {
        let sb = Superblock(record);
        let compatible = sb.le32::<0x5c>();
        let incompatible = sb.le32::<0x60>();
        let read_only = sb.le32::<0x64>();
        let state = sb.le16::<0x3a>();
        match self {
            Self::InUse(in_use, totals) => {
                let pair = if compatible & ORPHAN_FILE != 0 {
                    ORPHAN_PRESENT
                } else {
                    0
                };
                let (incompatible, read_only) = match in_use {
                    InUse::Yes => (incompatible | NEEDS_RECOVERY, read_only | pair),
                    InUse::No => (incompatible & !NEEDS_RECOVERY, read_only & !pair),
                };
                put::<0x60, 4>(record, incompatible.to_le_bytes());
                put::<0x64, 4>(record, read_only.to_le_bytes());
                put_totals(record, totals);
            }
            Self::Totals(totals) => put_totals(record, totals),
            Self::FirstOrphan(inode) => put::<0xe8, 4>(record, inode.to_le_bytes()),
            Self::Errors => put::<0x3a, 2>(record, (state | 2).to_le_bytes()),
        }

        if !planted(Mistake::NoSuperblockChecksum) {
            let sum = checksum::superblock(record);
            put::<0x3fc, 4>(record, sum.to_le_bytes());
        }
    }
}

fn put_totals(record: &mut [u8; SUPERBLOCK_BYTES], totals: Totals) {
    if planted(Mistake::KeepTotals) {
        return;
    }
    let [a, b, c, d, e, f, g, h] = totals.free_blocks.to_le_bytes();
    put::<0x0c, 4>(record, [a, b, c, d]);
    put::<0x158, 4>(record, [e, f, g, h]);
    put::<0x10, 4>(record, totals.free_inodes.to_le_bytes());
}

fn put<const OFFSET: usize, const N: usize>(record: &mut [u8; SUPERBLOCK_BYTES], bytes: [u8; N]) {
    const { assert!(OFFSET <= SUPERBLOCK_BYTES && N <= SUPERBLOCK_BYTES - OFFSET) };
    for (field, byte) in record.iter_mut().skip(OFFSET).zip(bytes) {
        *field = byte;
    }
}
