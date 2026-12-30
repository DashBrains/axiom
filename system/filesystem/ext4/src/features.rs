//! Read policy for the superblock feature words.
//! Format source: "Super Block", Linux ext4 documentation, read 2026-12-29.

use crate::{MountError, SuperblockField, Unsupported};

/// The independent superblock feature assignments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureWord {
    Compatible,
    Incompatible,
    ReadOnlyCompatible,
}

/// Raw feature words. A successful inspection preserves ignored bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureWords {
    pub compatible: u32,
    pub incompatible: u32,
    pub read_only_compatible: u32,
}

pub(crate) const HAS_JOURNAL: u32 = 0x4;
pub(crate) const RESIZE_INODE: u32 = 0x10;
pub(crate) const SPARSE_SUPER2: u32 = 0x200;
pub(crate) const ORPHAN_FILE: u32 = 0x1000;
pub(crate) const SPARSE_SUPER: u32 = 0x1;
pub(crate) const HUGE_FILE: u32 = 0x8;
const LARGE_FILE: u32 = 0x2;
pub(crate) const DIR_NLINK: u32 = 0x20;
pub(crate) const QUOTA: u32 = 0x100;
pub(crate) const PROJECT: u32 = 0x2000;

const FILETYPE: u32 = 0x2;
const EXTENTS: u32 = 0x40;
pub(crate) const NEEDS_RECOVERY: u32 = 0x4;
pub(crate) const BIT64: u32 = 0x80;
pub(crate) const FLEX_BG: u32 = 0x200;
pub(crate) const METADATA_CSUM_SEED: u32 = 0x2000;
const REQUIRED: u32 = FILETYPE | EXTENTS;
const SUPPORTED_INCOMPATIBLE: u32 =
    REQUIRED | NEEDS_RECOVERY | BIT64 | FLEX_BG | METADATA_CSUM_SEED;

pub(crate) const GDT_CSUM: u32 = 0x10;
pub(crate) const EXTRA_ISIZE: u32 = 0x40;
const BIGALLOC: u32 = 0x200;
const METADATA_CSUM: u32 = 0x400;
pub(crate) const ORPHAN_PRESENT: u32 = 0x1_0000;

impl FeatureWords {
    pub(crate) fn metadata_checksummed(self) -> bool {
        self.read_only_compatible & METADATA_CSUM != 0
    }

    // All compatible bits and all read-only compatible bits other than
    // bigalloc pass this check. Recovery bits are handled after geometry.
    pub(crate) fn check_support(self) -> Result<(), Unsupported> {
        let missing = REQUIRED & !self.incompatible;
        if missing != 0 {
            return Err(Unsupported::MissingFeatures(missing));
        }

        let incompatible = self.incompatible & !SUPPORTED_INCOMPATIBLE;
        if incompatible != 0 {
            return Err(Unsupported::Features {
                word: FeatureWord::Incompatible,
                bits: incompatible,
            });
        }
        if self.read_only_compatible & BIGALLOC != 0 {
            return Err(Unsupported::Features {
                word: FeatureWord::ReadOnlyCompatible,
                bits: BIGALLOC,
            });
        }

        Ok(())
    }

    pub(crate) fn check_combinations(self) -> Result<(), MountError> {
        let seeded = self.incompatible & METADATA_CSUM_SEED != 0;
        let legacy_checksum = self.read_only_compatible & GDT_CSUM != 0;
        let metadata_checksum = self.metadata_checksummed();
        if (seeded && !metadata_checksum) || (legacy_checksum && metadata_checksum) {
            return Err(SuperblockField::FeatureCombination.into());
        }

        Ok(())
    }
}

pub(crate) fn writable(features: FeatureWords) -> bool {
    const COMPATIBLE: u32 = HAS_JOURNAL | 0x1 | 0x8 | RESIZE_INODE | 0x20 | 0x800 | ORPHAN_FILE;
    const INCOMPATIBLE: u32 = SUPPORTED_INCOMPATIBLE;
    const REQUIRED_RO: u32 = LARGE_FILE | HUGE_FILE | EXTRA_ISIZE | METADATA_CSUM;
    const READ_ONLY: u32 = REQUIRED_RO | SPARSE_SUPER | DIR_NLINK | ORPHAN_PRESENT;

    features.compatible & HAS_JOURNAL != 0
        && features.compatible & !COMPATIBLE == 0
        && features.incompatible & (REQUIRED | BIT64) == REQUIRED | BIT64
        && features.incompatible & !INCOMPATIBLE == 0
        && features.read_only_compatible & REQUIRED_RO == REQUIRED_RO
        && features.read_only_compatible & !READ_ONLY == 0
        && (features.read_only_compatible & ORPHAN_PRESENT == 0
            || features.compatible & ORPHAN_FILE != 0)
}
