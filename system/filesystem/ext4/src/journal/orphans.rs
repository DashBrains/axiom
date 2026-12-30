//! Reads the orphan file in bounded steps.

use alloc::vec::Vec;
use core::mem;

use crate::checksum::InodeSeed;
use crate::descriptor::BitmapQuery;
use crate::disk_bytes::Bytes;
use crate::{BlockRead, Corruption};

use super::locations::{
    ExtentFile, Groups, InodeRecord, Locations, TreeRead, TreeWalk, descriptor_block, read_inode,
};
use super::{MAX_ORPHANS, Refusal, VISITS, read_block};

/// Starts the tail of each block.
pub(crate) const ORPHAN_MAGIC: u32 = 0x0b10_ca04;
/// The largest orphan file.
const MAX_BLOCKS: u16 = 512;

pub(super) struct OrphanCheck {
    invalid: Refusal,
    number: u32,
    seed: InodeSeed,
    entries: Vec<OrphanEntry>,
    stage: Stage,
}

enum Stage {
    Tree(TreeWalk),
    /// The logical blocks from this one on are not checked yet.
    Blocks(Locations, u32),
}

/// An orphan file with a valid tree and valid blocks.
pub(crate) struct OrphanPlaces {
    /// The inode of the file itself.
    pub(crate) number: u32,
    pub(crate) seed: InodeSeed,
    pub(crate) locations: Locations,
    /// The places in use, in rising order.
    pub(crate) entries: Vec<OrphanEntry>,
}

/// One place of the orphan file that is in use.
#[derive(Clone, Copy)]
pub(crate) struct OrphanEntry {
    pub(crate) place: u32,
    pub(crate) inode: u32,
}

impl OrphanCheck {
    /// Reads the inode with this number.
    pub(super) fn new(
        device: &mut impl BlockRead,
        file: OrphanFile<'_>,
        block: &mut [u8],
    ) -> Result<Self, Refusal> {
        let OrphanFile { groups, number } = file;
        let sb = groups.sb;
        let geo = &sb.geometry;
        let invalid = Refusal::Metadata(Corruption::Inode(number));
        if !(geo.first_unreserved_inode..=geo.inode_count).contains(&number) {
            return Err(invalid);
        }

        let group = (number - 1) / geo.inodes_per_group;
        let index = (number - 1) % geo.inodes_per_group;
        read_block(device, descriptor_block(geo, group), block)?;
        let descriptor = groups.descriptor_at(group, block)?.descriptor;
        read_block(device, descriptor.inode_bitmap, block)?;
        let allocated = descriptor
            .allocated(
                block,
                BitmapQuery {
                    checksums: sb.checksums,
                    inodes_per_group: geo.inodes_per_group,
                    index,
                    wide: true,
                    checked: false,
                },
            )
            .map_err(|_| invalid)?;
        if !allocated {
            return Err(invalid);
        }

        let inode = read_inode(
            device,
            InodeRecord {
                sb,
                descriptor: &descriptor,
                number,
            },
            block,
        )?;
        let walk = TreeWalk::new(
            geo,
            ExtentFile {
                inode: &inode,
                max_runs: usize::from(MAX_BLOCKS),
                max_blocks: u64::from(MAX_BLOCKS),
                outside_profile: invalid,
            },
        )?;

        let mut entries = Vec::new();
        entries.try_reserve_exact(MAX_ORPHANS)?;

        Ok(Self {
            invalid,
            number,
            seed: inode.seed.ok_or(invalid)?,
            entries,
            stage: Stage::Tree(walk),
        })
    }

    /// Reads at most 64 blocks of the tree or of the file. Returns the result
    /// after the last one.
    pub(super) fn advance(
        &mut self,
        read: TreeRead<'_, impl BlockRead>,
    ) -> Result<Option<OrphanPlaces>, Refusal> {
        let invalid = self.invalid;
        let (locations, next) = match &mut self.stage {
            Stage::Tree(walk) => {
                if let Some(locations) = walk.advance(read, VISITS)? {
                    self.stage = Stage::Blocks(locations, 0);
                }
                return Ok(None);
            }
            Stage::Blocks(locations, next) => (locations, next),
        };

        let TreeRead { device, block, .. } = read;
        let length = u32::try_from(locations.blocks()).map_err(|_| invalid)?;
        for _ in 0..VISITS {
            if *next == length {
                break;
            }
            let physical = locations.physical(*next).ok_or(invalid)?;
            read_block(device, physical, block)?;
            let (places, tail) = block.split_at_checked(block.len() - 8).ok_or(invalid)?;
            let magic = Bytes(tail).u32(0);
            let checksum = Bytes(tail).u32(4);
            if magic != Some(ORPHAN_MAGIC)
                || checksum != Some(self.seed.orphan_block(physical, places))
            {
                return Err(invalid);
            }
            let places = places.as_chunks::<4>().0;
            let first = *next * u32::try_from(places.len()).map_err(|_| invalid)?;
            for (place, inode) in (first..).zip(places) {
                let inode = u32::from_le_bytes(*inode);
                if inode == 0 {
                    continue;
                }
                if self.entries.len() == MAX_ORPHANS {
                    return Err(invalid);
                }
                self.entries.push(OrphanEntry { place, inode });
            }
            *next += 1;
        }
        if *next < length {
            return Ok(None);
        }

        Ok(Some(OrphanPlaces {
            number: self.number,
            seed: self.seed,
            locations: mem::take(locations),
            entries: mem::take(&mut self.entries),
        }))
    }
}

pub(super) struct OrphanFile<'a> {
    pub(super) groups: Groups<'a>,
    pub(super) number: u32,
}
