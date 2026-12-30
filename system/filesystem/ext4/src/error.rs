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
        }
    }
}

impl core::error::Error for Unsupported {}

/// The damaged metadata and its location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corruption {
    /// The primary superblock at byte 1024.
    Superblock(SuperblockField),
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
