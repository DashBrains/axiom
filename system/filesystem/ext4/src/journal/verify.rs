use alloc::vec::Vec;

use crate::descriptor::BitmapQuery;
use crate::disk_bytes::Bytes;
use crate::features::{NEEDS_RECOVERY, ORPHAN_FILE, ORPHAN_PRESENT};
use crate::geometry::Geometry;
use crate::inode::InodeLocation;
use crate::mistake::{Mistake, planted};
use crate::superblock::Superblock;
use crate::{BlockRead, Corruption};

use super::locations::{
    ExtentFile, GroupDescriptor, GroupNumbers, Groups, InodeRecord, Locations, descriptor_block,
    inode_record, inode_visible, read_inode,
};
use super::scan::Overlay;
use super::{JOURNAL_INODE, Refusal, SuperblockState, read_block};

const DESCRIPTOR_VISITS: usize = 64;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RecoveryFlags {
    Set,
    Clear,
}

/// What the superblock and the orphan file say after the replay.
#[derive(Clone, Copy)]
pub(super) struct Outcome {
    pub(super) flags: RecoveryFlags,
    /// True if an entry of either form waits.
    pub(super) orphans: bool,
}

pub(super) struct AfterReplay {
    pub(super) outcome: Outcome,
    orphan_file: Option<Locations>,
}

pub(super) struct Protected<'a> {
    pub(super) groups: Groups<'a>,
    pub(super) checksum: SuperblockState,
    pub(super) home: Superblock<'a>,
    pub(super) inode_location: InodeLocation,
    pub(super) home_inode: &'a [u8],
    pub(super) inode_table: u64,
    pub(super) locations: &'a Locations,
}

impl Protected<'_> {
    pub(super) fn check_image(&self, target: u64, bytes: &[u8]) -> Result<(), Refusal> {
        let geo = &self.groups.sb.geometry;
        if planted(Mistake::LogMovesJournal) {
            return Ok(());
        }
        if !(geo.first_data_block..geo.block_count).contains(&target)
            || self.locations.protect(target)
        {
            return Err(Refusal::Log);
        }

        if target == self.inode_location.block
            && inode_record(geo, self.inode_location, bytes) != Some(self.home_inode)
        {
            return Err(Refusal::Metadata(Corruption::Inode(8)));
        }

        if target == descriptor_block(geo, 0) {
            let data = Bytes(bytes);
            let lo = data.u32(8).ok_or(Refusal::Log)?;
            let hi = data.u32(0x28).ok_or(Refusal::Log)?;
            if u64::from(lo) | (u64::from(hi) << 32) != self.inode_table {
                return Err(Refusal::Metadata(Corruption::Descriptor(target)));
            }
        }

        if target == geo.first_data_block {
            let image = superblock_in(bytes, geo)?;
            if !same_identity(&self.home, &image) {
                return Err(Refusal::Corrupted);
            }
        }

        Ok(())
    }

    pub(super) fn after_replay(
        &self,
        overlay: &mut Overlay<'_, impl BlockRead>,
        block: &mut [u8],
    ) -> Result<AfterReplay, Refusal> {
        let sb = self.groups.sb;
        let torn = self.checksum == SuperblockState::Torn;
        let geo = &sb.geometry;
        let image = match overlay.images.get(geo.first_data_block) {
            Some(bytes) => superblock_in(bytes, geo)?,
            None if torn => return Err(Refusal::Corrupted),
            None => Superblock(self.home.0),
        };
        let has_orphan_file = sb.info.features.compatible & ORPHAN_FILE != 0;
        let orphan_present = image.le32::<0x64>() & ORPHAN_PRESENT != 0;
        let needs_recovery = image.le32::<0x60>() & NEEDS_RECOVERY != 0;
        let state = image.le16::<0x3a>();
        if state & 2 != 0 {
            return Err(Refusal::HasErrors);
        }
        if state & 4 != 0 && !planted(Mistake::StateBitIsClean) {
            return Err(Refusal::NeedsRecovery);
        }
        if !image.checksum_matches()
            || (has_orphan_file && orphan_present != needs_recovery)
            || (has_orphan_file && image.le32::<0xe8>() != 0)
        {
            return Err(Refusal::Corrupted);
        }

        let mut orphans = image.le32::<0xe8>() != 0;
        let flags = if needs_recovery || orphan_present {
            RecoveryFlags::Set
        } else {
            if state & 1 == 0 || orphans {
                return Err(Refusal::Corrupted);
            }
            RecoveryFlags::Clear
        };

        let orphan_file = if has_orphan_file {
            let file = OrphanFile {
                groups: self.groups,
                number: image.le32::<0x280>(),
            };
            let (locations, entries) = if planted(Mistake::OrphanBlockAtHome) {
                read_orphan_file(overlay.device, file, block)?
            } else {
                read_orphan_file(overlay, file, block)?
            };
            if locations.overlaps(self.locations) {
                return Err(Refusal::Corrupted);
            }
            orphans |= entries;
            Some(locations)
        } else {
            None
        };

        Ok(AfterReplay {
            outcome: Outcome { flags, orphans },
            orphan_file,
        })
    }

    /// Checks the next group descriptors and adds their numbers. Returns true
    /// after the last group.
    pub(super) fn descriptors_after_replay(
        &self,
        overlay: &mut Overlay<'_, impl BlockRead>,
        pass: DescriptorPass<'_>,
    ) -> Result<bool, Refusal> {
        let DescriptorPass {
            after,
            numbers,
            block,
        } = pass;
        let geo = &self.groups.sb.geometry;
        let mut loaded = None;
        let mut visits = 0;
        let first = u32::try_from(numbers.len()).map_err(|_| Refusal::Corrupted)?;
        for group in first..geo.group_count {
            let physical = descriptor_block(geo, group);
            if loaded != Some(physical) {
                if visits == DESCRIPTOR_VISITS {
                    return Ok(false);
                }
                visits += 1;
                read_block(overlay, physical, block)?;
                loaded = Some(physical);
            }
            let descriptor = self.groups.descriptor_at(group, block)?;
            descriptor.check_counts(group, geo)?;
            if group == 0 && !inode_visible(&descriptor.descriptor, geo, JOURNAL_INODE - 1) {
                return Err(Refusal::Metadata(Corruption::Descriptor(physical)));
            }
            outside_descriptor(self.locations, geo, &descriptor)?;
            if let Some(orphan) = &after.orphan_file {
                outside_descriptor(orphan, geo, &descriptor)?;
            }
            numbers.push(descriptor.numbers);
        }

        Ok(true)
    }
}

pub(super) struct DescriptorPass<'a> {
    pub(super) after: &'a AfterReplay,
    /// The numbers of the groups before the next one, with room for all.
    pub(super) numbers: &'a mut Vec<GroupNumbers>,
    pub(super) block: &'a mut [u8],
}

pub(super) fn outside_descriptor(
    locations: &Locations,
    geo: &Geometry,
    group: &GroupDescriptor,
) -> Result<(), Refusal> {
    let descriptor = &group.descriptor;
    let table = descriptor.inode_table;
    let table_blocks =
        u64::from(geo.inodes_per_group) * u64::from(geo.inode_size) / u64::from(geo.block_size);
    if locations.protect(descriptor.block_bitmap)
        || locations.protect(descriptor.inode_bitmap)
        || locations.intersects(&(table..table + table_blocks))
    {
        return Err(Refusal::Metadata(Corruption::Descriptor(group.block)));
    }

    Ok(())
}

struct OrphanFile<'a> {
    groups: Groups<'a>,
    number: u32,
}

/// Returns where the orphan file lies, and whether any place has an entry.
fn read_orphan_file(
    device: &mut impl BlockRead,
    file: OrphanFile<'_>,
    block: &mut [u8],
) -> Result<(Locations, bool), Refusal> {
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
    let locations = Locations::read(
        device,
        geo,
        ExtentFile {
            inode: &inode,
            max_runs: 512,
            max_blocks: 512,
            outside_profile: invalid,
        },
    )?;
    let seed = inode.seed.ok_or(invalid)?;
    let length = u32::try_from(locations.blocks()).map_err(|_| invalid)?;
    let mut used = false;
    for logical in 0..length {
        let physical = locations.physical(logical).ok_or(invalid)?;
        read_block(device, physical, block)?;
        let (entries, tail) = block.split_at_checked(block.len() - 8).ok_or(invalid)?;
        let magic = Bytes(tail).u32(0);
        let checksum = Bytes(tail).u32(4);
        let expected = seed.orphan_block(physical, entries);
        if magic != Some(0x0b10_ca04) || checksum != Some(expected) {
            return Err(invalid);
        }
        used |= entries.iter().any(|&byte| byte != 0);
    }

    Ok((locations, used))
}

pub(crate) fn superblock_in<'a>(
    bytes: &'a [u8],
    geo: &Geometry,
) -> Result<Superblock<'a>, Refusal> {
    let offset = if geo.block_size == 1024 { 0 } else { 1024 };
    let record = bytes
        .get(offset..)
        .and_then(|bytes| bytes.first_chunk())
        .ok_or(Refusal::Corrupted)?;

    Ok(Superblock(record))
}

fn same_identity(home: &Superblock<'_>, image: &Superblock<'_>) -> bool {
    let equal_fields = [
        0x00..0x08,   // Inode and block counts
        0x14..0x36,   // Block and group geometry, mount identity used by the mark
        0x38..0x3a,   // Magic
        0x40..0x44,   // Last check, also used by the mark
        0x48..0x5c,   // Creator, revision and inode geometry
        0x68..0x78,   // UUID
        0xce..0xe8,   // Reserved descriptors, journal UUID, inode and device
        0xfd..0x100,  // Journal backup type and descriptor size
        0x10c..0x154, // Journal inode backup and high block count
        0x15c..0x160, // Extra inode size
        0x174..0x176, // Flexible group size and metadata checksum type
        0x270..0x274, // Metadata checksum seed
        0x280..0x284, // Orphan file inode
    ];

    equal_fields
        .into_iter()
        .all(|field| home.0.get(field.clone()) == image.0.get(field))
        && home.le32::<0x5c>() == image.le32::<0x5c>()
        && home.le32::<0x60>() & !NEEDS_RECOVERY == image.le32::<0x60>() & !NEEDS_RECOVERY
        && home.le32::<0x64>() & !ORPHAN_PRESENT == image.le32::<0x64>() & !ORPHAN_PRESENT
        && !(planted(Mistake::OrphanFlagIsIdentity) && home.le32::<0x64>() != image.le32::<0x64>())
}
