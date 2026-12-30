//! Chooses and takes free blocks and inodes. A group whose bitmap was never
//! written gets one that is computed from its fixed metadata.
//! Format sources: "Block Group Descriptors" and "Block and inode Bitmaps",
//! Linux ext4 documentation, read 2026-12-29.

use core::ops::Range;

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::descriptor::{BitmapQuery, Descriptor};
use crate::disk_bytes::Bytes;
use crate::inode::InodeLocation;
use crate::journal::descriptor_block;
use crate::mistake::{Mistake, planted};
use crate::{Corruption, InodeId, InodeNumber, Volume};

use super::device::{BlockWrite, Live};
use super::edit::{DescriptorEdit, Edit, put, put_split, seal, split};
use super::free::{Place, set_bits};
use super::{WritableVolume, WriteError};

/// The flags in a descriptor for a bitmap that was never written.
const INODES_UNINITIALIZED: u16 = 1;
const BLOCKS_UNINITIALIZED: u16 = 2;

/// Blocks in a row that an operation needs.
#[derive(Clone, Copy)]
pub(super) struct Wanted {
    /// The block after the file's previous extent. It is taken if it is free,
    /// also if fewer blocks than wanted follow.
    pub(super) goal: Option<u64>,
    /// The group of the inode.
    pub(super) near: u32,
    pub(super) length: u32,
}

/// What a new inode is for. This decides its group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum NewKind {
    File,
    Directory,
}

/// Free blocks that an operation takes from one group.
struct Taking<'a> {
    group: u32,
    descriptor: &'a Descriptor,
    blocks: Range<u64>,
}

/// The record of a new inode.
pub(super) struct NewRecord<'a, F> {
    pub(super) new: &'a NewInode,
    /// Starts from zeros with the generation and the extra size.
    pub(super) apply: F,
    pub(super) budget: &'a mut Budget,
}

/// An inode that the operation took. Its record still has the old bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NewInode {
    pub(super) id: InodeId,
    location: InodeLocation,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Takes the wanted blocks, or as many as the best place has. The caller
    /// changes the totals once, at the end of the operation.
    pub(super) fn allocate(
        &mut self,
        wanted: Wanted,
        budget: &mut Budget,
    ) -> Result<Range<u64>, WriteError> {
        if let Some(goal) = wanted.goal.filter(|&goal| self.may_start_at(goal)) {
            let group = self.space.group_of(goal);
            let descriptor = self.load_free_map(group, budget)?;
            let start = self.reader.sb.geometry.group_range(group).start;
            let found = usize::try_from(goal - start)
                .ok()
                .map(|at| run_at(&self.scratch, at, wanted.length));
            if let Some(length) = found.filter(|&length| length > 0) {
                let blocks = goal..goal + u64::from(length);
                let taking = Taking {
                    group,
                    descriptor: &descriptor,
                    blocks,
                };
                return self.take(taking, budget);
            }
        }

        let group = self
            .space
            .group_with_blocks(wanted.near, wanted.length)
            .ok_or(WriteError::NoSpace)?;
        let descriptor = self.load_free_map(group, budget)?;
        let start = self.reader.sb.geometry.group_range(group).start;
        // The descriptor counts a usable block, so its bitmap must have one.
        let run = first_run(&self.scratch, wanted.length).ok_or(WriteError::Corrupted(
            Corruption::BlockBitmap(descriptor.block_bitmap),
        ))?;

        let blocks = start + run.start..start + run.end;
        let taking = Taking {
            group,
            descriptor: &descriptor,
            blocks,
        };
        self.take(taking, budget)
    }

    /// False also at the end of the volume.
    fn may_start_at(&self, block: u64) -> bool {
        block < self.reader.sb.geometry.block_count
            && self.space.usable(self.space.group_of(block)) > 0
    }

    /// Fills the scratch block with the bitmap of a group. Blocks that wait and
    /// bits behind the group are set, so every clear bit can be taken.
    fn load_free_map(&mut self, group: u32, budget: &mut Budget) -> Result<Descriptor, WriteError> {
        let descriptor = self
            .reader
            .descriptor(group, budget)
            .map_err(WriteError::from_read)?;
        if descriptor.block_uninitialized {
            let free = self
                .reader
                .compute_block_bitmap((group, self.per_flex), (&mut self.scratch, budget))?;
            // Nothing in such a group can wait.
            if free != self.space.usable(group) {
                let block = descriptor_block(&self.reader.sb.geometry, group);
                return Err(WriteError::Corrupted(Corruption::Descriptor(block)));
            }
            return Ok(descriptor);
        }

        let damage = WriteError::Corrupted(Corruption::BlockBitmap(descriptor.block_bitmap));
        let place = Block {
            physical: descriptor.block_bitmap,
            kind: BlockKind::BlockBitmap(group),
        };
        let seed = self.reader.metadata_seed()?;
        let slot = self
            .reader
            .visit(place, budget)
            .map_err(WriteError::from_read)?;
        let geometry = &self.reader.sb.geometry;
        let bytes = self
            .reader
            .cache
            .bytes(slot, geometry.block_bytes())
            .map_err(WriteError::from_read)?;
        let covered = usize::try_from(geometry.blocks_per_group / 8)
            .ok()
            .and_then(|length| bytes.get(..length))
            .ok_or(damage)?;
        if seed.block_bitmap(covered) != descriptor.block_bitmap_checksum {
            return Err(damage);
        }
        self.scratch.copy_from_slice(bytes);

        let own = geometry.group_range(group);
        for blocks in self.space.waiting_in(&own) {
            fill_bits(
                &mut self.scratch,
                blocks.start - own.start..blocks.end - own.start,
            );
        }
        fill_behind(&mut self.scratch, own.end - own.start);

        Ok(descriptor)
    }

    /// Marks free blocks as used. The scratch block has the map of the group.
    /// Every block that an operation gets comes from here.
    fn take(&mut self, taking: Taking<'_>, budget: &mut Budget) -> Result<Range<u64>, WriteError> {
        let Taking {
            group,
            descriptor,
            blocks,
        } = taking;
        let damage = Corruption::BlockBitmap(descriptor.block_bitmap);
        let refused = WriteError::Corrupted(damage);
        let count = u32::try_from(blocks.end - blocks.start).map_err(|_| refused)?;
        let place = Place {
            group,
            blocks: blocks.clone(),
            owner: damage,
        };
        self.check_place(place, budget)?;
        // Only a wrong bitmap calls a block free that the operation has read, or
        // whose bytes it keeps. A block with an image waits for a checkpoint. The
        // free blocks can also be fewer than the bitmap shows.
        let in_use = self.reader.is_known_metadata(&blocks)
            || self.old_tail.is_some_and(|tail| blocks.contains(&tail));
        if in_use || count > self.space.usable(group) {
            return Err(refused);
        }

        let geometry = &self.reader.sb.geometry;
        let first = geometry.group_range(group).start;
        let covered = usize::try_from(geometry.blocks_per_group / 8).map_err(|_| refused)?;
        let seed = self.reader.metadata_seed()?;
        let bitmap = if descriptor.block_uninitialized {
            let bitmap = self.reader.create_block(descriptor.block_bitmap, damage)?;
            bitmap.copy_from_slice(&self.scratch);
            bitmap
        } else {
            self.reader.edit(Edit {
                block: Block {
                    physical: descriptor.block_bitmap,
                    kind: BlockKind::BlockBitmap(group),
                },
                valid: |bytes: &[u8]| {
                    bytes.get(..covered).map(|bits| seed.block_bitmap(bits))
                        == Some(descriptor.block_bitmap_checksum)
                },
                damage,
                budget: &mut *budget,
            })?
        };
        set_bits(bitmap, blocks.start - first..blocks.end - first).ok_or(refused)?;
        let sum = bitmap
            .get(..covered)
            .map(|bits| seed.block_bitmap(bits))
            .ok_or(refused)?;

        self.reader.edit_descriptor(DescriptorEdit {
            group,
            apply: |raw: &mut [u8]| {
                if !planted(Mistake::KeepGroupCountOfTaken) {
                    let free = split(raw, [0x0c, 0x2c])?.checked_sub(count)?;
                    put_split(raw, [0x0c, 0x2c], free)?;
                }
                if !planted(Mistake::KeepUninitialized) {
                    clear_flag(raw, BLOCKS_UNINITIALIZED)?;
                }
                if planted(Mistake::NoBitmapChecksum) {
                    return Some(());
                }
                put_split(raw, [0x18, 0x38], sum)
            },
            budget,
        })?;
        self.space.take(group, count)?;

        Ok(blocks)
    }

    /// Takes a free inode for a new file in a directory of the group `near`. The
    /// caller changes the totals, and writes the record with
    /// [`Self::write_new_inode`].
    pub(super) fn allocate_inode(
        &mut self,
        (near, kind): (u32, NewKind),
        budget: &mut Budget,
    ) -> Result<NewInode, WriteError> {
        let group = match kind {
            NewKind::File => self.space.group_for_file(near),
            NewKind::Directory => self.space.group_for_directory(near),
        }
        .ok_or(WriteError::NoSpace)?;
        let descriptor = self
            .reader
            .descriptor(group, budget)
            .map_err(WriteError::from_read)?;
        let index = self.take_inode_bit((group, &descriptor, kind), budget)?;
        self.space.take_inode(group);

        let geometry = &self.reader.sb.geometry;
        let per_group = geometry.inodes_per_group;
        let number = InodeNumber(group * per_group + index + 1);
        let byte = u64::from(index) * u64::from(geometry.inode_size);
        let size = u64::from(geometry.block_size);
        let damage = WriteError::Corrupted(Corruption::Inode(number.0));
        let location = InodeLocation {
            block: descriptor.inode_table + byte / size,
            offset: usize::try_from(byte % size).map_err(|_| damage)?,
        };
        // Records in the unused part hold bytes of anything.
        let used = !descriptor.inode_uninitialized && index < per_group - descriptor.unused;
        let generation = if used {
            self.reader
                .old_generation(location, budget)?
                .wrapping_add(1)
        } else {
            1
        };

        Ok(NewInode {
            id: InodeId {
                number,
                generation: generation.max(1),
            },
            location,
        })
    }

    /// Marks the first free inode of a group as used, and returns its place in
    /// the group.
    fn take_inode_bit(
        &mut self,
        (group, descriptor, kind): (u32, &Descriptor, NewKind),
        budget: &mut Budget,
    ) -> Result<u32, WriteError> {
        let geometry = &self.reader.sb.geometry;
        let per_group = geometry.inodes_per_group;
        let reserved = reserved_inodes(geometry.first_unreserved_inode, (group, per_group));
        let wrong_count =
            WriteError::Corrupted(Corruption::Descriptor(descriptor_block(geometry, group)));
        let covered = (per_group / 8) as usize;
        let checksums = self.reader.sb.checksums;
        let seed = self.reader.metadata_seed()?;
        let damage = Corruption::InodeBitmap(descriptor.inode_bitmap);
        let refused = WriteError::Corrupted(damage);
        let bitmap = if descriptor.inode_uninitialized {
            if self.space.free_inodes(group) != per_group.saturating_sub(reserved) {
                return Err(wrong_count);
            }
            let bitmap = self.reader.create_block(descriptor.inode_bitmap, damage)?;
            fill_bits(bitmap, 0..u64::from(reserved));
            fill_behind(bitmap, u64::from(per_group));
            bitmap
        } else {
            self.reader.edit(Edit {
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
                                index: 0,
                                wide: true,
                                checked: false,
                            },
                        )
                        .is_ok()
                },
                damage,
                budget: &mut *budget,
            })?
        };
        let bits = bitmap.get_mut(..covered).ok_or(refused)?;
        let index = first_run(bits, 1)
            .and_then(|run| u32::try_from(run.start).ok())
            .ok_or(refused)?;
        // Inodes leave the unused part in order, so the first free one is at most
        // at its start.
        let used = if descriptor.inode_uninitialized {
            reserved
        } else {
            per_group - descriptor.unused
        };
        if index > used.max(reserved) {
            return Err(refused);
        }
        set_bits(bits, u64::from(index)..u64::from(index) + 1).ok_or(refused)?;
        let sum = seed.inode_bitmap(bits);
        if !self.reader.sb.visible(group * per_group + index + 1) {
            return Err(refused);
        }

        let unused = (per_group - used).min(per_group - index - 1);
        self.reader.edit_descriptor(DescriptorEdit {
            group,
            apply: |raw: &mut [u8]| {
                let free = split(raw, [0x0e, 0x2e])?.checked_sub(1)?;
                put_split(raw, [0x0e, 0x2e], free)?;
                if kind == NewKind::Directory {
                    let directories = split(raw, [0x10, 0x30])?.checked_add(1)?;
                    put_split(raw, [0x10, 0x30], directories)?;
                }
                if !planted(Mistake::KeepUnusedInodes) {
                    put_split(raw, [0x1c, 0x32], unused)?;
                }
                clear_flag(raw, INODES_UNINITIALIZED)?;
                put_split(raw, [0x1a, 0x3a], sum)
            },
            budget,
        })?;

        Ok(index)
    }

    /// Writes the whole record of a new inode.
    pub(super) fn write_new_inode<F>(&mut self, record: NewRecord<'_, F>) -> Result<(), WriteError>
    where
        F: FnOnce(&mut [u8]) -> Option<()>,
    {
        let NewRecord { new, apply, budget } = record;
        let NewInode { id, location } = *new;
        let extra = self.new_extra;
        let size = usize::from(self.reader.sb.geometry.inode_size);
        let damage = Corruption::Inode(id.number.0);
        let seed = self
            .reader
            .metadata_seed()?
            .inode(id.number.0, id.generation);
        let table = self.reader.edit(Edit {
            block: Block {
                physical: location.block,
                kind: BlockKind::InodeTable,
            },
            valid: |_: &[u8]| true,
            damage,
            budget,
        })?;

        table
            .get_mut(location.offset..)
            .and_then(|bytes| bytes.get_mut(..size))
            .and_then(|record| {
                record.fill(0);
                put(record, 0x64, id.generation.to_le_bytes())?;
                put(record, 0x80, extra.to_le_bytes())?;
                apply(record)?;
                seal(record, seed, extra)
            })
            .ok_or(WriteError::Corrupted(damage))
    }
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Computes the block bitmap of a group that has only fixed metadata: its
    /// copies of the superblock and the descriptors, and what its flexible group
    /// keeps in it. Returns the number of free blocks.
    fn compute_block_bitmap(
        &mut self,
        (group, per_flex): (u32, u32),
        (bitmap, budget): (&mut [u8], &mut Budget),
    ) -> Result<u32, WriteError> {
        bitmap.fill(0);
        let geometry = &self.sb.geometry;
        let own = geometry.group_range(group);
        let copies = geometry.copies_in(group);
        let table_blocks = geometry.table_blocks();
        let mut mark = |blocks: Range<u64>| {
            let start = blocks.start.max(own.start);
            let end = blocks.end.min(own.end);
            if start < end {
                fill_bits(bitmap, start - own.start..end - own.start);
            }
        };
        mark(copies);
        self.each_in_flexible_group((group, per_flex, budget), |_, descriptor| {
            if !planted(Mistake::ForgetFlexibleGroup) {
                mark(descriptor.block_bitmap..descriptor.block_bitmap + 1);
                mark(descriptor.inode_bitmap..descriptor.inode_bitmap + 1);
                mark(descriptor.inode_table..descriptor.inode_table + table_blocks);
            }
            Ok(())
        })?;
        fill_behind(bitmap, own.end - own.start);

        let free: u32 = bitmap.iter().map(|byte| byte.count_zeros()).sum();
        Ok(free)
    }

    /// The generation in the record of a free inode.
    fn old_generation(
        &mut self,
        location: InodeLocation,
        budget: &mut Budget,
    ) -> Result<u32, WriteError> {
        let place = Block {
            physical: location.block,
            kind: BlockKind::InodeTable,
        };
        let slot = self.visit(place, budget).map_err(WriteError::from_read)?;

        self.inode_bytes(slot, location)
            .and_then(|record| Bytes(record).u32(0x64))
            .ok_or(WriteError::Device)
    }
}

/// The inodes at the start of a group that have fixed numbers. Small groups can be
/// full of them.
pub(super) fn reserved_inodes(first_unreserved: u32, (group, per_group): (u32, u32)) -> u32 {
    (first_unreserved - 1)
        .saturating_sub(group * per_group)
        .min(per_group)
}

fn clear_flag(raw: &mut [u8], flag: u16) -> Option<()> {
    let flags = Bytes(raw).u16(0x12)?;

    put(raw, 0x12, (flags & !flag).to_le_bytes())
}

/// Sets bits that may be set already.
fn fill_bits(bitmap: &mut [u8], bits: Range<u64>) {
    for index in bits {
        let byte = usize::try_from(index / 8)
            .ok()
            .and_then(|index| bitmap.get_mut(index));
        if let Some(byte) = byte {
            *byte |= 1 << (index % 8);
        }
    }
}

/// Sets all bits from `length` to the end of the block. They stand for nothing.
fn fill_behind(bitmap: &mut [u8], length: u64) {
    let end = bitmap.len() as u64 * 8;
    fill_bits(bitmap, length..end);
}

/// The number of clear bits from `start` on, at most `most`.
fn run_at(bitmap: &[u8], start: usize, most: u32) -> u32 {
    let clear = (start..)
        .map_while(|index| bitmap.get(index / 8).map(|byte| byte & (1 << (index % 8))))
        .take(most as usize)
        .take_while(|&bit| bit == 0)
        .count();

    u32::try_from(clear).unwrap_or(most)
}

/// The first clear bits of the wanted length, else the longest ones.
fn first_run(bitmap: &[u8], wanted: u32) -> Option<Range<u64>> {
    let mut longest: Option<(usize, u32)> = None;
    let mut at = 0;
    while let Some(&byte) = bitmap.get(at / 8) {
        if byte == 0xff && at.is_multiple_of(8) {
            at += 8;
            continue;
        }
        let length = run_at(bitmap, at, wanted);
        if length == 0 {
            at += 1;
            continue;
        }
        if longest.is_none_or(|(_, most)| length > most) {
            longest = Some((at, length));
        }
        if length == wanted {
            break;
        }
        at += length as usize;
    }

    longest.map(|(start, length)| start as u64..start as u64 + u64::from(length))
}
