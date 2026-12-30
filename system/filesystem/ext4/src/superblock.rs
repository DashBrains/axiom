//! Format source: "Super Block", Linux ext4 documentation, read 2026-12-29.

use crate::checksum;
use crate::features::{NEEDS_RECOVERY, ORPHAN_PRESENT};
use crate::geometry::Geometry;
use crate::{FeatureWords, Health, MountError, SuperblockField, Unsupported, VolumeInfo};

pub(crate) const FIRST_READ_BYTES: usize = 4096;
const SUPERBLOCK_OFFSET: usize = 1024;
const SUPERBLOCK_BYTES: usize = 1024;

// The fixed-size record makes every literal field range an in-bounds access.
pub(crate) struct Superblock<'a>(pub(crate) &'a [u8; SUPERBLOCK_BYTES]);

impl<'a> Superblock<'a> {
    pub(crate) fn from_first_read(bytes: &'a [u8]) -> Result<Self, MountError> {
        let record = bytes
            .get(SUPERBLOCK_OFFSET..SUPERBLOCK_OFFSET + SUPERBLOCK_BYTES)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or(MountError::TooSmall)?;

        Ok(Self(record))
    }

    pub(crate) fn inspect(&self, device_size: u64) -> Result<VolumeInfo, MountError> {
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

        let features = FeatureWords {
            compatible: self.le32::<0x5c>(),
            incompatible: self.le32::<0x60>(),
            read_only_compatible: self.le32::<0x64>(),
        };
        if features.metadata_checksummed() {
            if self.0[0x175] != 1 {
                return Err(SuperblockField::ChecksumType.into());
            }
            if checksum::superblock(self.0) != self.le32::<0x3fc>() {
                return Err(SuperblockField::Checksum.into());
            }
        }

        features.check_support()?;
        features.check_combinations()?;
        let geometry = Geometry::parse(self, features, device_size)?;

        Ok(VolumeInfo {
            uuid: self.array::<0x68, 16>(),
            label: self.array::<0x78, 16>(),
            block_size: geometry.block_size,
            block_count: geometry.block_count,
            inode_count: geometry.inode_count,
            features,
            metadata_checksummed: features.metadata_checksummed(),
            health: self.health(features),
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

    fn array<const OFFSET: usize, const N: usize>(&self) -> [u8; N] {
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
