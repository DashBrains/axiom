use core::fmt;

use crate::journal::Refusal;
use crate::{Corruption, Error, Unsupported};

/// What froze a volume. Every later change and sync names the first cause.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Cause {
    /// A request failed, or earlier writes may be lost.
    Device,
    Corrupted(Corruption),
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Device => f.write_str("the ext4 device failed"),
            Self::Corrupted(cause) => cause.fmt(f),
        }
    }
}

impl core::error::Error for Cause {}

impl Cause {
    /// An error of the reader for metadata that must exist.
    pub(super) fn of_read(error: Error, missing: Self) -> Self {
        match error {
            Error::Device => Self::Device,
            Error::Corrupted(cause) => Self::Corrupted(cause),
            Error::Unsupported(_)
            | Error::NotFound
            | Error::NotDirectory
            | Error::NotFile
            | Error::NotSymlink
            | Error::InvalidName
            | Error::InvalidPosition
            | Error::WrongVolume
            | Error::BufferTooSmall { .. } => missing,
        }
    }
}

/// Why a volume cannot be opened for writing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OpenError {
    /// The device cannot make completed writes durable.
    NoFlush,
    ReadOnlyDevice,
    InvalidTime,
    Refused(Refusal),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::NoFlush => "the device cannot make ext4 writes durable",
            Self::ReadOnlyDevice => "the ext4 device is read-only",
            Self::InvalidTime => "the time does not fit an ext4 volume",
            Self::Refused(cause) => return cause.fmt(f),
        };
        f.write_str(message)
    }
}

impl core::error::Error for OpenError {}

impl From<Refusal> for OpenError {
    fn from(cause: Refusal) -> Self {
        Self::Refused(cause)
    }
}

impl From<Cause> for OpenError {
    fn from(cause: Cause) -> Self {
        Self::Refused(match cause {
            Cause::Device => Refusal::Device,
            Cause::Corrupted(corruption) => Refusal::Metadata(corruption),
        })
    }
}

/// A failed cleanup after the replay. The volume is frozen then, and every
/// other error belongs to calls that name a file.
impl From<WriteError> for OpenError {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Corrupted(corruption)
            | WriteError::ReadOnly(Cause::Corrupted(corruption)) => {
                Cause::Corrupted(corruption).into()
            }
            WriteError::Device | WriteError::ReadOnly(Cause::Device) => Cause::Device.into(),
            WriteError::RemountNeeded
            | WriteError::WrongVolume
            | WriteError::Stale
            | WriteError::Protected
            | WriteError::InvalidTime
            | WriteError::InvalidMode
            | WriteError::Unsupported(_)
            | WriteError::AccessList
            | WriteError::SmallInode
            | WriteError::TooLarge
            | WriteError::NotFile
            | WriteError::FileTooLarge
            | WriteError::NoSpace
            | WriteError::HasName
            | WriteError::TooManyOrphans => Self::Refused(Refusal::Corrupted),
        }
    }
}

/// Why a call on a writable volume failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteError {
    /// A read failed and nothing changed, or the volume is frozen now.
    Device,
    /// The change was not made. The volume is frozen now.
    Corrupted(Corruption),
    /// The volume is frozen until it is mounted again.
    ReadOnly(Cause),
    /// The log is used up. A clean unmount and a mount renew it.
    RemountNeeded,
    /// The handle belongs to another mount.
    WrongVolume,
    /// The inode is free, or it holds another file now.
    Stale,
    /// The inode is marked as immutable or append-only.
    Protected,
    InvalidTime,
    /// Bits outside the permission and special bits.
    InvalidMode,
    Unsupported(Unsupported),
    /// The mode of an inode with an access list cannot change.
    AccessList,
    /// The inode has no room for the complete times.
    SmallInode,
    /// The operation needed more blocks than one may change.
    TooLarge,
    /// The content of this kind of inode cannot be read or written as bytes.
    NotFile,
    /// The file would have more than 2^32 - 1 blocks.
    FileTooLarge,
    /// No block or inode is left for this call. Nothing changed.
    NoSpace,
    /// Only a file without a name can be released.
    HasName,
    /// Too many files wait to be shortened or removed.
    TooManyOrphans,
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Device => "the ext4 device failed",
            Self::Corrupted(cause) => return cause.fmt(f),
            Self::ReadOnly(cause) => {
                return write!(
                    f,
                    "the ext4 volume is read-only until the next mount: {cause}"
                );
            }
            Self::RemountNeeded => "the ext4 volume must be mounted again before a change",
            Self::WrongVolume => "the ext4 handle belongs to another mount",
            Self::Stale => "the ext4 inode no longer holds this file",
            Self::Protected => "the ext4 inode is protected from changes",
            Self::InvalidTime => "the time does not fit an ext4 volume",
            Self::InvalidMode => "the mode has bits outside the permission bits",
            Self::Unsupported(cause) => return cause.fmt(f),
            Self::AccessList => "changing the mode of an ext4 access list is not supported",
            Self::SmallInode => "the ext4 inode has no room for complete times",
            Self::TooLarge => "the ext4 change needs too many blocks",
            Self::NotFile => "the ext4 inode is not a regular file",
            Self::FileTooLarge => "the file would be larger than ext4 allows",
            Self::NoSpace => "the ext4 volume is full",
            Self::HasName => "the ext4 file still has a name",
            Self::TooManyOrphans => "too many ext4 files wait to be shortened or removed",
        };
        f.write_str(message)
    }
}

impl core::error::Error for WriteError {}

impl From<Unsupported> for WriteError {
    fn from(cause: Unsupported) -> Self {
        Self::Unsupported(cause)
    }
}

impl From<Cause> for WriteError {
    fn from(cause: Cause) -> Self {
        match cause {
            Cause::Device => Self::Device,
            Cause::Corrupted(corruption) => Self::Corrupted(corruption),
        }
    }
}

impl WriteError {
    /// An error of the reader for a block, or for an inode that a handle names.
    pub(super) fn from_read(error: Error) -> Self {
        match error {
            Error::Corrupted(cause) => Self::Corrupted(cause),
            Error::Unsupported(cause) => Self::Unsupported(cause),
            Error::NotFound => Self::Stale,
            Error::WrongVolume => Self::WrongVolume,
            Error::NotFile => Self::NotFile,
            // These reads give none of the others.
            Error::Device
            | Error::NotDirectory
            | Error::NotSymlink
            | Error::InvalidName
            | Error::InvalidPosition
            | Error::BufferTooSmall { .. } => Self::Device,
        }
    }
}

/// A failed unmount. The device holds a volume that a mount recovers.
#[derive(Debug)]
pub(crate) struct UnmountError<D> {
    pub(crate) device: D,
    pub(crate) error: WriteError,
}
