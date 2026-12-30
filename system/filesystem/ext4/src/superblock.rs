//! Format source: "Super Block", Linux ext4 documentation, read 2026-12-29.

use crate::checksum::{self, MetadataSeed};
use crate::features::{
    GDT_CSUM, HAS_JOURNAL, METADATA_CSUM_SEED, NEEDS_RECOVERY, ORPHAN_FILE, ORPHAN_PRESENT,
    PROJECT, QUOTA,
};
use crate::geometry::Geometry;
use crate::{FeatureWords, Health, MountError, SuperblockField, Unsupported, VolumeInfo};

pub(crate) const FIRST_READ_BYTES: usize = 4096;
const SUPERBLOCK_OFFSET: usize = 1024;
pub(crate) const SUPERBLOCK_BYTES: usize = 1024;

// The fixed-size record makes every literal field range an in-bounds access.
pub(crate) struct Superblock<'a>(pub(crate) &'a [u8; SUPERBLOCK_BYTES]);

pub(crate) struct CheckedSuperblock {
    pub(crate) info: VolumeInfo,
    pub(crate) geometry: Geometry,
    pub(crate) checksums: MetadataChecksums,
    hidden: [u32; 5],
}

#[derive(Clone, Copy)]
pub(crate) enum MetadataChecksums {
    None,
    Legacy([u8; 16]),
    Crc32c(MetadataSeed),
}

impl MetadataChecksums {
    pub(crate) fn seed(self) -> Option<MetadataSeed> {
        match self {
            Self::Crc32c(seed) => Some(seed),
            Self::Legacy(_) | Self::None => None,
        }
    }
}

impl CheckedSuperblock {
    pub(crate) fn visible(&self, number: u32) -> bool {
        number == 2 && !self.hidden.contains(&2)
            || (self.geometry.first_unreserved_inode..=self.geometry.inode_count).contains(&number)
                && !self.hidden.contains(&number)
    }
}

impl<'a> Superblock<'a> {
    pub(crate) fn from_first_read(bytes: &'a [u8]) -> Result<Self, MountError> {
        let record = bytes
            .get(SUPERBLOCK_OFFSET..SUPERBLOCK_OFFSET + SUPERBLOCK_BYTES)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(MountError::TooSmall)?;

        Ok(Self(record))
    }

    pub(crate) fn inspect(&self, device_size: u64) -> Result<CheckedSuperblock, MountError> {
        let features = self.identify()?;
        if features.metadata_checksummed() {
            self.check_checksum_type()?;
            if !self.checksum_matches() {
                return Err(SuperblockField::Checksum.into());
            }
        }

        self.check_geometry(features, device_size)
    }

    pub(crate) fn identify(&self) -> Result<FeatureWords, MountError> {
        if self.le16::<0x38>() != 0xef53 {
            return Err(MountError::NotExt4);
        }

        let revision = self.le32::<0x4c>();
        if revision != 1 {
            return Err(Unsupported::Revision(revision).into());
        }
        let creator = self.le32::<0x48>();
        if creator != 0 {
            return Err(Unsupported::Creator(creator).into());
        }

        Ok(FeatureWords {
            compatible: self.le32::<0x5c>(),
            incompatible: self.le32::<0x60>(),
            read_only_compatible: self.le32::<0x64>(),
        })
    }

    pub(crate) fn check_checksum_type(&self) -> Result<(), MountError> {
        if self.0[0x175] != 1 {
            return Err(SuperblockField::ChecksumType.into());
        }

        Ok(())
    }

    pub(crate) fn checksum_matches(&self) -> bool {
        checksum::superblock(self.0) == self.le32::<0x3fc>()
    }

    pub(crate) fn check_geometry(
        &self,
        features: FeatureWords,
        device_size: u64,
    ) -> Result<CheckedSuperblock, MountError> {
        features.check_support()?;
        features.check_combinations()?;
        let geometry = Geometry::parse(self, features, device_size)?;

        let uuid = self.array::<0x68, 16>();
        let checksums = if features.metadata_checksummed() {
            let seed = if features.incompatible & METADATA_CSUM_SEED != 0 {
                MetadataSeed::from_stored(self.le32::<0x270>())
            } else {
                MetadataSeed::from_uuid(&uuid)
            };
            MetadataChecksums::Crc32c(seed)
        } else if features.read_only_compatible & GDT_CSUM != 0 {
            MetadataChecksums::Legacy(uuid)
        } else {
            MetadataChecksums::None
        };
        let journal = if features.compatible & HAS_JOURNAL != 0 {
            self.le32::<0xe0>()
        } else {
            0
        };
        let orphan = if features.compatible & ORPHAN_FILE != 0 {
            self.le32::<0x280>()
        } else {
            0
        };
        let (user_quota, group_quota) = if features.read_only_compatible & QUOTA != 0 {
            (self.le32::<0x240>(), self.le32::<0x244>())
        } else {
            (0, 0)
        };
        let project_quota = if features.read_only_compatible & PROJECT != 0 {
            self.le32::<0x26c>()
        } else {
            0
        };

        Ok(CheckedSuperblock {
            info: VolumeInfo {
                uuid,
                label: self.array::<0x78, 16>(),
                block_size: geometry.block_size,
                block_count: geometry.block_count,
                inode_count: geometry.inode_count,
                features,
                metadata_checksummed: features.metadata_checksummed(),
                health: self.health(features),
            },
            geometry,
            checksums,
            hidden: [journal, orphan, user_quota, group_quota, project_quota],
        })
    }

    fn health(&self, features: FeatureWords) -> Health {
        let state = self.le16::<0x3a>();
        let needs_recovery = features.incompatible & NEEDS_RECOVERY != 0
            || features.read_only_compatible & ORPHAN_PRESENT != 0
            || self.le32::<0xe8>() != 0
            || state & 4 != 0;
        if needs_recovery {
            Health::NeedsRecovery
        } else if state & 2 != 0 {
            Health::HasErrors
        } else if state & 1 == 0 {
            Health::NotClean
        } else {
            Health::Clean
        }
    }

    pub(crate) fn le16<const OFFSET: usize>(&self) -> u16 {
        u16::from_le_bytes(self.array::<OFFSET, 2>())
    }

    pub(crate) fn le32<const OFFSET: usize>(&self) -> u32 {
        u32::from_le_bytes(self.array::<OFFSET, 4>())
    }

    pub(crate) fn array<const OFFSET: usize, const N: usize>(&self) -> [u8; N] {
        const { assert!(OFFSET <= SUPERBLOCK_BYTES && N <= SUPERBLOCK_BYTES - OFFSET) };
        core::array::from_fn(|index| {
            #[expect(
                clippy::indexing_slicing,
                reason = "constant field range checked above"
            )]
            let byte = self.0[OFFSET + index];
            byte
        })
    }
}
