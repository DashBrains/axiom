//! Read-only preparation of ext4 journal recovery.

mod format;
mod locations;
mod scan;
mod verify;

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::fmt;

use crate::disk_bytes::Bytes;
use crate::features::{FLEX_BG, NEEDS_RECOVERY, ORPHAN_PRESENT, writable};
use crate::superblock::{CheckedSuperblock, FIRST_READ_BYTES, Superblock};
use crate::{BlockRead, Corruption, MountError, SuperblockField};

use self::format::Header;
use self::locations::{
    ExtentFile, Groups, InodeRecord, Locations, descriptor_block, inode_record, read_inode,
};
use self::scan::{Image, Images, LogRead, Overlay, Replay, Scan};
use self::verify::RecoveryFlags;

const JOURNAL_INODE: u32 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Refusal {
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
enum State {
    Clean { owned: bool },
    Ours,
    RepairThenMount,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SuperblockState {
    Whole,
    Torn,
}

#[derive(Debug)]
struct CheckedImages {
    state: State,
    images: Vec<Image>,
}

/// The device contents must stay stable until the caller applies or drops the plan.
fn prepare(device: &mut impl BlockRead) -> Result<CheckedImages, Refusal> {
    let device_size = device.size();
    if device_size < FIRST_READ_BYTES as u64 {
        return Err(Refusal::Superblock(MountError::TooSmall));
    }
    let mut scratch = Vec::new();
    scratch.try_reserve_exact(3 * FIRST_READ_BYTES)?;
    scratch.resize(3 * FIRST_READ_BYTES, 0);
    let (first, scratch) = scratch.split_at_mut(FIRST_READ_BYTES);
    let (page, record) = scratch.split_at_mut(FIRST_READ_BYTES);

    device.read(0, first).map_err(|_| Refusal::Device)?;
    let home = Superblock::from_first_read(first).map_err(Refusal::Superblock)?;
    let features = home.identify().map_err(volume_refusal)?;
    let checksum = if home.checksum_matches() {
        SuperblockState::Whole
    } else {
        SuperblockState::Torn
    };
    let sb = home
        .check_geometry(features, device_size)
        .map_err(|cause| profile_failure(volume_refusal(cause), features, checksum))?;
    let groups = Groups {
        sb: &sb,
        per_flex: check_profile(&home, &sb)
            .map_err(|cause| profile_failure(cause, features, checksum))?,
    };
    if home.le16::<0x3a>() & 2 != 0 {
        return Err(Refusal::HasErrors);
    }

    let geo = &sb.geometry;
    let block = page
        .get_mut(..geo.block_bytes())
        .ok_or(Refusal::Corrupted)?;

    let first_descriptor = descriptor_block(geo, 0);
    read_block(device, first_descriptor, block)?;
    let group = groups.descriptor_at(0, block)?;
    let inode = read_inode(
        device,
        InodeRecord {
            sb: &sb,
            descriptor: &group.descriptor,
            number: JOURNAL_INODE,
        },
        block,
    )?;
    let home_inode = record
        .get_mut(..usize::from(geo.inode_size))
        .ok_or(Refusal::Corrupted)?;
    home_inode.copy_from_slice(inode_record(geo, inode.location, block).ok_or(Refusal::Corrupted)?);
    if home.0.get(0x10c..0x148) != Some(&inode.block_field) {
        return Err(Refusal::Metadata(inode.corrupt()));
    }
    let locations = Locations::read(
        device,
        geo,
        ExtentFile {
            inode: &inode,
            max_runs: 64,
            max_blocks: crate::extent::LOGICAL_END,
            outside_profile: Refusal::Unsupported,
        },
    )?;
    verify::outside_descriptor(&locations, geo, &group)?;
    let header_block = locations.physical(0).ok_or(Refusal::Header)?;
    read_block(device, header_block, block)?;

    let header = Header::parse(block, &home, locations.blocks())?;
    if home.le16::<0x3a>() & 4 != 0 {
        return Err(Refusal::NeedsRecovery);
    }
    let state = classify(&home, &header, checksum)?;
    let protected = verify::Protected {
        groups,
        home: &home,
        checksum,
        inode_location: inode.location,
        home_inode,
        inode_table: group.descriptor.inode_table,
        locations: &locations,
    };
    let mut images = Images::default();

    if state == State::Ours && (header.start != 0 || checksum == SuperblockState::Torn) {
        let sequence = if header.start == 0 {
            header.sequence.wrapping_sub(1)
        } else {
            header.sequence
        };
        let mut log = LogRead {
            device,
            locations: &locations,
            header: &header,
            block,
        };
        let mut scan = Scan::new(sequence);
        // The scan only advances and cannot read beyond the checked journal length.
        let end = loop {
            if let Some(end) = scan.advance(&mut log)? {
                break end;
            }
        };

        let mut replay = Replay::new(sequence, end)?;
        // The second pass advances through the committed prefix bounded by end.
        while !replay.advance(&mut log, |target, bytes| {
            if header.start == 0 && target != geo.first_data_block {
                return Err(Refusal::Log);
            }
            protected.check_image(target, bytes)?;
            images.insert(target, bytes)
        })? {}
    }

    let mut overlay = Overlay {
        device,
        images: &images,
        block_size: geo.block_bytes(),
    };
    let flags = protected.after_replay(&mut overlay, block)?;
    if header.start != 0 && flags == RecoveryFlags::Clear {
        return Err(Refusal::Corrupted);
    }
    let state = if checksum == SuperblockState::Torn && flags == RecoveryFlags::Clear {
        State::RepairThenMount
    } else {
        state
    };

    Ok(CheckedImages {
        state,
        images: images.into_vec(),
    })
}

fn check_profile(home: &Superblock<'_>, sb: &CheckedSuperblock) -> Result<u32, Refusal> {
    let features = sb.info.features;
    let geo = &sb.geometry;
    let flex_log = Bytes(home.0).byte(0x174).ok_or(Refusal::Corrupted)?;
    if !writable(features)
        || geo.inode_size < 256
        || (features.incompatible & FLEX_BG != 0 && flex_log > 6)
        || home.le16::<0x15e>() > geo.inode_size - 128
        || home.le32::<0xe0>() != JOURNAL_INODE
        || home.le32::<0xe4>() != 0
    {
        return Err(Refusal::Unsupported);
    }

    home.check_checksum_type().map_err(Refusal::Superblock)?;
    let flex = if features.incompatible & FLEX_BG == 0 {
        1
    } else {
        1 << flex_log
    };

    Ok(flex)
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
