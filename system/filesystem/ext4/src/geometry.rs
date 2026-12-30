//! Format sources: "Super Block" and "Block Group Descriptors", Linux ext4
//! documentation, read 2026-12-29.

use crate::features::{BIT64, EXTRA_ISIZE};
use crate::superblock::Superblock;
use crate::{FeatureWords, MountError, SuperblockField, Unsupported};

pub(crate) struct Geometry {
    pub(crate) block_size: u32,
    pub(crate) block_count: u64,
    pub(crate) inode_count: u32,
}

impl Geometry {
    pub(crate) fn parse(
        sb: &Superblock<'_>,
        features: FeatureWords,
        device_size: u64,
    ) -> Result<Self, MountError> {
        let log_block_size = sb.le32::<0x18>();
        if log_block_size > 2 {
            return Err(Unsupported::LogBlockSize(log_block_size).into());
        }

        let block_size = 1024 << log_block_size;
        let bitmap_capacity = block_size << 3;
        let blocks_per_group = sb.le32::<0x20>();
        if sb.le32::<0x1c>() != log_block_size || sb.le32::<0x24>() != blocks_per_group {
            return Err(SuperblockField::Clusters.into());
        }

        let first_data_block = sb.le32::<0x14>();
        if first_data_block != u32::from(block_size == 1024) {
            return Err(SuperblockField::FirstDataBlock.into());
        }

        let has_64bit = features.incompatible & BIT64 != 0;
        let mut block_count = u64::from(sb.le32::<0x04>());
        if has_64bit {
            block_count |= u64::from(sb.le32::<0x150>()) << 32;
        }
        let data_blocks = block_count
            .checked_sub(u64::from(first_data_block))
            .filter(|count| *count != 0)
            .ok_or(SuperblockField::BlockCount)?;
        if block_count
            .checked_mul(u64::from(block_size))
            .is_none_or(|bytes| bytes > device_size)
        {
            return Err(SuperblockField::BlockCount.into());
        }

        if !(256..=bitmap_capacity).contains(&blocks_per_group)
            || !blocks_per_group.is_multiple_of(8)
        {
            return Err(SuperblockField::BlocksPerGroup.into());
        }
        let inode_size = sb.le16::<0x58>();
        if !(128..=block_size).contains(&u32::from(inode_size)) || !inode_size.is_power_of_two() {
            return Err(Unsupported::InodeSize(inode_size).into());
        }
        let inodes_per_group = sb.le32::<0x28>();
        if !(1..=bitmap_capacity).contains(&inodes_per_group)
            || !inodes_per_group.is_multiple_of(8)
            || !inodes_per_group.is_multiple_of(block_size / u32::from(inode_size))
        {
            return Err(SuperblockField::InodesPerGroup.into());
        }

        let group_count = u32::try_from(data_blocks.div_ceil(u64::from(blocks_per_group)))
            .map_err(|_| SuperblockField::GroupCount)?;
        let inode_count = sb.le32::<0x00>();
        if group_count.checked_mul(inodes_per_group) != Some(inode_count) {
            return Err(SuperblockField::InodeCount.into());
        }
        if !(11..=inode_count).contains(&sb.le32::<0x54>()) {
            return Err(SuperblockField::FirstUnreservedInode.into());
        }
        if features.read_only_compatible & EXTRA_ISIZE != 0 && sb.le16::<0x15c>() > inode_size - 128
        {
            return Err(SuperblockField::ExtraInodeSize.into());
        }

        let descriptor_size = if has_64bit {
            let size = sb.le16::<0xfe>();
            if size != 64 {
                return Err(Unsupported::DescriptorSize(size).into());
            }
            size
        } else {
            32
        };
        let descriptor_bytes = u64::from(group_count)
            .checked_mul(u64::from(descriptor_size))
            .ok_or(SuperblockField::DescriptorTable)?;
        let descriptor_blocks = descriptor_bytes.div_ceil(u64::from(block_size));
        let fixed_blocks = descriptor_blocks
            .checked_add(1 + u64::from(sb.le16::<0xce>()))
            .ok_or(SuperblockField::DescriptorTable)?;
        if fixed_blocks > data_blocks.min(u64::from(blocks_per_group)) {
            return Err(SuperblockField::DescriptorTable.into());
        }

        Ok(Self {
            block_size,
            block_count,
            inode_count,
        })
    }
}
