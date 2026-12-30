//! Big-endian records in the internal journal.

use crate::checksum::crc32c;
use crate::disk_bytes::Bytes;
use crate::superblock::Superblock;

use super::Refusal;

pub(super) const MAGIC: u32 = 0xc03b_3998;
const OWNER: u32 = 0x4158_494f;
const REVOKE: u32 = 0x1;
const WIDE: u32 = 0x2;
const CSUM_V3: u32 = 0x10;
const MIN_LOG_LENGTH: u32 = 1024;

pub(super) const DESCRIPTOR: u32 = 1;
pub(super) const COMMIT: u32 = 2;
pub(super) const REVOKE_BLOCK: u32 = 5;

pub(super) fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Bytes(bytes).array(at).map(u32::from_be_bytes)
}

pub(super) fn block_checksum(initial: u32, block: &[u8], field: usize) -> Option<u32> {
    let (before, rest) = block.split_at_checked(field)?;
    let after = rest.get(4..)?;
    Some(crc32c(initial, [before, &[0; 4], after]))
}

pub(super) struct Header {
    pub(super) length: u32,
    pub(super) sequence: u32,
    pub(super) start: u32,
    pub(super) owned: bool,
    pub(super) seed: Option<u32>,
    pub(super) wide: bool,
}

impl Header {
    pub(super) fn parse(
        bytes: &[u8],
        sb: &Superblock<'_>,
        inode_blocks: u64,
    ) -> Result<Self, Refusal> {
        let block = bytes.get(..1024).ok_or(Refusal::Header)?;
        let length = be32(block, 0x10).ok_or(Refusal::Header)?;
        let start = be32(block, 0x1c).ok_or(Refusal::Header)?;
        let features = be32(block, 0x28).ok_or(Refusal::Header)?;
        if be32(block, 0) != Some(MAGIC) {
            return Err(Refusal::Header);
        }
        match be32(block, 4) {
            Some(4) => {}
            Some(3) => return Err(Refusal::Unsupported),
            _ => return Err(Refusal::Header),
        }

        if features & CSUM_V3 != 0 && block_checksum(u32::MAX, block, 0xfc) != be32(block, 0xfc) {
            return Err(Refusal::Header);
        }
        if be32(block, 0x20).is_some_and(|error| error != 0) {
            return Err(Refusal::HasErrors);
        }
        if length != 0 && start >= length {
            return Err(Refusal::Header);
        }
        if be32(block, 0x0c) != u32::try_from(bytes.len()).ok()
            || be32(block, 0x14) != Some(1)
            || length < MIN_LOG_LENGTH
            || u64::from(length) > inode_blocks
            || be32(block, 0x24) != Some(0)
            || be32(block, 0x2c) != Some(0)
            || features & !(REVOKE | WIDE | CSUM_V3) != 0
        {
            return Err(Refusal::Unsupported);
        }

        let seed = if features & CSUM_V3 != 0 {
            if Bytes(block).byte(0x50) != Some(4) {
                return Err(Refusal::Unsupported);
            }
            let uuid = Bytes(block).array::<16>(0x30).ok_or(Refusal::Header)?;
            Some(crc32c(u32::MAX, [&uuid]))
        } else {
            None
        };

        let owned = mark_matches(block, sb).ok_or(Refusal::Header)?;
        if owned && (start > 1 || seed.is_none()) {
            return Err(Refusal::Header);
        }

        Ok(Self {
            length,
            sequence: be32(block, 0x18).ok_or(Refusal::Header)?,
            start,
            owned,
            seed,
            wide: features & WIDE != 0,
        })
    }
}

fn mark_matches(header: &[u8], sb: &Superblock<'_>) -> Option<bool> {
    let journal_prefix = header.get(..0xf8)?;
    let mount = sb.0.get(0x2c..0x36)?;
    let last_check = sb.0.get(0x40..0x44)?;
    let checksum = crc32c(u32::MAX, [journal_prefix, mount, last_check]);

    Some(be32(header, 0xf4) == Some(OWNER) && be32(header, 0xf8) == Some(checksum))
}

pub(super) fn has_commit_word(block: &[u8]) -> bool {
    be32(block, 0x2c) == Some(OWNER)
}

#[derive(Clone, Copy)]
pub(super) struct Tag {
    pub(super) target: u64,
    pub(super) checksum: u32,
    pub(super) escaped: bool,
    pub(super) valid: bool,
}

pub(super) struct Tags<'a> {
    bytes: &'a [u8],
    first: bool,
    ended: bool,
    wide: bool,
}

impl<'a> Tags<'a> {
    pub(super) fn new(block: &'a [u8], header: &Header) -> Option<Self> {
        let end = block.len().checked_sub(4)?;
        Some(Self {
            bytes: block.get(12..end)?,
            first: true,
            ended: false,
            wide: header.wide,
        })
    }

    pub(super) fn next(&mut self) -> Result<Option<Tag>, Refusal> {
        if self.ended {
            return Ok(None);
        }

        let (tag, following) = self.bytes.split_at_checked(16).ok_or(Refusal::Log)?;
        let lo = be32(tag, 0).ok_or(Refusal::Log)?;
        let flags = be32(tag, 4).ok_or(Refusal::Log)?;
        let hi = be32(tag, 8).ok_or(Refusal::Log)?;
        let checksum = be32(tag, 12).ok_or(Refusal::Log)?;
        let same_uuid = flags & 2 != 0;
        let mut valid = flags & !0xb == 0 && (self.wide || hi == 0) && same_uuid != self.first;
        self.bytes = if same_uuid {
            following
        } else {
            let (uuid, rest) = following.split_at_checked(16).ok_or(Refusal::Log)?;
            valid &= uuid == [0; 16];
            rest
        };
        self.first = false;
        self.ended = flags & 8 != 0;

        Ok(Some(Tag {
            target: u64::from(lo) | (u64::from(if self.wide { hi } else { 0 }) << 32),
            checksum,
            escaped: flags & 1 != 0,
            valid,
        }))
    }
}
