//! Ext4 metadata encoders.
//!
//! Format sources: "Super Block", "Block Group Descriptors", "Block and
//! inode Bitmaps", "Index Nodes", "The Contents of inode.i_block",
//! "Directory Entries", "Checksums", and "Journal (jbd2)", Linux ext4
//! documentation, read 2026-12-29.

use crc::{Algorithm, CRC_32_ISCSI, Crc};

const CRC32C: Crc<u32> = Crc::<u32>::new(&Algorithm {
    xorout: 0,
    ..CRC_32_ISCSI
});

pub(super) fn crc32c<const N: usize>(initial: u32, pieces: [&[u8]; N]) -> u32 {
    let mut digest = CRC32C.digest_with_initial(initial.reverse_bits());
    for piece in pieces {
        digest.update(piece);
    }

    digest.finalize()
}

pub(super) fn u16_at(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn u32_at(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn bitmap(bytes: &mut [u8], used: u16, available: u16) {
    for bit in (0..usize::from(used)).chain(usize::from(available)..bytes.len() * 8) {
        bytes[bit / 8] |= 1 << (bit % 8);
    }
}

pub(super) struct Inode {
    pub(super) number: u16,
    pub(super) mode: u16,
    pub(super) links: u16,
    pub(super) first_block: u16,
    pub(super) blocks: u16,
}

impl Inode {
    pub(super) fn size(&self, bs: u16) -> u32 {
        u32::from(self.blocks) * u32::from(bs)
    }

    pub(super) fn encode(&self, bytes: &mut [u8], context: &InodeContext) {
        u16_at(bytes, 0x00, self.mode);
        u32_at(bytes, 0x04, self.size(context.block_size));
        for offset in [0x08, 0x0c, 0x10, 0x90] {
            u32_at(bytes, offset, context.time);
        }
        u16_at(bytes, 0x1a, self.links);
        u32_at(bytes, 0x1c, self.size(context.block_size) / 512);
        u32_at(bytes, 0x20, 0x80000);
        u16_at(bytes, 0x80, 32);

        let extent = &mut bytes[0x28..0x64];
        u16_at(extent, 0, 0xf30a);
        u16_at(extent, 2, 1);
        u16_at(extent, 4, 4);
        u16_at(extent, 0x10, self.blocks);
        u32_at(extent, 0x14, u32::from(self.first_block));

        let checksum = crc32c(context.seed(self.number), [&*bytes]).to_le_bytes();
        bytes[0x7c..0x7e].copy_from_slice(&checksum[..2]);
        bytes[0x82..0x84].copy_from_slice(&checksum[2..]);
    }
}

pub(super) struct InodeContext {
    pub(super) block_size: u16,
    pub(super) time: u32,
    pub(super) volume_seed: u32,
}

impl InodeContext {
    fn seed(&self, number: u16) -> u32 {
        crc32c(
            self.volume_seed,
            [&u32::from(number).to_le_bytes(), &0u32.to_le_bytes()],
        )
    }
}

pub(super) struct Directory<'a> {
    pub(super) inode: u16,
    pub(super) entries: &'a [(u16, &'a [u8])],
}

impl Directory<'_> {
    pub(super) fn encode(&self, bytes: &mut [u8], context: &InodeContext) {
        let tail = context.block_size - 12;
        let mut offset = 0;
        for (index, &(child, name)) in self.entries.iter().enumerate() {
            let len = if index + 1 == self.entries.len() {
                usize::from(tail) - offset
            } else {
                (8 + name.len()).next_multiple_of(4)
            };
            u32_at(bytes, offset, u32::from(child));
            // Directory entries and names come from the fixed image recipe.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "an entry is at most 4096 bytes"
            )]
            u16_at(bytes, offset + 4, len as u16);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "all directory names fit in a byte"
            )]
            {
                bytes[offset + 6] = name.len() as u8;
            }
            bytes[offset + 7] = 2;
            bytes[offset + 8..offset + 8 + name.len()].copy_from_slice(name);
            offset += len;
        }

        let checksum = crc32c(context.seed(self.inode), [&bytes[..usize::from(tail)]]);
        u16_at(bytes, usize::from(tail) + 4, 12);
        bytes[usize::from(tail) + 7] = 0xde;
        u32_at(bytes, usize::from(tail) + 8, checksum);
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }

    text
}
