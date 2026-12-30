//! Frees blocks, inodes, and attribute blocks. Damage must not spread, so each
//! block is checked against all fixed metadata before it changes.
//! Format sources: "Block Group Descriptors", "Block and inode Bitmaps", and
//! "Extended Attributes", Linux ext4 documentation, read 2026-12-29.

use core::ops::Range;

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::descriptor::{BitmapQuery, Descriptor};
use crate::disk_bytes::Bytes;
use crate::features::RESIZE_INODE;
use crate::inode::{InodeContext, InodeLocation, Names};
use crate::journal::{Locations, descriptor_block};
use crate::mistake::{Mistake, planted};
use crate::{Corruption, Error, Inode, InodeNumber, Kind, Volume};

use super::device::{BlockWrite, Live};
use super::edit::{DescriptorEdit, Edit, RecordEdit, put, put_split, split};
use super::space::{Contents, Freed};
use super::superblock::Change;
use super::{WritableVolume, WriteError};

/// Holds the blocks that let the volume grow.
pub(super) const RESIZE: InodeNumber = InodeNumber(7);

/// The inode that an operation works on, and the visits that it has left.
pub(super) struct Work<'a> {
    pub(super) inode: &'a Inode,
    pub(super) budget: &'a mut Budget,
}

/// Fixed metadata that neither the geometry nor a group descriptor names.
pub(super) struct Fixed<'a> {
    /// Groups in one flexible group.
    pub(super) per_flex: u32,
    pub(super) journal: &'a Locations,
    pub(super) orphan_file: Option<&'a Locations>,
    /// The block with the pointers of the resize inode, or 0.
    pub(super) resize: u64,
}

/// Blocks of one group that an operation is about to write or to take.
pub(super) struct Place {
    pub(super) group: u32,
    pub(super) blocks: Range<u64>,
    /// What named the blocks.
    pub(super) owner: Corruption,
}

/// Blocks of one group that will be freed, written, or taken.
struct Target<'a> {
    group: u32,
    /// Those of other groups are skipped.
    blocks: &'a [Freed],
    fixed: Fixed<'a>,
    /// What named the blocks.
    owner: Corruption,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Marks the blocks that the operation frees in the bitmaps, the
    /// descriptors, and the superblock.
    pub(super) fn mark_free(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        let mut last = None;
        while let Some(group) = self.space.next_group(last) {
            self.mark_group(group, work)?;
            last = Some(group);
        }

        Ok(self
            .reader
            .edit_superblock(Change::Totals(self.space.totals()))?)
    }

    fn mark_group(&mut self, group: u32, work: &mut Work<'_>) -> Result<(), WriteError> {
        let target = Target {
            group,
            blocks: self.space.operation(),
            fixed: Fixed {
                per_flex: self.per_flex,
                journal: self.log.locations(),
                orphan_file: self.orphans.locations(),
                resize: self.resize,
            },
            owner: work.inode.corrupt(),
        };
        let descriptor = self.reader.outside_metadata(&target, work.budget)?;
        self.reader.has_bitmap(group, &descriptor)?;
        self.check_freed(work.inode.corrupt())?;
        let geometry = &self.reader.sb.geometry;
        let first = geometry.group_range(group);
        let damage = Corruption::BlockBitmap(descriptor.block_bitmap);
        let bits = usize::try_from(geometry.blocks_per_group / 8)
            .map_err(|_| WriteError::Corrupted(damage))?;
        let seed = self.reader.metadata_seed()?;
        let bitmap = self.reader.edit(Edit {
            block: Block {
                physical: descriptor.block_bitmap,
                kind: BlockKind::BlockBitmap(group),
            },
            valid: |bytes: &[u8]| {
                bytes.get(..bits).map(|bits| seed.block_bitmap(bits))
                    == Some(descriptor.block_bitmap_checksum)
            },
            damage,
            budget: work.budget,
        })?;
        let mut count = 0;
        for freed in self.space.operation() {
            let range = freed.range();
            if first.contains(&range.start) {
                clear_bits(bitmap, range.start - first.start..range.end - first.start)
                    .ok_or(WriteError::Corrupted(damage))?;
                count += freed.length;
            }
        }
        let sum = bitmap
            .get(..bits)
            .map(|bits| seed.block_bitmap(bits))
            .ok_or(WriteError::Corrupted(damage))?;

        self.reader.edit_descriptor(DescriptorEdit {
            group,
            apply: |raw: &mut [u8]| {
                let free = split(raw, [0x0c, 0x2c])?
                    .checked_add(count)
                    .filter(|&free| u64::from(free) <= first.end - first.start)?;
                if !planted(Mistake::KeepGroupCount) {
                    put_split(raw, [0x0c, 0x2c], free)?;
                }
                if planted(Mistake::NoBitmapChecksum) {
                    return Some(());
                }
                put_split(raw, [0x18, 0x38], sum)
            },
            budget: work.budget,
        })
    }

    /// Checks that no freed block with bytes of a file is metadata. Else the file
    /// names one of its own blocks twice, or a block of another one. Metadata that
    /// the operation reads later needs another check.
    pub(super) fn check_freed(&self, owner: Corruption) -> Result<(), WriteError> {
        for freed in self.space.operation() {
            if freed.contents == Contents::Data {
                self.check_no_metadata(&freed.range(), owner)?;
            }
        }

        Ok(())
    }

    /// Checks one block that the operation writes in its place. A block that is
    /// free, also in this operation, has a second owner in the file.
    pub(super) fn check_written(
        &mut self,
        block: u64,
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        self.check_owned(&(block..block.saturating_add(1)), work)
    }

    /// Checks blocks of a file whose bytes change in place. None can be metadata.
    pub(super) fn check_data(
        &mut self,
        blocks: &Range<u64>,
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        self.check_owned(blocks, work)?;

        self.check_no_metadata(blocks, work.inode.corrupt())
    }

    /// The last check before bytes of a file go to the disk. The operation can
    /// have read or changed a node or a directory in one of these blocks, if a
    /// bitmap or the file is wrong.
    pub(super) fn check_no_metadata(
        &self,
        blocks: &Range<u64>,
        owner: Corruption,
    ) -> Result<(), WriteError> {
        if self.reader.is_known_metadata(blocks) {
            return Err(WriteError::Corrupted(owner));
        }

        Ok(())
    }

    /// Checks blocks that the inode has, in every group that they lie in.
    fn check_owned(&mut self, blocks: &Range<u64>, work: &mut Work<'_>) -> Result<(), WriteError> {
        let owner = work.inode.corrupt();
        if blocks.is_empty() || self.space.waits(blocks).is_some() {
            return Err(WriteError::Corrupted(owner));
        }

        let mut start = blocks.start;
        while start < blocks.end {
            let group = self.space.group_of(start);
            let end = self
                .reader
                .sb
                .geometry
                .group_range(group)
                .end
                .min(blocks.end);
            // Only a block outside the volume lies behind its group.
            if end <= start {
                return Err(WriteError::Corrupted(owner));
            }
            let place = Place {
                group,
                blocks: start..end,
                owner,
            };
            let descriptor = self.check_place(place, work.budget)?;
            self.reader.has_bitmap(group, &descriptor)?;
            start = end;
        }

        Ok(())
    }

    /// Refuses blocks outside the volume and blocks of fixed metadata. Returns
    /// the descriptor of the group.
    pub(super) fn check_place(
        &mut self,
        place: Place,
        budget: &mut Budget,
    ) -> Result<Descriptor, WriteError> {
        let Place {
            group,
            blocks,
            owner,
        } = place;
        // At most one group.
        let length = u32::try_from(blocks.end.saturating_sub(blocks.start))
            .map_err(|_| WriteError::Corrupted(owner))?;
        let target = Target {
            group,
            blocks: &[Freed {
                start: blocks.start,
                length,
                contents: Contents::Metadata,
            }],
            fixed: Fixed {
                per_flex: self.per_flex,
                journal: self.log.locations(),
                orphan_file: self.orphans.locations(),
                resize: self.resize,
            },
            owner,
        };

        self.reader.outside_metadata(&target, budget)
    }

    /// Frees an inode without blocks in its tree, and its attribute block.
    pub(super) fn free_inode(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        let inode = work.inode;
        if inode.attribute_block != 0 {
            self.release_attributes(work)?;
        }

        self.clear_inode_bit(work)?;
        self.mark_free(work)?;

        self.reader.edit_inode(RecordEdit {
            inode,
            apply: |record: &mut [u8]| {
                let generation: [u8; 4] = Bytes(record).array(0x64)?;
                let extra: [u8; 2] = Bytes(record).array(0x80)?;
                record.fill(0);
                put(record, 0x64, generation)?;
                put(record, 0x80, extra)
            },
            budget: work.budget,
        })
    }

    fn clear_inode_bit(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        let number = work.inode.id.number.0;
        let per_group = self.reader.sb.geometry.inodes_per_group;
        let group = (number - 1) / per_group;
        let index = (number - 1) % per_group;
        let descriptor = self
            .reader
            .descriptor(group, work.budget)
            .map_err(WriteError::from_read)?;
        let bits = (per_group / 8) as usize;
        let checksums = self.reader.sb.checksums;
        let seed = self.reader.metadata_seed()?;
        let damage = Corruption::InodeBitmap(descriptor.inode_bitmap);
        let bitmap = self.reader.edit(Edit {
            block: Block {
                physical: descriptor.inode_bitmap,
                kind: BlockKind::InodeBitmap(group),
            },
            valid: |bytes: &[u8]| {
                descriptor
                    .allocated(
                        bytes,
                        BitmapQuery {
                            checksums,
                            inodes_per_group: per_group,
                            index,
                            wide: true,
                            checked: false,
                        },
                    )
                    .is_ok()
            },
            damage,
            budget: work.budget,
        })?;
        clear_bits(bitmap, u64::from(index)..u64::from(index) + 1)
            .ok_or(WriteError::Corrupted(damage))?;
        let sum = bitmap
            .get(..bits)
            .map(|bits| seed.inode_bitmap(bits))
            .ok_or(WriteError::Corrupted(damage))?;

        let directory = work.inode.metadata.kind == Kind::Directory;
        self.reader.edit_descriptor(DescriptorEdit {
            group,
            apply: |raw: &mut [u8]| {
                let free = split(raw, [0x0e, 0x2e])?
                    .checked_add(1)
                    .filter(|&free| free <= per_group)?;
                put_split(raw, [0x0e, 0x2e], free)?;
                if directory && !planted(Mistake::KeepDirectoryCount) {
                    let directories = split(raw, [0x10, 0x30])?.checked_sub(1)?;
                    put_split(raw, [0x10, 0x30], directories)?;
                }
                put_split(raw, [0x1a, 0x3a], sum)
            },
            budget: work.budget,
        })?;
        self.space.free_inode(group);

        Ok(())
    }

    /// Frees the attribute block with its last user, else lowers its count.
    fn release_attributes(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        let block = work.inode.attribute_block;
        self.check_written(block, work)?;

        let seed = self.reader.metadata_seed()?;
        let damage = Corruption::AttributeBlock(block);
        let place = Block {
            physical: block,
            kind: BlockKind::Attribute,
        };
        let slot = self
            .reader
            .visit(place, work.budget)
            .map_err(WriteError::from_read)?;
        let size = self.reader.sb.geometry.block_bytes();
        let bytes = self
            .reader
            .cache
            .bytes(slot, size)
            .map_err(WriteError::from_read)?;
        let valid = |bytes: &[u8]| {
            seed.attribute_block(block, bytes)
                .is_some_and(|sum| Bytes(bytes).u32(0x10) == Some(sum))
        };
        let users = Bytes(bytes)
            .u32(4)
            .filter(|&users| users > 0 && valid(bytes))
            .ok_or(WriteError::Corrupted(damage))?;
        if users == 1 || planted(Mistake::FreeSharedAttributes) {
            return self.space.free(Freed {
                start: block,
                length: 1,
                contents: Contents::Metadata,
            });
        }

        let image = self.reader.edit(Edit {
            block: place,
            valid,
            damage,
            budget: work.budget,
        })?;
        put(image, 4, (users - 1).to_le_bytes())
            .and_then(|()| {
                let sum = seed.attribute_block(block, image)?;
                put(image, 0x10, sum.to_le_bytes())
            })
            .ok_or(WriteError::Corrupted(damage))
    }
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Refuses a group that never had a block of a file. Its bitmap is not valid.
    fn has_bitmap(&self, group: u32, descriptor: &Descriptor) -> Result<(), WriteError> {
        if descriptor.block_uninitialized {
            let block = descriptor_block(&self.sb.geometry, group);
            return Err(WriteError::Corrupted(Corruption::Descriptor(block)));
        }

        Ok(())
    }

    /// Refuses blocks outside the volume and blocks of fixed metadata. Returns
    /// the descriptor of the group.
    fn outside_metadata(
        &mut self,
        target: &Target<'_>,
        budget: &mut Budget,
    ) -> Result<Descriptor, WriteError> {
        let Target {
            group,
            blocks,
            ref fixed,
            owner,
        } = *target;
        let refused = WriteError::Corrupted(owner);
        let geometry = &self.sb.geometry;
        if !blocks
            .iter()
            .all(|freed| geometry.data_range(&freed.range()))
        {
            return Err(refused);
        }
        let own = geometry.group_range(group);
        let ranges = || {
            blocks
                .iter()
                .map(Freed::range)
                .filter(|range| own.contains(&range.start))
        };
        for range in ranges() {
            if range.contains(&fixed.resize)
                || fixed.journal.intersects(&range)
                || fixed
                    .orphan_file
                    .is_some_and(|file| file.intersects(&range))
            {
                return Err(refused);
            }
        }

        let table_blocks = geometry.table_blocks();
        let mut found = None;
        self.each_in_flexible_group((group, fixed.per_flex, budget), |other, descriptor| {
            let table = descriptor.inode_table..descriptor.inode_table + table_blocks;
            for range in ranges() {
                if range.contains(&descriptor.block_bitmap)
                    || range.contains(&descriptor.inode_bitmap)
                    || (range.start < table.end && table.start < range.end)
                {
                    return Err(refused);
                }
            }
            if other == group {
                found = Some(descriptor);
            }
            Ok(())
        })?;

        found.ok_or(refused)
    }

    /// Reads the descriptors of all groups in the flexible group of `group`. At
    /// most 64 groups have them in at most four blocks.
    pub(super) fn each_in_flexible_group(
        &mut self,
        (group, per_flex, budget): (u32, u32, &mut Budget),
        mut each: impl FnMut(u32, Descriptor) -> Result<(), WriteError>,
    ) -> Result<(), WriteError> {
        let first = group / per_flex * per_flex;
        let end = first
            .saturating_add(per_flex)
            .min(self.sb.geometry.group_count);
        let mut loaded = None;
        for other in first..end {
            let physical = descriptor_block(&self.sb.geometry, other);
            let slot = match loaded {
                Some((block, slot)) if block == physical => slot,
                _ => self
                    .visit(
                        Block {
                            physical,
                            kind: BlockKind::Descriptor,
                        },
                        budget,
                    )
                    .map_err(WriteError::from_read)?,
            };
            loaded = Some((physical, slot));
            let descriptor = self
                .descriptor_in(slot, other)
                .map_err(WriteError::from_read)?;
            each(other, descriptor)?;
        }

        Ok(())
    }

    /// The block with the pointers of the resize inode, or 0.
    pub(super) fn resize_block(&mut self) -> Result<u64, Error> {
        if self.sb.info.features.compatible & RESIZE_INODE == 0 {
            return Ok(0);
        }
        let mut budget = Budget::new();
        let table = self.descriptor(0, &mut budget)?.inode_table;
        let geometry = &self.sb.geometry;
        let byte = u64::from(RESIZE.0 - 1) * u64::from(geometry.inode_size);
        let size = u64::from(geometry.block_size);
        let damage = Corruption::Inode(RESIZE.0);
        let location = InodeLocation {
            block: table + byte / size,
            offset: usize::try_from(byte % size).map_err(|_| damage)?,
        };
        let slot = self.visit(
            Block {
                physical: location.block,
                kind: BlockKind::InodeTable,
            },
            &mut budget,
        )?;
        let record = self.inode_bytes(slot, location).ok_or(damage)?;
        let inode = Inode::parse(
            record,
            InodeContext {
                mount: self.mount,
                number: RESIZE,
                location,
                sb: &self.sb,
                names: Names::Required,
            },
        )?;

        // The pointers to the blocks with pointers follow 13 other fields.
        Ok(Bytes(&inode.block_field).u32(13 * 4).map_or(0, u64::from))
    }
}

/// Sets these bits. `None` if one is already set or outside the bitmap.
pub(super) fn set_bits(bitmap: &mut [u8], bits: Range<u64>) -> Option<()> {
    for index in bits {
        let index = usize::try_from(index).ok()?;
        let byte = bitmap.get_mut(index / 8)?;
        let mask = 1 << (index % 8);
        if *byte & mask != 0 {
            return None;
        }
        *byte |= mask;
    }

    Some(())
}

/// Clears these bits. `None` if one is already clear or outside the bitmap.
fn clear_bits(bitmap: &mut [u8], bits: Range<u64>) -> Option<()> {
    let end = usize::try_from(bits.end).ok()?;
    let mut at = usize::try_from(bits.start).ok()?;
    while at < end {
        let shift = at % 8;
        let count = (8 - shift).min(end - at);
        let mask = (0xff_u8 >> (8 - count)) << shift;
        let byte = bitmap.get_mut(at / 8)?;
        if *byte & mask != mask {
            return None;
        }
        *byte &= !mask;
        at += count;
    }

    Some(())
}
