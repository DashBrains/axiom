//! Read-only preparation of ext4 journal recovery, and the records that the
//! writer adds to the journal.

pub(crate) mod encode;
mod format;
mod locations;
mod orphans;
mod scan;
mod verify;

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::fmt;

use crate::disk_bytes::Bytes;
use crate::features::{FLEX_BG, NEEDS_RECOVERY, ORPHAN_PRESENT, writable};
use crate::inode::InodeLocation;
use crate::mistake::{Mistake, planted};
use crate::superblock::{CheckedSuperblock, FIRST_READ_BYTES, Superblock};
use crate::{BlockRead, Corruption, MountError, SuperblockField};

use self::format::Header;
use self::locations::{
    ExtentFile, Groups, InodeRecord, TreeRead, TreeWalk, inode_record, read_inode,
};
use self::orphans::{OrphanCheck, OrphanFile};
use self::scan::{Images, LogRead, Overlay, Replay, Scan};
use self::verify::{AfterReplay, DescriptorPass, Outcome, RecoveryFlags};

pub(crate) use self::format::MountIdentity;
pub(crate) use self::locations::{GroupNumbers, Locations, descriptor_block};
pub(crate) use self::orphans::{ORPHAN_MAGIC, OrphanEntry, OrphanPlaces};
pub(crate) use self::scan::{Image, MAX_IMAGES, MAX_TRANSACTION_IMAGES};
pub(crate) use self::verify::superblock_in;

pub(crate) const JOURNAL_INODE: u32 = 8;
/// Blocks of one kind that a step reads at most.
pub(crate) const VISITS: usize = 64;
/// Files that can wait to be removed or shortened at one time.
pub(crate) const MAX_ORPHANS: usize = 4096;
/// Blocks in the extent tree of the journal. The first step also reads the
/// superblock, a descriptor, inode 8, and the header.
const JOURNAL_NODES: usize = VISITS - 4;

/// Why a volume cannot be opened for writing. Nothing was written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    Device,
    OutOfMemory,
    Unsupported,
    Corrupted,
    NeedsRecovery,
    HasErrors,
    Header,
    Log,
    Metadata(Corruption),
    Superblock(MountError),
}

impl From<TryReserveError> for Refusal {
    fn from(_: TryReserveError) -> Self {
        Self::OutOfMemory
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Device => "could not read the ext4 device",
            Self::OutOfMemory => "no memory for ext4 journal recovery",
            Self::Unsupported => "unsupported ext4 format for writing",
            Self::Corrupted => "invalid ext4 metadata during recovery",
            Self::NeedsRecovery => {
                "This ext4 volume has unfinished changes from another system. \
                 Mount and unmount it there, or run e2fsck, and try again."
            }
            Self::HasErrors => "ext4 volume has errors",
            Self::Header => "invalid ext4 journal header",
            Self::Log => "invalid ext4 journal transaction",
            Self::Metadata(cause) => return cause.fmt(f),
            Self::Superblock(cause) => return cause.fmt(f),
        };
        f.write_str(message)
    }
}

impl core::error::Error for Refusal {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    /// Taken over if it is not owned.
    Clean { owned: bool },
    /// The images are replayed, and the volume stays in use.
    Ours,
    /// The images repair a superblock that an unmount left torn. A clean mount
    /// follows.
    RepairThenMount,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SuperblockState {
    Whole,
    Torn,
}

/// What a mount for writing starts from. The images are not written yet.
pub(crate) struct Plan {
    pub(crate) state: State,
    /// At most one image for each block, in the order of the blocks.
    pub(crate) images: Vec<Image>,
    pub(crate) sb: CheckedSuperblock,
    pub(crate) locations: Locations,
    /// What the mark in the header covers of the superblock.
    pub(crate) identity: MountIdentity,
    /// The journal's first block as it lies on the disk.
    pub(crate) header: Vec<u8>,
    pub(crate) length: u32,
    /// The number in the header.
    pub(crate) sequence: u32,
    /// The number after the last transaction of the log.
    pub(crate) next_sequence: u32,
    /// The free counts of every group after the replay.
    pub(crate) groups: Vec<GroupNumbers>,
    pub(crate) profile: Profile,
    pub(crate) orphans: FoundOrphans,
}

/// What the superblock says for the writer alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Profile {
    /// Groups in one flexible group.
    pub(crate) per_flex: u32,
    /// Free blocks that an ordinary call leaves.
    pub(crate) reserved_blocks: u64,
    /// The extra size of a new inode.
    pub(crate) new_extra: u16,
}

/// What a volume says about its orphans after the replay. Their inodes are not
/// checked yet.
pub(crate) enum FoundOrphans {
    /// The first inode of the list, or 0.
    List(u32),
    File(OrphanPlaces),
}

/// What leads to the log. Axiom never changes any of it.
struct Found {
    first: Vec<u8>,
    sb: CheckedSuperblock,
    profile: Profile,
    checksum: SuperblockState,
    inode_location: InodeLocation,
    home_inode: Vec<u8>,
    inode_table: u64,
    locations: Locations,
    header: Header,
    header_block: Vec<u8>,
    state: State,
}

impl Found {
    fn read(device: &mut impl BlockRead) -> Result<Self, Refusal> {
        let device_size = device.size();
        if device_size < FIRST_READ_BYTES as u64 {
            return Err(Refusal::Superblock(MountError::TooSmall));
        }
        let mut first = zeroed(FIRST_READ_BYTES)?;
        device.read(0, &mut first).map_err(|_| Refusal::Device)?;
        let home = Superblock::from_first_read(&first).map_err(Refusal::Superblock)?;
        let features = home.identify().map_err(volume_refusal)?;
        let checksum = if home.checksum_matches() {
            SuperblockState::Whole
        } else {
            SuperblockState::Torn
        };
        let sb = home
            .check_geometry(features, device_size)
            .map_err(|cause| profile_failure(volume_refusal(cause), features, checksum))?;
        let profile = check_profile(&home, &sb)
            .map_err(|cause| profile_failure(cause, features, checksum))?;
        if home.le16::<0x3a>() & 2 != 0 {
            return Err(Refusal::HasErrors);
        }

        let geo = &sb.geometry;
        let mut block = zeroed(geo.block_bytes())?;

        read_block(device, descriptor_block(geo, 0), &mut block)?;
        let groups = Groups {
            sb: &sb,
            per_flex: profile.per_flex,
        };
        let group = groups.descriptor_at(0, &block)?;
        let inode = read_inode(
            device,
            InodeRecord {
                sb: &sb,
                descriptor: &group.descriptor,
                number: JOURNAL_INODE,
            },
            &mut block,
        )?;
        let mut home_inode = zeroed(usize::from(geo.inode_size))?;
        home_inode
            .copy_from_slice(inode_record(geo, inode.location, &block).ok_or(Refusal::Corrupted)?);
        if home.0.get(0x10c..0x148) != Some(&inode.block_field) {
            return Err(Refusal::Metadata(inode.corrupt()));
        }
        let mut walk = TreeWalk::new(
            geo,
            ExtentFile {
                inode: &inode,
                max_runs: 64,
                max_blocks: crate::extent::LOGICAL_END,
                outside_profile: Refusal::Unsupported,
            },
        )?;
        let tree = TreeRead {
            device: &mut *device,
            geo,
            block: &mut block,
        };
        let locations = walk
            .advance(tree, JOURNAL_NODES)?
            .ok_or(Refusal::Unsupported)?;
        verify::outside_descriptor(&locations, geo, &group)?;
        let header_block = locations.physical(0).ok_or(Refusal::Header)?;
        read_block(device, header_block, &mut block)?;

        let header = Header::parse(&block, &home, locations.blocks())?;
        if home.le16::<0x3a>() & 4 != 0 && !planted(Mistake::StateBitIsClean) {
            return Err(Refusal::NeedsRecovery);
        }
        let state = classify(&home, &header, checksum)?;
        let inode_table = group.descriptor.inode_table;

        Ok(Self {
            first,
            sb,
            profile,
            checksum,
            inode_location: inode.location,
            home_inode,
            inode_table,
            locations,
            header,
            header_block: block,
            state,
        })
    }

    /// The number of the transaction at the start of the log. Before the
    /// header has a start, only the flag transaction can lie there.
    fn first_sequence(&self) -> u32 {
        if self.header.start == 0 {
            self.header.sequence.wrapping_sub(1)
        } else {
            self.header.sequence
        }
    }

    fn protected(&self) -> Result<verify::Protected<'_>, Refusal> {
        Ok(verify::Protected {
            groups: Groups {
                sb: &self.sb,
                per_flex: self.profile.per_flex,
            },
            home: Superblock::from_first_read(&self.first).map_err(Refusal::Superblock)?,
            checksum: self.checksum,
            inode_location: self.inode_location,
            home_inode: &self.home_inode,
            inode_table: self.inode_table,
            locations: &self.locations,
        })
    }
}

/// Makes a [`Plan`] in bounded steps. The device contents must stay stable
/// until the caller applies or drops the plan.
pub(crate) struct Planner {
    found: Found,
    next_sequence: u32,
    images: Images,
    groups: Vec<GroupNumbers>,
    block: Vec<u8>,
    work: Work,
}

enum Work {
    Scan(Scan),
    Replay(Replay),
    Superblock,
    Orphans(Outcome, OrphanCheck),
    Descriptors(AfterReplay),
}

impl Planner {
    /// Checks what leads to the log.
    pub(crate) fn new(device: &mut impl BlockRead) -> Result<Self, Refusal> {
        let found = Found::read(device)?;
        let block = zeroed(found.sb.geometry.block_bytes())?;
        let mut groups = Vec::new();
        groups.try_reserve_exact(found.sb.geometry.group_count as usize)?;
        let scans = found.state == State::Ours
            && (found.header.start != 0 || found.checksum == SuperblockState::Torn);

        Ok(Self {
            next_sequence: found.header.sequence,
            work: if scans {
                Work::Scan(Scan::new(found.first_sequence()))
            } else {
                Work::Superblock
            },
            found,
            images: Images::default(),
            groups,
            block,
        })
    }

    /// Reads at most 64 blocks of the log, of the orphan file, or of
    /// descriptors. Returns the plan after the last step.
    pub(crate) fn step(mut self, device: &mut impl BlockRead) -> Result<Planning, Refusal> {
        let found = &self.found;
        let geo = &found.sb.geometry;
        let block = &mut *self.block;
        let mut log = LogRead {
            device,
            locations: &found.locations,
            header: &found.header,
            block,
        };
        match &mut self.work {
            Work::Scan(scan) => {
                if let Some(end) = scan.advance(&mut log)? {
                    self.next_sequence = scan.next_sequence();
                    self.work = Work::Replay(Replay::new(found.first_sequence(), end)?);
                }
            }
            Work::Replay(replay) => {
                let protected = found.protected()?;
                let images = &mut self.images;
                let done = replay.advance(&mut log, |target, bytes| {
                    if found.header.start == 0 && target != geo.first_data_block {
                        return Err(Refusal::Log);
                    }
                    protected.check_image(target, bytes)?;
                    images.insert(target, bytes)
                })?;
                if done {
                    self.work = Work::Superblock;
                }
            }
            Work::Superblock => {
                let protected = found.protected()?;
                let (outcome, number) = protected.superblock_after_replay(&self.images)?;
                self.work = if let Some(number) = number {
                    let file = OrphanFile {
                        groups: protected.groups,
                        number,
                    };
                    let mut overlay = Overlay {
                        device,
                        images: &self.images,
                        block_size: geo.block_bytes(),
                    };
                    let check = if planted(Mistake::OrphanBlockAtHome) {
                        OrphanCheck::new(overlay.device, file, &mut self.block)?
                    } else {
                        OrphanCheck::new(&mut overlay, file, &mut self.block)?
                    };
                    Work::Orphans(outcome, check)
                } else {
                    Work::Descriptors(AfterReplay {
                        outcome,
                        orphan_file: None,
                    })
                };
            }
            Work::Orphans(outcome, check) => {
                let mut overlay = Overlay {
                    device,
                    images: &self.images,
                    block_size: geo.block_bytes(),
                };
                let block = &mut *self.block;
                let checked = if planted(Mistake::OrphanBlockAtHome) {
                    let device = &mut *overlay.device;
                    check.advance(TreeRead { device, geo, block })?
                } else {
                    let device = &mut overlay;
                    check.advance(TreeRead { device, geo, block })?
                };
                if let Some(file) = checked {
                    let after = found.protected()?.with_orphan_file(*outcome, file)?;
                    self.work = Work::Descriptors(after);
                }
            }
            Work::Descriptors(after) => {
                let mut overlay = Overlay {
                    device,
                    images: &self.images,
                    block_size: geo.block_bytes(),
                };
                let done = found.protected()?.descriptors_after_replay(
                    &mut overlay,
                    DescriptorPass {
                        after,
                        numbers: &mut self.groups,
                        block: &mut self.block,
                    },
                )?;
                if done {
                    let outcome = after.outcome;
                    let orphans = match after.orphan_file.take() {
                        Some(file) => FoundOrphans::File(file),
                        None => FoundOrphans::List(outcome.first_orphan),
                    };
                    return self.finish(outcome.flags, orphans).map(Planning::Done);
                }
            }
        }

        Ok(Planning::More(self))
    }

    fn finish(self, flags: RecoveryFlags, orphans: FoundOrphans) -> Result<Plan, Refusal> {
        let found = self.found;
        if found.header.start != 0 && flags == RecoveryFlags::Clear {
            return Err(Refusal::Corrupted);
        }
        let repaired = found.checksum == SuperblockState::Torn && flags == RecoveryFlags::Clear;
        let home = Superblock::from_first_read(&found.first).map_err(Refusal::Superblock)?;

        Ok(Plan {
            state: if repaired {
                State::RepairThenMount
            } else {
                found.state
            },
            images: self.images.into_vec(),
            sb: found.sb,
            locations: found.locations,
            identity: MountIdentity::of(&home),
            header: found.header_block,
            length: found.header.length,
            sequence: found.header.sequence,
            next_sequence: self.next_sequence,
            groups: self.groups,
            profile: found.profile,
            orphans,
        })
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "one value for each step of a mount"
)]
pub(crate) enum Planning {
    More(Planner),
    Done(Plan),
}

pub(crate) fn zeroed(length: usize) -> Result<Vec<u8>, TryReserveError> {
    // A debug build copies slices much faster than it repeats a byte, and the
    // writer takes more than 1 MiB.
    static ZEROS: [u8; 1024] = [0; 1024];
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length)?;
    while let Some(piece) = ZEROS.get(..ZEROS.len().min(length - bytes.len()))
        && !piece.is_empty()
    {
        bytes.extend_from_slice(piece);
    }

    Ok(bytes)
}

fn check_profile(home: &Superblock<'_>, sb: &CheckedSuperblock) -> Result<Profile, Refusal> {
    let features = sb.info.features;
    let geo = &sb.geometry;
    let flex_log = Bytes(home.0).byte(0x174).ok_or(Refusal::Corrupted)?;
    // At least room for complete times and the creation time.
    let new_extra = home.le16::<0x15c>().max(home.le16::<0x15e>()).max(32);
    if !writable(features)
        || geo.inode_size < 256
        || (features.incompatible & FLEX_BG != 0 && flex_log > 6)
        || new_extra > geo.inode_size - 128
        || !new_extra.is_multiple_of(4)
        || home.le32::<0xe0>() != JOURNAL_INODE
        || home.le32::<0xe4>() != 0
    {
        return Err(Refusal::Unsupported);
    }

    home.check_checksum_type().map_err(Refusal::Superblock)?;
    let reserved = u64::from(home.le32::<0x08>()) | (u64::from(home.le32::<0x154>()) << 32);

    Ok(Profile {
        per_flex: if features.incompatible & FLEX_BG == 0 {
            1
        } else {
            1 << flex_log
        },
        reserved_blocks: reserved,
        new_extra,
    })
}

fn volume_refusal(cause: MountError) -> Refusal {
    if matches!(cause, MountError::Unsupported(_)) {
        return Refusal::Unsupported;
    }

    Refusal::Superblock(cause)
}

fn profile_failure(
    cause: Refusal,
    features: crate::FeatureWords,
    checksum: SuperblockState,
) -> Refusal {
    if cause == Refusal::Unsupported
        && features.metadata_checksummed()
        && checksum == SuperblockState::Torn
    {
        return Refusal::Superblock(SuperblockField::Checksum.into());
    }

    cause
}

fn classify(
    home: &Superblock<'_>,
    header: &Header,
    checksum: SuperblockState,
) -> Result<State, Refusal> {
    let recovery = home.le32::<0x60>() & NEEDS_RECOVERY != 0;
    let clean = checksum == SuperblockState::Whole
        && !recovery
        && home.le32::<0x64>() & ORPHAN_PRESENT == 0
        && home.le32::<0xe8>() == 0
        && home.le16::<0x3a>() & 1 != 0
        && header.start == 0;
    if clean {
        return Ok(State::Clean {
            owned: header.owned,
        });
    }
    if !header.owned {
        return Err(Refusal::NeedsRecovery);
    }
    if !recovery && checksum == SuperblockState::Whole {
        return Err(Refusal::Corrupted);
    }

    Ok(State::Ours)
}

fn read_block(device: &mut impl BlockRead, block: u64, bytes: &mut [u8]) -> Result<(), Refusal> {
    let offset = block
        .checked_mul(bytes.len() as u64)
        .ok_or(Refusal::Corrupted)?;
    device.read(offset, bytes).map_err(|_| Refusal::Device)
}

#[cfg(test)]
mod tests;
