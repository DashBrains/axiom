use std::fmt;

use crate::BlockSize;
use crate::encode::{Directory, Inode, InodeContext, bitmap, crc32c, hex, u16_at, u32_at};

const BLOCKS: u16 = 2048;
const INODES: u16 = 128;
const INODE_BYTES: u16 = 256;
const DESCRIPTOR_BYTES: usize = 64;
const JOURNAL_BLOCKS: u16 = 1024;
const ROOT_INODE: u16 = 2;
const JOURNAL_INODE: u16 = 8;
const LOST_FOUND_INODE: u16 = 11;
const UUID: [u8; 16] = *b"AXIOM-MKEXT4-001";
const TIME: u32 = 0x6592_0080;
const ROOT_NAMES: &[(u16, &[u8])] = &[
    (ROOT_INODE, b"."),
    (ROOT_INODE, b".."),
    (LOST_FOUND_INODE, b"lost+found"),
];
const LOST_FOUND_NAMES: &[(u16, &[u8])] = &[(LOST_FOUND_INODE, b"."), (ROOT_INODE, b"..")];

struct Layout {
    block_size: BlockSize,
    first_block: u16,
    inodes: [Inode; 3],
}

impl Layout {
    fn new(block_size: BlockSize) -> Self {
        let first_block = u16::from(block_size == BlockSize::KiB1);
        let root = first_block + 4 + (INODES * INODE_BYTES) / block_size.bytes();

        Self {
            block_size,
            first_block,
            inodes: [
                Inode {
                    number: ROOT_INODE,
                    mode: 0o40755,
                    links: 3,
                    first_block: root,
                    blocks: 1,
                },
                Inode {
                    number: JOURNAL_INODE,
                    mode: 0o100600,
                    links: 1,
                    first_block: root + 2,
                    blocks: JOURNAL_BLOCKS,
                },
                Inode {
                    number: LOST_FOUND_INODE,
                    mode: 0o40700,
                    links: 2,
                    first_block: root + 1,
                    blocks: 1,
                },
            ],
        }
    }

    fn inode_offset(&self, number: u16) -> usize {
        self.block_offset(self.first_block + 4) + usize::from(number - 1) * usize::from(INODE_BYTES)
    }

    fn block_offset(&self, block: u16) -> usize {
        usize::from(block) * usize::from(self.block_size.bytes())
    }

    fn block<'a>(&self, bytes: &'a mut [u8], block: u16) -> &'a mut [u8] {
        let start = self.block_offset(block);
        let end = start + usize::from(self.block_size.bytes());
        &mut bytes[start..end]
    }

    fn used_end(&self) -> u16 {
        self.inodes[1].first_block + JOURNAL_BLOCKS
    }
}

/// The `empty` image and its expected contents.
pub struct EmptyImage {
    layout: Layout,
    bytes: Vec<u8>,
}

impl EmptyImage {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Emits the expected inode metadata, directory names, and journal bytes.
    pub fn manifest(&self) -> impl fmt::Display + '_ {
        Manifest(&self.layout)
    }
}

/// Builds a volume with one group, root, lost+found, and an internal journal.
pub fn empty(block_size: BlockSize) -> EmptyImage {
    let layout = Layout::new(block_size);
    let mut bytes = vec![0; layout.block_offset(BLOCKS)];
    let seed = crc32c(u32::MAX, [&UUID]);
    let context = InodeContext {
        block_size: block_size.bytes(),
        time: TIME,
        volume_seed: seed,
    };

    write_group(&mut bytes, &layout, seed);
    let [root, journal, lost_found] = &layout.inodes;
    for inode in &layout.inodes {
        let offset = layout.inode_offset(inode.number);
        inode.encode(
            &mut bytes[offset..offset + usize::from(INODE_BYTES)],
            &context,
        );
    }
    Directory {
        inode: root.number,
        entries: ROOT_NAMES,
    }
    .encode(layout.block(&mut bytes, root.first_block), &context);
    Directory {
        inode: lost_found.number,
        entries: LOST_FOUND_NAMES,
    }
    .encode(layout.block(&mut bytes, lost_found.first_block), &context);
    let journal = layout.block(&mut bytes, journal.first_block);
    let header = journal_header(block_size);
    journal[..header.len()].copy_from_slice(&header);

    write_superblock(&mut bytes, &layout);
    EmptyImage { layout, bytes }
}

fn write_group(bytes: &mut [u8], layout: &Layout, seed: u32) {
    let first = layout.first_block;
    let used = layout.used_end() - first;
    let block_bits = layout.block(bytes, first + 2);
    bitmap(block_bits, used, BLOCKS - first);
    let block_sum = crc32c(seed, [&*block_bits]).to_le_bytes();
    let inode_bits = layout.block(bytes, first + 3);
    bitmap(inode_bits, LOST_FOUND_INODE, INODES);
    let inode_sum = crc32c(seed, [&inode_bits[..usize::from(INODES / 8)]]).to_le_bytes();

    let descriptor = &mut layout.block(bytes, first + 1)[..DESCRIPTOR_BYTES];
    u32_at(descriptor, 0x00, u32::from(first + 2));
    u32_at(descriptor, 0x04, u32::from(first + 3));
    u32_at(descriptor, 0x08, u32::from(first + 4));
    u16_at(descriptor, 0x0c, BLOCKS - layout.used_end());
    u16_at(descriptor, 0x0e, INODES - LOST_FOUND_INODE);
    u16_at(descriptor, 0x10, 2);
    u16_at(descriptor, 0x12, 4);
    descriptor[0x18..0x1a].copy_from_slice(&block_sum[..2]);
    descriptor[0x1a..0x1c].copy_from_slice(&inode_sum[..2]);
    u16_at(descriptor, 0x1c, INODES - LOST_FOUND_INODE);
    descriptor[0x38..0x3a].copy_from_slice(&block_sum[2..]);
    descriptor[0x3a..0x3c].copy_from_slice(&inode_sum[2..]);
    let sum = crc32c(seed, [&0u32.to_le_bytes(), &*descriptor]).to_le_bytes();
    descriptor[0x1e..0x20].copy_from_slice(&sum[..2]);
}

fn write_superblock(bytes: &mut [u8], layout: &Layout) {
    let journal = &layout.inodes[1];
    let offset = layout.inode_offset(journal.number);
    let mut blocks = [0; 60];
    blocks.copy_from_slice(&bytes[offset + 0x28..offset + 0x64]);

    let bs = layout.block_size;
    let block = &mut bytes[1024..2048];
    u32_at(block, 0x00, u32::from(INODES));
    u32_at(block, 0x04, u32::from(BLOCKS));
    u32_at(block, 0x0c, u32::from(BLOCKS - layout.used_end()));
    u32_at(block, 0x10, u32::from(INODES - LOST_FOUND_INODE));
    u32_at(block, 0x14, u32::from(layout.first_block));
    u32_at(block, 0x18, bs.log());
    u32_at(block, 0x1c, bs.log());
    u32_at(block, 0x20, u32::from(bs.bytes()) * 8);
    u32_at(block, 0x24, u32::from(bs.bytes()) * 8);
    u32_at(block, 0x28, u32::from(INODES));
    u32_at(block, 0x30, TIME);
    u16_at(block, 0x36, u16::MAX);
    u16_at(block, 0x38, 0xef53);
    u16_at(block, 0x3a, 1);
    u16_at(block, 0x3c, 2);
    u32_at(block, 0x40, TIME);
    u32_at(block, 0x4c, 1);
    u32_at(block, 0x54, u32::from(LOST_FOUND_INODE));
    u16_at(block, 0x58, INODE_BYTES);
    u32_at(block, 0x5c, 0x0c);
    u32_at(block, 0x60, 0x02c2);
    u32_at(block, 0x64, 0x046b);
    block[0x68..0x78].copy_from_slice(&UUID);
    u32_at(block, 0xe0, u32::from(JOURNAL_INODE));
    block[0xfd] = 1;
    u16_at(block, 0xfe, 64);
    u32_at(block, 0x100, 0x000c);
    u32_at(block, 0x108, TIME);
    block[0x10c..0x148].copy_from_slice(&blocks);
    u32_at(block, 0x14c, journal.size(bs.bytes()));
    u16_at(block, 0x15c, 32);
    u16_at(block, 0x15e, 32);
    block[0x174] = 4;
    block[0x175] = 1;
    u32_at(block, 0x268, u32::from(LOST_FOUND_INODE));

    let checksum = crc32c(u32::MAX, [&block[..0x3fc]]);
    u32_at(block, 0x3fc, checksum);
}

fn journal_header(size: BlockSize) -> [u8; 0x44] {
    let mut bytes = [0; 0x44];
    for (offset, value) in [
        (0x00, 0xc03b_3998u32),
        (0x04, 4),
        (0x0c, u32::from(size.bytes())),
        (0x10, u32::from(JOURNAL_BLOCKS)),
        (0x14, 1),
        (0x18, 1),
        (0x40, 1),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    bytes[0x30..0x40].copy_from_slice(&UUID);

    bytes
}

struct Manifest<'a>(&'a Layout);

impl fmt::Display for Manifest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let layout = self.0;
        for inode in &layout.inodes {
            let kind = if inode.number == JOURNAL_INODE {
                "regular"
            } else {
                "directory"
            };
            writeln!(
                f,
                "inode {} {kind} {:04o} 0 0 0 {} {} {TIME:08x} {} {}",
                inode.number,
                inode.mode & 0o7777,
                inode.size(layout.block_size.bytes()),
                inode.links,
                inode.first_block,
                inode.blocks,
            )?;
        }
        for (directory, entries) in [
            (ROOT_INODE, ROOT_NAMES),
            (LOST_FOUND_INODE, LOST_FOUND_NAMES),
        ] {
            for &(child, name) in entries {
                writeln!(f, "dir {directory} {child} {}", hex(name))?;
            }
        }
        writeln!(f, "journal {}", hex(&journal_header(layout.block_size)))
    }
}
