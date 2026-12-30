//! Changes to single blocks and records inside the running operation. Each
//! checks the old bytes and computes the checksum of the new ones.

use core::ops::Range;

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::checksum::{InodeSeed, MetadataSeed};
use crate::disk_bytes::Bytes;
use crate::inode::InodeLocation;
use crate::journal::{descriptor_block, superblock_in};
use crate::mistake::{Mistake, planted};
use crate::superblock::SUPERBLOCK_BYTES;
use crate::{BlockRead, Corruption, Inode, SuperblockField, Volume};

use super::changed::Full;
use super::device::{BlockWrite, Live};
use super::superblock::Change;
use super::{Cause, WriteError};

pub(super) const DAMAGED_SUPERBLOCK: Cause =
    Cause::Corrupted(Corruption::Superblock(SuperblockField::Checksum));

/// Why an operation has no new superblock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SuperblockError {
    Cause(Cause),
    /// The operation needs more blocks than its credits.
    Full,
}

impl From<Cause> for SuperblockError {
    fn from(cause: Cause) -> Self {
        Self::Cause(cause)
    }
}

impl From<SuperblockError> for WriteError {
    fn from(error: SuperblockError) -> Self {
        match error {
            SuperblockError::Cause(cause) => cause.into(),
            SuperblockError::Full => Self::TooLarge,
        }
    }
}

/// One block that an operation changes.
pub(super) struct Edit<'a, V> {
    pub(super) block: Block,
    /// Whether the bytes are right before the change.
    pub(super) valid: V,
    /// The error if they are not.
    pub(super) damage: Corruption,
    pub(super) budget: &'a mut Budget,
}

/// A change to the record of an inode. `apply` returns `None` if the record is
/// too short.
pub(super) struct RecordEdit<'a, A> {
    pub(super) inode: &'a Inode,
    pub(super) apply: A,
    pub(super) budget: &'a mut Budget,
}

/// A change to the descriptor of a group. `apply` returns `None` if a count
/// leaves its range.
pub(super) struct DescriptorEdit<'a, A> {
    pub(super) group: u32,
    pub(super) apply: A,
    pub(super) budget: &'a mut Budget,
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Adds a block to the operation. The caller changes the image, and later
    /// reads see it.
    pub(super) fn edit(
        &mut self,
        edit: Edit<'_, impl FnOnce(&[u8]) -> bool>,
    ) -> Result<&mut [u8], WriteError> {
        let Edit {
            block,
            valid,
            damage,
            budget,
        } = edit;
        let slot = self.visit(block, budget).map_err(WriteError::from_read)?;
        let Self {
            cache, device, sb, ..
        } = self;
        let current = cache
            .bytes(slot, sb.geometry.block_bytes())
            .map_err(WriteError::from_read)?;
        if !valid(current) {
            return Err(WriteError::Corrupted(damage));
        }
        let image = device.changed.change(block.physical, current)?;
        // Every later read must see the change.
        cache.forget(block.physical);

        Ok(image)
    }

    /// True if one of these blocks has an image, or if the operation has read one
    /// of them as metadata. New bytes would then destroy what the operation
    /// relies on, or a replay or a checkpoint would put the image over them.
    pub(super) fn is_known_metadata(&self, blocks: &Range<u64>) -> bool {
        self.device.changed.holds(blocks) || self.cache.has_read(blocks)
    }

    /// Adds a new block of metadata to the operation. It has only zeros. The
    /// block is not known as metadata yet, unless a bitmap called one free that
    /// is in use, maybe by the tree that this operation changes.
    pub(super) fn create_block(
        &mut self,
        block: u64,
        damage: Corruption,
    ) -> Result<&mut [u8], WriteError> {
        if self.is_known_metadata(&(block..block + 1)) {
            return Err(WriteError::Corrupted(damage));
        }
        let image = self.device.changed.create(block)?;
        self.cache.forget(block);

        Ok(image)
    }

    pub(super) fn edit_inode(
        &mut self,
        edit: RecordEdit<'_, impl FnOnce(&mut [u8]) -> Option<()>>,
    ) -> Result<(), WriteError> {
        let RecordEdit {
            inode,
            apply,
            budget,
        } = edit;
        let location = inode.location;
        let size = self.sb.geometry.inode_size;
        let damage = inode.corrupt();
        let image = self.edit(Edit {
            block: Block {
                physical: location.block,
                kind: BlockKind::InodeTable,
            },
            valid: |bytes: &[u8]| {
                record(bytes, location, size).is_some_and(|record| is_sealed(record, inode))
            },
            damage,
            budget,
        })?;

        let record = image
            .get_mut(location.offset..)
            .and_then(|bytes| bytes.get_mut(..usize::from(size)))
            .ok_or(WriteError::Corrupted(damage))?;
        apply(record)
            .and_then(|()| seal(record, inode.seed?, inode.extra))
            .ok_or(WriteError::Corrupted(damage))
    }

    pub(super) fn edit_descriptor(
        &mut self,
        edit: DescriptorEdit<'_, impl FnOnce(&mut [u8]) -> Option<()>>,
    ) -> Result<(), WriteError> {
        let DescriptorEdit {
            group,
            apply,
            budget,
        } = edit;
        let geometry = &self.sb.geometry;
        let size = usize::from(geometry.descriptor_size);
        let block = descriptor_block(geometry, group);
        let row = group as usize % (geometry.block_bytes() / size);
        let raw = row * size..(row + 1) * size;
        let seed = self.metadata_seed()?;
        let damage = Corruption::Descriptor(block);
        let image = self.edit(Edit {
            block: Block {
                physical: block,
                kind: BlockKind::Descriptor,
            },
            valid: |bytes: &[u8]| {
                bytes.get(raw.clone()).is_some_and(|raw| {
                    seed.descriptor(group, raw)
                        .is_some_and(|sum| Bytes(raw).u16(0x1e) == Some(sum))
                })
            },
            damage,
            budget,
        })?;

        let raw = image.get_mut(raw).ok_or(WriteError::Corrupted(damage))?;
        apply(raw)
            .and_then(|()| {
                if planted(Mistake::NoDescriptorChecksum) {
                    return Some(());
                }
                let sum = seed.descriptor(group, raw)?;
                put(raw, 0x1e, sum.to_le_bytes())
            })
            .ok_or(WriteError::Corrupted(damage))
    }

    /// Adds a new superblock to the operation, if it differs.
    pub(super) fn edit_superblock(&mut self, change: Change) -> Result<(), SuperblockError> {
        let Self {
            cache, device, sb, ..
        } = self;
        let geometry = &sb.geometry;
        let size = geometry.block_bytes();
        let current = cache.spare(size).map_err(|_| Cause::Device)?;
        device
            .read(
                geometry.first_data_block * u64::from(geometry.block_size),
                current,
            )
            .map_err(|_| Cause::Device)?;
        let home = superblock_in(current, geometry).map_err(|_| DAMAGED_SUPERBLOCK)?;
        if !home.checksum_matches() {
            return Err(DAMAGED_SUPERBLOCK.into());
        }
        if change.is_done(&home) {
            return Ok(());
        }

        let block = device
            .changed
            .change(geometry.first_data_block, current)
            .map_err(|Full| SuperblockError::Full)?;
        let offset = if size == SUPERBLOCK_BYTES {
            0
        } else {
            SUPERBLOCK_BYTES
        };
        let record = block
            .get_mut(offset..)
            .and_then(<[u8]>::first_chunk_mut)
            .ok_or(DAMAGED_SUPERBLOCK)?;
        change.apply(record);

        Ok(())
    }

    /// Every volume that is opened for writing has metadata checksums.
    pub(super) fn metadata_seed(&self) -> Result<MetadataSeed, WriteError> {
        self.sb
            .checksums
            .seed()
            .ok_or(WriteError::from(DAMAGED_SUPERBLOCK))
    }
}

fn record(block: &[u8], location: InodeLocation, inode_size: u16) -> Option<&[u8]> {
    block.get(location.offset..)?.get(..usize::from(inode_size))
}

/// True if the record has the checksum of this inode and generation.
fn is_sealed(record: &[u8], inode: &Inode) -> bool {
    let stored = Bytes(record);
    let sum = inode
        .seed
        .and_then(|seed| seed.record(record, inode.extra))
        .map(u32::to_le_bytes);

    sum.is_some_and(|[a, b, c, d]| {
        stored.array(0x7c) == Some([a, b]) && stored.array(0x82) == Some([c, d])
    })
}

/// Computes the record's checksum again. The extra size covers its high half,
/// because every inode that changes has room for complete times.
pub(super) fn seal(record: &mut [u8], seed: InodeSeed, extra: u16) -> Option<()> {
    if planted(Mistake::NoInodeChecksum) {
        return Some(());
    }
    let sum = seed.record(record, extra)?;

    put_split(record, [0x7c, 0x82], sum)
}

/// Writes the two 16-bit halves of a field.
pub(super) fn put_split(record: &mut [u8], [low, high]: [usize; 2], value: u32) -> Option<()> {
    let [a, b, c, d] = value.to_le_bytes();
    put(record, low, [a, b])?;

    put(record, high, [c, d])
}

pub(super) fn split(record: &[u8], [low, high]: [usize; 2]) -> Option<u32> {
    let [a, b] = Bytes(record).array(low)?;
    let [c, d] = Bytes(record).array(high)?;

    Some(u32::from_le_bytes([a, b, c, d]))
}

pub(super) fn put<const N: usize>(record: &mut [u8], at: usize, bytes: [u8; N]) -> Option<()> {
    record
        .get_mut(at..)?
        .first_chunk_mut()
        .map(|field| *field = bytes)
}
