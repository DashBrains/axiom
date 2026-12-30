//! Format sources: "Block Group Descriptors" and "Block and inode Bitmaps",
//! Linux ext4 documentation, read 2026-12-29.

use crate::checksum;
use crate::disk_bytes::Bytes;
use crate::geometry::Geometry;
use crate::superblock::MetadataChecksums;
use crate::{Corruption, Error};

pub(crate) struct Descriptor {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by the private recovery planner")
    )]
    pub(crate) block_bitmap: u64,
    pub(crate) inode_bitmap: u64,
    pub(crate) inode_table: u64,
    pub(crate) unused: u32,
    pub(crate) inode_uninitialized: bool,
    pub(crate) block_uninitialized: bool,
    bitmap_checksum: u32,
    pub(crate) block_bitmap_checksum: u32,
}

pub(crate) struct DescriptorContext<'a> {
    pub(crate) geometry: &'a Geometry,
    pub(crate) checksums: MetadataChecksums,
    pub(crate) group: u32,
    pub(crate) block: u64,
    pub(crate) flex: bool,
}

impl Descriptor {
    pub(crate) fn parse(bytes: &[u8], ctx: DescriptorContext<'_>) -> Result<Self, Error> {
        let invalid = Corruption::Descriptor(ctx.block);
        let fields = Bytes(bytes);
        let sum = fields.u16(0x1e).ok_or(invalid)?;
        let expected = match ctx.checksums {
            MetadataChecksums::None => Some(sum),
            MetadataChecksums::Legacy(uuid) => checksum::legacy_descriptor(&uuid, ctx.group, bytes),
            MetadataChecksums::Crc32c(seed) => seed.descriptor(ctx.group, bytes),
        };
        if expected != Some(sum) {
            return Err(invalid.into());
        }

        let wide = ctx.geometry.descriptor_size == 64;
        let width = if wide {
            DescriptorWidth::Wide
        } else {
            DescriptorWidth::Narrow
        };
        let block_bitmap = physical(fields, 0, width).ok_or(invalid)?;
        let inode_bitmap = physical(fields, 4, width).ok_or(invalid)?;
        let inode_table = physical(fields, 8, width).ok_or(invalid)?;
        let table_blocks = u64::from(ctx.geometry.inodes_per_group)
            .checked_mul(u64::from(ctx.geometry.inode_size))
            .ok_or(invalid)?
            / u64::from(ctx.geometry.block_size);
        let block_bits = block_bitmap..block_bitmap.checked_add(1).ok_or(invalid)?;
        let inode_bits = inode_bitmap..inode_bitmap.checked_add(1).ok_or(invalid)?;
        let table = inode_table..inode_table.checked_add(table_blocks).ok_or(invalid)?;
        let group_range = ctx.geometry.group_range(ctx.group);
        for range in [&block_bits, &inode_bits, &table] {
            if !ctx.geometry.data_range(range)
                || (!ctx.flex && (range.start < group_range.start || range.end > group_range.end))
            {
                return Err(invalid.into());
            }
        }
        if block_bitmap == inode_bitmap
            || table.contains(&block_bitmap)
            || table.contains(&inode_bitmap)
        {
            return Err(invalid.into());
        }

        let unused = halves(fields, 0x1c, wide.then_some(0x32)).ok_or(invalid)?;
        if unused > ctx.geometry.inodes_per_group {
            return Err(invalid.into());
        }
        let bitmap_checksum = halves(fields, 0x1a, wide.then_some(0x3a)).ok_or(invalid)?;
        let block_bitmap_checksum = halves(fields, 0x18, wide.then_some(0x38)).ok_or(invalid)?;
        let flags = fields.u16(0x12).ok_or(invalid)?;

        Ok(Self {
            block_bitmap,
            inode_bitmap,
            inode_table,
            unused,
            inode_uninitialized: flags & 1 != 0,
            block_uninitialized: flags & 2 != 0,
            bitmap_checksum,
            block_bitmap_checksum,
        })
    }

    pub(crate) fn allocated(&self, bytes: &[u8], query: BitmapQuery) -> Result<bool, Error> {
        let invalid = Corruption::InodeBitmap(self.inode_bitmap);
        let bitmap = bytes
            .get(..(query.inodes_per_group / 8) as usize)
            .ok_or(invalid)?;
        if !query.checked
            && let MetadataChecksums::Crc32c(seed) = query.checksums
        {
            let sum = seed.inode_bitmap(bitmap);
            let observed = if query.wide { sum } else { sum & 0xffff };
            if observed != self.bitmap_checksum {
                return Err(invalid.into());
            }
        }
        let byte = *bitmap.get((query.index / 8) as usize).ok_or(invalid)?;

        Ok(byte & (1 << (query.index % 8)) != 0)
    }
}

pub(crate) struct BitmapQuery {
    pub(crate) checksums: MetadataChecksums,
    pub(crate) inodes_per_group: u32,
    pub(crate) index: u32,
    pub(crate) wide: bool,
    pub(crate) checked: bool,
}

fn physical(bytes: Bytes<'_>, at: usize, width: DescriptorWidth) -> Option<u64> {
    let hi = match width {
        DescriptorWidth::Wide => bytes.u32(at + 0x20)?,
        DescriptorWidth::Narrow => 0,
    };

    Some(u64::from(bytes.u32(at)?) | (u64::from(hi) << 32))
}

#[derive(Clone, Copy)]
enum DescriptorWidth {
    Narrow,
    Wide,
}

fn halves(bytes: Bytes<'_>, lo: usize, hi: Option<usize>) -> Option<u32> {
    let upper = if let Some(hi) = hi { bytes.u16(hi)? } else { 0 };

    Some(u32::from(bytes.u16(lo)?) | (u32::from(upper) << 16))
}
