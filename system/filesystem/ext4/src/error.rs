use core::fmt;

use crate::FeatureWord;

/// A device could not supply the entire requested buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceError;

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("block read failed")
    }
}

impl core::error::Error for DeviceError {}

/// A format choice outside the supported ext4 profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unsupported {
    Revision(u32),
    Creator(u32),
    /// Missing bits in the incompatible feature word.
    MissingFeatures(u32),
    Features {
        word: FeatureWord,
        bits: u32,
    },
    LogBlockSize(u32),
    InodeSize(u16),
    DescriptorSize(u16),
    InodeFlags(u32),
    BlockMapped,
    /// The hash index of a directory has too many blocks to remove it at once.
    IndexBlocks,
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Revision(value) => write!(f, "unsupported ext4 revision {value}"),
            Self::Creator(value) => write!(f, "unsupported ext4 creator {value}"),
            Self::MissingFeatures(bits) => {
                write!(f, "required incompatible bits {bits:#x} are clear")
            }
            Self::Features { word, bits } => write!(f, "unsupported {word:?} bits {bits:#x}"),
            Self::LogBlockSize(value) => write!(f, "unsupported ext4 log block size {value}"),
            Self::InodeSize(value) => write!(f, "unsupported ext4 inode size {value}"),
            Self::DescriptorSize(value) => write!(f, "unsupported ext4 descriptor size {value}"),
            Self::InodeFlags(bits) => write!(f, "unsupported ext4 inode flags {bits:#x}"),
            Self::BlockMapped => f.write_str("ext4 inode uses a block map"),
            Self::IndexBlocks => f.write_str("ext4 directory index is too large to remove"),
        }
    }
}

impl core::error::Error for Unsupported {}

/// The damaged metadata and its location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corruption {
    /// The primary superblock at byte 1024.
    Superblock(SuperblockField),
    Descriptor(u64),
    BlockBitmap(u64),
    InodeBitmap(u64),
    Inode(u32),
    Extent(u64),
    Directory(u64),
    AttributeBlock(u64),
}

/// The check that failed in the primary superblock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuperblockField {
    ChecksumType,
    Checksum,
    FeatureCombination,
    Clusters,
    FirstDataBlock,
    BlockCount,
    BlocksPerGroup,
    InodesPerGroup,
    GroupCount,
    InodeCount,
    FirstUnreservedInode,
    ExtraInodeSize,
    DescriptorTable,
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Superblock(field) => {
                write!(f, "invalid {field:?} in ext4 superblock at byte 1024")
            }
            Self::Descriptor(block) => write!(f, "invalid group descriptor at block {block}"),
            Self::BlockBitmap(block) => write!(f, "invalid block bitmap at block {block}"),
            Self::InodeBitmap(block) => write!(f, "invalid inode bitmap at block {block}"),
            Self::Inode(number) => write!(f, "invalid inode {number}"),
            Self::Extent(block) => write!(f, "invalid extent node at block {block}"),
            Self::Directory(block) => write!(f, "invalid directory at block {block}"),
            Self::AttributeBlock(block) => write!(f, "invalid attributes at block {block}"),
        }
    }
}

impl core::error::Error for Corruption {}

/// The first failed volume check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    OutOfMemory,
    TooSmall,
    Device,
    NotExt4,
    Unsupported(Unsupported),
    Corrupted(Corruption),
    NeedsRecovery,
    HasErrors,
    NotClean,
}

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::OutOfMemory => "no memory for the ext4 block buffer",
            Self::TooSmall => "device has fewer than 4096 bytes",
            Self::Device => "could not read the ext4 device",
            Self::NotExt4 => "ext4 magic is absent",
            Self::Unsupported(cause) => return cause.fmt(f),
            Self::Corrupted(cause) => return cause.fmt(f),
            Self::NeedsRecovery => "ext4 volume needs recovery",
            Self::HasErrors => "ext4 volume has errors",
            Self::NotClean => "ext4 volume was not cleanly unmounted",
        };

        f.write_str(message)
    }
}

impl core::error::Error for MountError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Unsupported(cause) => Some(cause),
            Self::Corrupted(cause) => Some(cause),
            Self::OutOfMemory
            | Self::TooSmall
            | Self::Device
            | Self::NotExt4
            | Self::NeedsRecovery
            | Self::HasErrors
            | Self::NotClean => None,
        }
    }
}

impl From<Unsupported> for MountError {
    fn from(cause: Unsupported) -> Self {
        Self::Unsupported(cause)
    }
}

impl From<SuperblockField> for MountError {
    fn from(field: SuperblockField) -> Self {
        Self::Corrupted(Corruption::Superblock(field))
    }
}

/// Why a mounted-volume operation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Device,
    Corrupted(Corruption),
    Unsupported(Unsupported),
    NotFound,
    NotDirectory,
    NotFile,
    NotSymlink,
    InvalidName,
    InvalidPosition,
    WrongVolume,
    BufferTooSmall { needed: usize },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Device => "could not read the ext4 device",
            Self::Corrupted(cause) => return cause.fmt(f),
            Self::Unsupported(cause) => return cause.fmt(f),
            Self::NotFound => "ext4 inode was not found",
            Self::NotDirectory => "ext4 inode is not a directory",
            Self::NotFile => "ext4 inode is not a regular file",
            Self::NotSymlink => "ext4 inode is not a symbolic link",
            Self::InvalidName => "invalid ext4 lookup name",
            Self::InvalidPosition => "invalid ext4 position",
            Self::WrongVolume => "ext4 object belongs to another mount",
            Self::BufferTooSmall { needed } => {
                return write!(f, "ext4 buffer needs {needed} bytes");
            }
        };

        f.write_str(message)
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Corrupted(cause) => Some(cause),
            Self::Unsupported(cause) => Some(cause),
            Self::Device
            | Self::NotFound
            | Self::NotDirectory
            | Self::NotFile
            | Self::NotSymlink
            | Self::InvalidName
            | Self::InvalidPosition
            | Self::WrongVolume
            | Self::BufferTooSmall { .. } => None,
        }
    }
}

impl From<Corruption> for Error {
    fn from(corruption: Corruption) -> Self {
        Self::Corrupted(corruption)
    }
}

impl From<Unsupported> for Error {
    fn from(unsupported: Unsupported) -> Self {
        Self::Unsupported(unsupported)
    }
}
