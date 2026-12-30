//! Format source: "Index Nodes", Linux ext4 documentation, read 2026-12-29.

use crate::checksum::InodeSeed;
use crate::disk_bytes::Bytes;
use crate::features::{DIR_NLINK, HUGE_FILE};
use crate::superblock::CheckedSuperblock;
use crate::{Corruption, Error, Unsupported};

/// An on-disk inode number, independent of a mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeNumber(pub u32);

/// An on-disk inode number and its generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeId {
    pub number: InodeNumber,
    pub generation: u32,
}

/// The file type from an inode or the type hint from a directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    CharacterDevice,
    BlockDevice,
    Fifo,
    Socket,
    Symlink,
}

impl Kind {
    fn from_mode(mode: u16) -> Option<Self> {
        match mode >> 12 {
            1 => Some(Self::Fifo),
            2 => Some(Self::CharacterDevice),
            4 => Some(Self::Directory),
            6 => Some(Self::BlockDevice),
            8 => Some(Self::File),
            10 => Some(Self::Symlink),
            12 => Some(Self::Socket),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessList {
    Absent,
    Present,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timestamp {
    pub seconds: i64,
    pub nanoseconds: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceNumber {
    pub major: u32,
    pub minor: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeMetadata {
    pub kind: Kind,
    /// Permission and special mode bits.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub links: Option<u16>,
    pub accessed: Timestamp,
    pub changed: Timestamp,
    pub modified: Timestamp,
    pub created: Option<Timestamp>,
    pub device: Option<DeviceNumber>,
    pub access_list: AccessList,
    pub default_access_list: AccessList,
}

/// Checked inode data. Its media locations and mount identity are immutable
/// through the public API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub(crate) mount: u64,
    pub(crate) id: InodeId,
    pub(crate) metadata: InodeMetadata,
    pub(crate) location: InodeLocation,
    pub(crate) block_field: [u8; 60],
    pub(crate) attribute_block: u64,
    pub(crate) extra: u16,
    pub(crate) seed: Option<InodeSeed>,
    pub(crate) blocks: u64,
    pub(crate) block_unit: u32,
    pub(crate) flags: u32,
    /// The inode after this one, while it is on the orphan list. The deletion
    /// time of a removed inode lies in the same place.
    pub(crate) next_orphan: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InodeLocation {
    pub(crate) block: u64,
    pub(crate) offset: usize,
}

/// Whether an inode without a name is valid where it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Names {
    Required,
    /// The inode is an orphan of the writer.
    Optional,
}

pub(crate) struct InodeContext<'a> {
    pub(crate) mount: u64,
    pub(crate) number: InodeNumber,
    pub(crate) location: InodeLocation,
    pub(crate) sb: &'a CheckedSuperblock,
    pub(crate) names: Names,
}

pub(crate) const INDEX: u32 = 0x1000;
const HUGE: u32 = 0x40000;
pub(crate) const EXTENTS: u32 = 0x80000;
const ALLOWED_FLAGS: u32 = INDEX
    | HUGE
    | EXTENTS
    | 0x1
    | 0x2
    | 0x8
    | 0x10
    | 0x20
    | 0x40
    | 0x80
    | 0x400
    | 0x4000
    | 0x8000
    | 0x10000
    | 0x20000
    | 0x400000
    | 0x20000000;

impl Inode {
    pub fn id(&self) -> InodeId {
        self.id
    }

    pub fn metadata(&self) -> &InodeMetadata {
        &self.metadata
    }

    pub(crate) fn parse(bytes: &[u8], ctx: InodeContext<'_>) -> Result<Self, Error> {
        decode(Bytes(bytes), &ctx).ok_or_else(|| Corruption::Inode(ctx.number.0).into())
    }

    pub(crate) fn contents(&self) -> Result<(), Error> {
        let unsupported = self.flags & !ALLOWED_FLAGS;
        if unsupported != 0 {
            return Err(Unsupported::InodeFlags(unsupported).into());
        }

        Ok(())
    }

    pub(crate) fn has_extents(&self) -> bool {
        self.flags & EXTENTS != 0
    }

    /// True if the inode's blocks hang on an extent tree. Other kinds keep a
    /// device number or nothing in the same place.
    pub(crate) fn has_tree(&self) -> bool {
        self.has_extents()
            && matches!(
                self.metadata.kind,
                Kind::File | Kind::Directory | Kind::Symlink
            )
    }

    /// True if the inode has no block but one for attributes.
    pub(crate) fn is_inline(&self, block_size: u32) -> bool {
        let attributes = if self.attribute_block == 0 {
            0
        } else {
            u64::from(block_size / self.block_unit)
        };

        self.blocks == attributes
    }

    pub(crate) fn is_indexed(&self) -> bool {
        self.flags & INDEX != 0
    }

    /// True once the last name is gone.
    pub(crate) fn is_nameless(&self) -> bool {
        self.metadata.links == Some(0)
    }

    /// How a later read of the same inode treats its names.
    pub(crate) fn names(&self) -> Names {
        if self.is_nameless() {
            Names::Optional
        } else {
            Names::Required
        }
    }

    pub(crate) fn corrupt(&self) -> Corruption {
        Corruption::Inode(self.id.number.0)
    }
}

fn decode(bytes: Bytes<'_>, ctx: &InodeContext<'_>) -> Option<Inode> {
    let generation = bytes.u32(0x64)?;
    let extra = bytes.u16(0x80).unwrap_or(0);
    let seed = ctx
        .sb
        .checksums
        .seed()
        .map(|seed| seed.inode(ctx.number.0, generation));
    if let Some(seed) = seed {
        let low = u32::from(bytes.u16(0x7c)?);
        let checksum = seed.record(bytes.0, extra)?;
        let valid = if extra >= 4 {
            low | (u32::from(bytes.u16(0x82)?) << 16) == checksum
        } else {
            low == checksum & 0xffff
        };
        if !valid {
            return None;
        }
    }

    let mode = bytes.u16(0)?;
    let kind = Kind::from_mode(mode)?;
    let links = bytes.u16(0x1a)?;
    if (links == 0 && ctx.names == Names::Required)
        || !extra.is_multiple_of(4)
        || 128 + usize::from(extra) > bytes.0.len()
    {
        return None;
    }
    let ro = ctx.sb.info.features.read_only_compatible;
    let links = if kind == Kind::Directory && links == 1 && ro & DIR_NLINK != 0 {
        None
    } else {
        Some(links)
    };
    let size = u64::from(bytes.u32(4)?) | (u64::from(bytes.u32(0x6c)?) << 32);
    let block_size = ctx.sb.geometry.block_size;
    if kind == Kind::File {
        if size > (1_u64 << 32) * u64::from(block_size) {
            return None;
        }
    } else if size > u64::from(u32::MAX) {
        return None;
    }

    let flags = bytes.u32(0x20)?;
    let mut blocks = u64::from(bytes.u32(0x1c)?);
    let mut block_unit = 512;
    if ro & HUGE_FILE != 0 {
        blocks |= u64::from(bytes.u16(0x74)?) << 32;
        if flags & HUGE != 0 {
            block_unit = block_size;
        }
    }
    let device = if matches!(kind, Kind::CharacterDevice | Kind::BlockDevice) {
        Some(decode_device(bytes)?)
    } else {
        None
    };

    Some(Inode {
        mount: ctx.mount,
        id: InodeId {
            number: ctx.number,
            generation,
        },
        metadata: InodeMetadata {
            kind,
            mode: mode & 0o7777,
            uid: u32::from(bytes.u16(0x02)?) | (u32::from(bytes.u16(0x78)?) << 16),
            gid: u32::from(bytes.u16(0x18)?) | (u32::from(bytes.u16(0x7a)?) << 16),
            size,
            links,
            accessed: timestamp(bytes, 0x08, extra_word(bytes, extra, 16))?,
            changed: timestamp(bytes, 0x0c, extra_word(bytes, extra, 8))?,
            modified: timestamp(bytes, 0x10, extra_word(bytes, extra, 12))?,
            created: if extra >= 20 {
                Some(timestamp(bytes, 0x90, extra_word(bytes, extra, 24))?)
            } else {
                None
            },
            device,
            access_list: AccessList::Unknown,
            default_access_list: AccessList::Unknown,
        },
        block_field: bytes.array(0x28)?,
        location: ctx.location,
        attribute_block: u64::from(bytes.u32(0x68)?) | (u64::from(bytes.u16(0x76)?) << 32),
        extra,
        seed,
        blocks,
        block_unit,
        flags,
        next_orphan: bytes.u32(0x14)?,
    })
}

fn extra_word(bytes: Bytes<'_>, extra_len: u16, field_end: u16) -> u32 {
    if extra_len >= field_end {
        bytes.u32(124 + usize::from(field_end)).unwrap_or(0)
    } else {
        0
    }
}

fn timestamp(bytes: Bytes<'_>, offset: usize, extra: u32) -> Option<Timestamp> {
    let low = i32::from_le_bytes(bytes.array(offset)?);
    let seconds = i64::from(low) + (i64::from(extra & 3) << 32);
    let nanoseconds = extra >> 2;
    if nanoseconds >= 1_000_000_000 {
        return None;
    }

    Some(Timestamp {
        seconds,
        nanoseconds,
    })
}

fn decode_device(bytes: Bytes<'_>) -> Option<DeviceNumber> {
    let old = bytes.u32(0x28)?;
    if old != 0 {
        return Some(DeviceNumber {
            major: (old >> 8) & 0xff,
            minor: old & 0xff,
        });
    }

    let new = bytes.u32(0x2c)?;
    Some(DeviceNumber {
        major: (new >> 8) & 0xfff,
        minor: (new & 0xff) | ((new >> 12) & 0xfff00),
    })
}
