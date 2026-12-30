//! Metadata checksums over byte ranges selected by the caller.
//!
//! Format sources: "Checksums", "Block Group Descriptors", "Index Nodes",
//! "The Contents of inode.i_block", "Directory Entries", and "Extended
//! Attributes", Linux ext4 documentation, read 2026-12-29.

use crc::{Algorithm, CRC_32_ISCSI, Crc, Table};

/// Takes 16 bytes at a time with 16 KiB of tables, because every block of the
/// journal is checksummed several times.
static CRC32C: Crc<u32, Table<16>> = Crc::<u32, Table<16>>::new(&Algorithm {
    xorout: 0,
    ..CRC_32_ISCSI
});

pub(crate) fn crc32c<const N: usize>(initial: u32, pieces: [&[u8]; N]) -> u32 {
    // crc takes the initial value before reflecting it. The ext4 seed is
    // already in reflected register order.
    let mut digest = CRC32C.digest_with_initial(initial.reverse_bits());
    for piece in pieces {
        digest.update(piece);
    }

    digest.finalize()
}

/// Checksums the primary superblock up to its checksum field.
pub fn superblock(bytes: &[u8; 1024]) -> u32 {
    crc32c(u32::MAX, [&bytes[..0x3fc]])
}

/// CRC32C state shared by the metadata of a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetadataSeed(u32);

impl MetadataSeed {
    /// Uses the UUID on a volume without an explicit checksum seed.
    pub fn from_uuid(uuid: &[u8; 16]) -> Self {
        Self(crc32c(u32::MAX, [uuid]))
    }

    /// Uses the saved seed on a volume with the seed feature.
    pub fn from_stored(seed: u32) -> Self {
        Self(seed)
    }

    /// Checksums the descriptor, including a zero in its checksum field.
    /// Returns `None` if the field is missing.
    pub fn descriptor(self, group: u32, bytes: &[u8]) -> Option<u16> {
        let (prefix, suffix) = descriptor_parts(bytes)?;
        let sum = crc32c(self.0, [&group.to_le_bytes(), prefix, &[0; 2], suffix]);
        let [low, high, _, _] = sum.to_le_bytes();

        Some(u16::from_le_bytes([low, high]))
    }

    /// Checksums the bitmap's inode bits. The caller omits block padding.
    pub fn inode_bitmap(self, bytes: &[u8]) -> u32 {
        crc32c(self.0, [bytes])
    }

    /// Checksums the bits of a full group. The caller omits block padding.
    pub(crate) fn block_bitmap(self, bytes: &[u8]) -> u32 {
        crc32c(self.0, [bytes])
    }

    /// Derives the seed for a particular inode and its metadata blocks.
    pub fn inode(self, number: u32, generation: u32) -> InodeSeed {
        InodeSeed(crc32c(
            self.0,
            [&number.to_le_bytes(), &generation.to_le_bytes()],
        ))
    }

    /// Checksums an external attribute block, with its checksum field zero.
    /// Returns `None` if the field is missing.
    pub fn attribute_block(self, block: u64, bytes: &[u8]) -> Option<u32> {
        let (prefix, rest) = bytes.split_at_checked(0x10)?;
        let suffix = rest.get(4..)?;

        Some(crc32c(
            self.0,
            [&block.to_le_bytes(), prefix, &[0; 4], suffix],
        ))
    }
}

/// CRC32C state for metadata belonging to an inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InodeSeed(u32);

impl InodeSeed {
    /// Checksums a complete inode with each present checksum half zeroed.
    /// With fewer than four extra bytes, no high half exists. Its usual
    /// byte positions, if present in the record, are hashed as stored.
    /// Returns `None` if a checksum field is missing from the supplied bytes.
    pub fn record(self, bytes: &[u8], extra_size: u16) -> Option<u32> {
        let (prefix, rest) = bytes.split_at_checked(0x7c)?;
        let rest = rest.get(2..)?;
        if extra_size < 4 {
            return Some(crc32c(self.0, [prefix, &[0; 2], rest]));
        }

        let (middle, rest) = rest.split_at_checked(0x82 - 0x7e)?;
        let suffix = rest.get(2..)?;

        Some(crc32c(self.0, [prefix, &[0; 2], middle, &[0; 2], suffix]))
    }

    pub(crate) fn orphan_block(self, block: u64, entries: &[u8]) -> u32 {
        crc32c(self.0, [&block.to_le_bytes(), entries])
    }

    /// Checksums the bytes before the tail of an extent or directory leaf block.
    pub fn block_prefix(self, bytes: &[u8]) -> u32 {
        crc32c(self.0, [bytes])
    }

    /// Checksums an index block's prefix through its used entries, followed by
    /// the tail's reserved bytes and a zero checksum.
    pub fn directory_index(self, prefix: &[u8], tail: &[u8; 8]) -> u32 {
        crc32c(self.0, [prefix, &tail[..4], &[0; 4]])
    }
}

/// Checksums a legacy descriptor, skipping the checksum field entirely.
/// Returns `None` if the field is missing.
pub fn legacy_descriptor(uuid: &[u8; 16], group: u32, bytes: &[u8]) -> Option<u16> {
    let (prefix, suffix) = descriptor_parts(bytes)?;

    let mut digest = u16::MAX;
    for part in [uuid.as_slice(), &group.to_le_bytes(), prefix, suffix] {
        for &byte in part {
            digest ^= u16::from(byte);
            for _ in 0..8 {
                let polynomial = if digest & 1 == 0 { 0 } else { 0xa001 };
                digest = (digest >> 1) ^ polynomial;
            }
        }
    }

    Some(digest)
}

fn descriptor_parts(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (prefix, rest) = bytes.split_at_checked(0x1e)?;
    let suffix = rest.get(2..)?;

    Some((prefix, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_inode_checksum_bytes_are_masked_only_when_the_field_exists() {
        let seed = MetadataSeed::from_uuid(&[0x37; 16]).inode(7, 3);
        let mut inode = [0; 256];
        for extra in [3, 4] {
            inode[0x80..0x82].copy_from_slice(&u16::to_le_bytes(extra));
            let baseline = seed.record(&inode, extra);
            inode[0x82..0x84].copy_from_slice(&[0xa5, 0xff]);
            let changed = seed.record(&inode, extra);
            assert_eq!(baseline == changed, extra == 4);
            inode[0x82..0x84].fill(0);
        }
    }
}
