//! Changes to the metadata of one inode.
//! Format source: "Index Nodes", Linux ext4 documentation, read 2026-12-29.

use crate::geometry::Geometry;
use crate::{AccessList, Inode, Kind, Timestamp, Unsupported};

use super::edit::{put, put_split};
use super::{Handle, WriteError, tree};

const IMMUTABLE: u32 = 0x10;
const APPEND: u32 = 0x20;
/// The data of the file goes through the journal.
const JOURNAL_DATA: u32 = 0x4000;
/// Holds the high parts of all four times.
const EXTRA_FOR_TIMES: u16 = 24;
const EARLIEST: i64 = -(1 << 31);
const LATEST: i64 = (1 << 34) - (1 << 31) - 1;

/// New metadata for one file. What is `None` stays. The change time always
/// becomes `now`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SetMetadata {
    pub file: Handle,
    /// Permission and special bits.
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub accessed: Option<Timestamp>,
    pub modified: Option<Timestamp>,
    pub now: Timestamp,
}

impl SetMetadata {
    /// Checks what does not depend on the inode.
    pub(super) fn check(&self) -> Result<(), WriteError> {
        check_time(self.now)?;
        for time in [self.accessed, self.modified].into_iter().flatten() {
            check_time(time)?;
        }
        self.mode.map_or(Ok(()), check_mode)
    }

    /// Checks whether this inode can take the change.
    pub(super) fn allowed(&self, inode: &Inode) -> Result<(), WriteError> {
        check_metadata_change(inode)?;
        // A list that the reader could not look for counts as one.
        if self.mode.is_some() && inode.metadata.access_list != AccessList::Absent {
            return Err(WriteError::AccessList);
        }

        Ok(())
    }

    /// True if a sync of the file's data alone can leave the change out.
    pub(super) fn only_times(&self) -> bool {
        self.mode.is_none() && self.uid.is_none() && self.gid.is_none()
    }

    /// Writes the change into the inode's record. `None` if the record is too
    /// short.
    pub(super) fn apply(&self, record: &mut [u8]) -> Option<()> {
        if let Some(mode) = self.mode {
            let kind = u16::from_le_bytes(*record.first_chunk()?) & 0xf000;
            put(record, 0, (kind | mode).to_le_bytes())?;
        }
        if let Some(uid) = self.uid {
            put_split(record, [0x02, 0x78], uid)?;
        }
        if let Some(gid) = self.gid {
            put_split(record, [0x18, 0x7a], gid)?;
        }
        if let Some(time) = self.accessed {
            put_time(record, [0x08, 0x8c], time)?;
        }
        if let Some(time) = self.modified {
            put_time(record, [0x10, 0x88], time)?;
        }

        put_time(record, [0x0c, 0x84], self.now)
    }
}

/// Every time must fit the 34 bits that an inode has for seconds.
pub(super) fn check_time(time: Timestamp) -> Result<(), WriteError> {
    if !(EARLIEST..=LATEST).contains(&time.seconds) || time.nanoseconds >= 1_000_000_000 {
        return Err(WriteError::InvalidTime);
    }

    Ok(())
}

pub(super) fn check_mode(mode: u16) -> Result<(), WriteError> {
    if mode & !0o7777 != 0 {
        return Err(WriteError::InvalidMode);
    }

    Ok(())
}

/// Checks whether an inode can take any change at all.
pub(super) fn check_metadata_change(inode: &Inode) -> Result<(), WriteError> {
    if inode.flags & (IMMUTABLE | APPEND) != 0 {
        return Err(WriteError::Protected);
    }
    if inode.extra < EXTRA_FOR_TIMES {
        return Err(WriteError::SmallInode);
    }

    Ok(())
}

/// Checks whether the content of an inode can change, and whether its last name
/// can go. Finds every damage that its record alone shows, but for the place of
/// the attribute block, which each read of an inode checks.
pub(super) fn check_content_change(inode: &Inode, geometry: &Geometry) -> Result<(), WriteError> {
    check_metadata_change(inode)?;
    if inode.flags & JOURNAL_DATA != 0 {
        return Err(Unsupported::InodeFlags(JOURNAL_DATA).into());
    }
    inode.contents().map_err(WriteError::from_read)?;
    if inode.has_tree() {
        return tree::check_root(inode, geometry);
    }
    let needs_tree = matches!(inode.metadata.kind, Kind::File | Kind::Directory);
    if needs_tree || !inode.is_inline(geometry.block_size) {
        return Err(Unsupported::BlockMapped.into());
    }

    Ok(())
}

/// Seconds outside 32 bits go to the low two bits of the extra word, below the
/// nanoseconds.
pub(super) fn put_time(record: &mut [u8], [low, extra]: [usize; 2], time: Timestamp) -> Option<()> {
    let [a, b, c, d, ..] = time.seconds.to_le_bytes();
    let seconds = i32::from_le_bytes([a, b, c, d]);
    let epoch = u32::try_from((time.seconds - i64::from(seconds)) >> 32).ok()?;
    put(record, low, seconds.to_le_bytes())?;

    put(
        record,
        extra,
        (epoch | (time.nanoseconds << 2)).to_le_bytes(),
    )
}
