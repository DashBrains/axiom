use alloc::vec::Vec;

use crate::descriptor::Descriptor;
use crate::disk_bytes::Bytes;
use crate::features::{NEEDS_RECOVERY, ORPHAN_FILE, ORPHAN_PRESENT};
use crate::geometry::Geometry;
use crate::inode::InodeLocation;
use crate::mistake::{Mistake, planted};
use crate::superblock::Superblock;
use crate::{BlockRead, Corruption};

use super::locations::{
    GroupDescriptor, GroupNumbers, Groups, Locations, descriptor_block, inode_record, inode_visible,
};
use super::orphans::OrphanPlaces;
use super::scan::{Images, Overlay};
use super::{JOURNAL_INODE, Refusal, SuperblockState, VISITS, read_block};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RecoveryFlags {
    Set,
    Clear,
}

/// What the superblock and the orphan file say after the replay.
#[derive(Clone, Copy)]
pub(super) struct Outcome {
    pub(super) flags: RecoveryFlags,
    /// The first inode of the orphan list, or 0.
    pub(super) first_orphan: u32,
}

/// The largest flexible group that can be written, in groups.
const MAX_FLEXIBLE: usize = 64;

pub(super) struct AfterReplay {
    pub(super) outcome: Outcome,
    pub(super) orphan_file: Option<OrphanPlaces>,
    /// The descriptors before the next one in its flexible group.
    pub(super) flexible: Vec<Descriptor>,
}

impl AfterReplay {
    pub(super) fn new(
        outcome: Outcome,
        orphan_file: Option<OrphanPlaces>,
    ) -> Result<Self, Refusal> {
        let mut flexible = Vec::new();
        flexible.try_reserve_exact(MAX_FLEXIBLE)?;

        Ok(Self {
            outcome,
            orphan_file,
            flexible,
        })
    }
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

    /// Checks the superblock as it will be after the replay. Also returns the
    /// inode number of the orphan file, if there is one.
    pub(super) fn superblock_after_replay(
        &self,
        images: &Images,
    ) -> Result<(Outcome, Option<u32>), Refusal> {
        let sb = self.groups.sb;
        let torn = self.checksum == SuperblockState::Torn;
        let geo = &sb.geometry;
        let image = match images.get(geo.first_data_block) {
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
        // Without the clean bit, the bitmaps can be older than the files, and no log
        // repairs that. A journal leaves the bit set.
        if state & 1 == 0
            || !image.checksum_matches()
            || orphan_present != (has_orphan_file && needs_recovery)
            || (has_orphan_file && image.le32::<0xe8>() != 0)
        {
            return Err(Refusal::Corrupted);
        }

        let first_orphan = image.le32::<0xe8>();
        let flags = if needs_recovery || orphan_present {
            RecoveryFlags::Set
        } else {
            if first_orphan != 0 {
                return Err(Refusal::Corrupted);
            }
            RecoveryFlags::Clear
        };
        let outcome = Outcome {
            flags,
            first_orphan,
        };
        let number = image.le32::<0x280>();

        Ok((outcome, has_orphan_file.then_some(number)))
    }

    /// Adds the orphan file. Clear flags say that it has no entry.
    pub(super) fn with_orphan_file(
        &self,
        outcome: Outcome,
        file: OrphanPlaces,
    ) -> Result<AfterReplay, Refusal> {
        let left_behind = !file.entries.is_empty() && outcome.flags == RecoveryFlags::Clear;
        if left_behind || file.locations.overlaps(self.locations) {
            return Err(Refusal::Corrupted);
        }

        AfterReplay::new(outcome, Some(file))
    }

    /// Checks the next group descriptors and adds their numbers. Returns true
    /// after the last group.
    pub(super) fn descriptors_after_replay(
        &self,
        overlay: &mut Overlay<'_, impl BlockRead>,
        pass: DescriptorPass<'_>,
    ) -> Result<bool, Refusal> {
        let DescriptorPass {
            after:
                AfterReplay {
                    orphan_file,
                    flexible,
                    ..
                },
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
                if visits == VISITS {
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
            if let Some(orphan) = orphan_file {
                outside_descriptor(&orphan.locations, geo, &descriptor)?;
            }
            if group.is_multiple_of(self.groups.per_flex) {
                flexible.clear();
            }
            if flexible
                .iter()
                .any(|other| share_a_block(geo, [other, &descriptor.descriptor]))
            {
                return Err(Refusal::Metadata(Corruption::Descriptor(physical)));
            }
            numbers.push(descriptor.numbers);
            flexible.push(descriptor.descriptor);
        }

        Ok(true)
    }
}

pub(super) struct DescriptorPass<'a> {
    pub(super) after: &'a mut AfterReplay,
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

/// True if two groups have a bitmap or a part of their inode tables in the same
/// place. A change for one of them would damage the other.
fn share_a_block(geo: &Geometry, groups: [&Descriptor; 2]) -> bool {
    let table_blocks = geo.table_blocks();
    let [first, second] = groups.map(|group| {
        [
            group.block_bitmap..group.block_bitmap + 1,
            group.inode_bitmap..group.inode_bitmap + 1,
            group.inode_table..group.inode_table + table_blocks,
        ]
    });

    first.iter().any(|one| {
        second
            .iter()
            .any(|other| one.start < other.end && other.start < one.end)
    })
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
    let changing = if home.le32::<0x5c>() & ORPHAN_FILE == 0 {
        0
    } else {
        ORPHAN_PRESENT
    };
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
        && home.le32::<0x64>() & !changing == image.le32::<0x64>() & !changing
        && !(planted(Mistake::OrphanFlagIsIdentity) && home.le32::<0x64>() != image.le32::<0x64>())
}
