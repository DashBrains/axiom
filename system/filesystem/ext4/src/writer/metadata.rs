//! Changes to the metadata of one inode.
//! Format source: "Index Nodes", Linux ext4 documentation, read 2026-12-29.

use crate::inode::InodeLocation;
use crate::mistake::{Mistake, planted};
use crate::{AccessList, Inode, Timestamp};

use super::{Handle, WriteError};

const IMMUTABLE: u32 = 0x10;
const APPEND: u32 = 0x20;
/// Holds the high parts of all four times.
const EXTRA_FOR_TIMES: u16 = 24;
const EARLIEST: i64 = -(1 << 31);
const LATEST: i64 = (1 << 34) - (1 << 31) - 1;

/// New metadata for one file. What is `None` stays. The change time always
/// becomes `now`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SetMetadata {
    pub(crate) file: Handle,
    /// Permission and special bits.
    pub(crate) mode: Option<u16>,
    pub(crate) uid: Option<u32>,
    pub(crate) gid: Option<u32>,
    pub(crate) accessed: Option<Timestamp>,
    pub(crate) modified: Option<Timestamp>,
    pub(crate) now: Timestamp,
}

impl SetMetadata {
    /// Checks what does not depend on the inode.
    pub(super) fn check(&self) -> Result<(), WriteError> {
        check_time(self.now)?;
        for time in [self.accessed, self.modified].into_iter().flatten() {
            check_time(time)?;
        }
        if self.mode.is_some_and(|mode| mode & !0o7777 != 0) {
            return Err(WriteError::InvalidMode);
        }

        Ok(())
    }

    /// Checks whether this inode can take the change.
    pub(super) fn allowed(&self, inode: &Inode) -> Result<(), WriteError> {
        if inode.flags & (IMMUTABLE | APPEND) != 0 {
            return Err(WriteError::Protected);
        }
        if inode.extra < EXTRA_FOR_TIMES {
            return Err(WriteError::SmallInode);
        }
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
    pub(super) fn apply(&self, record: &mut [u8], inode: &Inode) -> Option<()> {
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
        put_time(record, [0x0c, 0x84], self.now)?;

        seal(record, inode)
    }
}

/// Every time must fit the 34 bits that an inode has for seconds.
pub(super) fn check_time(time: Timestamp) -> Result<(), WriteError> {
    if !(EARLIEST..=LATEST).contains(&time.seconds) || time.nanoseconds >= 1_000_000_000 {
        return Err(WriteError::InvalidTime);
    }

    Ok(())
}

pub(super) fn record_mut(
    block: &mut [u8],
    location: InodeLocation,
    inode_size: u16,
) -> Option<&mut [u8]> {
    block
        .get_mut(location.offset..)?
        .get_mut(..usize::from(inode_size))
}

/// Computes the record's checksum again.
fn seal(record: &mut [u8], inode: &Inode) -> Option<()> {
    if planted(Mistake::NoInodeChecksum) {
        return Some(());
    }
    if let Some(seed) = inode.seed {
        let sum = seed.record(record, inode.extra)?;
        put_split(record, [0x7c, 0x82], sum)?;
    }

    Some(())
}

/// Seconds outside 32 bits go to the low two bits of the extra word, below the
/// nanoseconds.
fn put_time(record: &mut [u8], [low, extra]: [usize; 2], time: Timestamp) -> Option<()> {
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

fn put_split(record: &mut [u8], [low, high]: [usize; 2], value: u32) -> Option<()> {
    let [a, b, c, d] = value.to_le_bytes();
    put(record, low, [a, b])?;

    put(record, high, [c, d])
}

fn put<const N: usize>(record: &mut [u8], at: usize, bytes: [u8; N]) -> Option<()> {
    record
        .get_mut(at..)?
        .first_chunk_mut()
        .map(|field| *field = bytes)
}
