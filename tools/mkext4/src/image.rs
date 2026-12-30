//! Volume layout and metadata encoding.
//! Format sources: "Super Block", "Block Group Descriptors", "Block and inode
//! Bitmaps", and "Journal (jbd2)", Linux ext4 documentation, read 2026-12-29.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write as _};

use crate::BlockSize;
use crate::encode::{Node, NodeContext, crc32c, hex, u16_at, u32_at};

pub(crate) const ROOT: u32 = 2;
pub(crate) const JOURNAL: u32 = 8;
pub(crate) const LOST_FOUND: u32 = 11;
pub(crate) const JOURNAL_BLOCKS: u16 = 1024;
const INODES: u32 = 128;
const INODE_BYTES: u16 = 256;
const UUID: [u8; 16] = *b"AXIOM-MKEXT4-001";
pub(crate) const TIME: u32 = 0x6592_0080;

/// A sparse filesystem image and the expected contents from its recipe.
pub struct Image {
    blocks: BTreeMap<u32, Vec<u8>>,
    block_size: BlockSize,
    total: u32,
    manifest: String,
}

impl Image {
    pub fn size(&self) -> u64 {
        u64::from(self.total) * u64::from(self.block_size.bytes())
    }

    pub fn manifest(&self) -> &str {
        &self.manifest
    }

    /// Copies a byte range, supplying zeros for unwritten image ranges.
    ///
    /// # Errors
    ///
    /// The requested range extends past the end of the image.
    pub fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        if offset
            .checked_add(buffer.len() as u64)
            .is_none_or(|end| end > self.size())
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }

        let bs = u64::from(self.block_size.bytes());
        let mut at = offset;
        let mut remaining = buffer;
        while !remaining.is_empty() {
            let index = u32::try_from(at / bs).map_err(io::Error::other)?;
            let start = usize::try_from(at % bs).map_err(io::Error::other)?;
            let limit = (usize::from(self.block_size.bytes()) - start).min(remaining.len());
            let (out, tail) = remaining.split_at_mut(limit);
            if let Some(block) = self.blocks.get(&index) {
                out.copy_from_slice(&block[start..start + limit]);
            } else {
                out.fill(0);
            }
            at += limit as u64;
            remaining = tail;
        }

        Ok(())
    }

    pub(crate) fn dense(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.total as usize * usize::from(self.block_size.bytes())];
        let bs = usize::from(self.block_size.bytes());
        for (&number, block) in &self.blocks {
            let start = number as usize * bs;
            bytes[start..start + bs].copy_from_slice(block);
        }

        bytes
    }

    /// Writes nonzero blocks and sets the length of the underlying file.
    ///
    /// # Errors
    ///
    /// An I/O failure writing the image.
    pub fn write_sparse(&self, file: &mut File) -> io::Result<()> {
        let size = u64::from(self.block_size.bytes());
        for (&number, block) in &self.blocks {
            if block.iter().any(|&byte| byte != 0) {
                file.seek(SeekFrom::Start(u64::from(number) * size))?;
                file.write_all(block)?;
            }
        }

        file.set_len(self.size())
    }
}

pub(crate) struct Builder {
    blocks: BTreeMap<u32, Vec<u8>>,
    pub(crate) size: BlockSize,
    total: u32,
    first: u32,
    groups: u32,
    group_blocks: u32,
    allocated: Vec<bool>,
    pub(crate) nodes: Vec<Node>,
    pub(crate) manifest: String,
    pub(crate) seed: u32,
    next: u32,
}

impl Builder {
    pub(crate) fn new(size: BlockSize, total: u32) -> Self {
        let first = u32::from(size == BlockSize::KiB1);
        let group_blocks = u32::from(size.bytes()) * 8;
        let groups = (total - first).div_ceil(group_blocks);
        let mut builder = Self {
            blocks: BTreeMap::new(),
            size,
            total,
            first,
            groups,
            group_blocks,
            allocated: vec![false; total as usize],
            nodes: Vec::new(),
            manifest: String::new(),
            seed: crc32c(u32::MAX, [&UUID]),
            next: first
                + 2
                + 2 * groups
                + groups * (INODES * u32::from(INODE_BYTES) / u32::from(size.bytes())),
        };
        builder.allocated[..builder.next as usize].fill(true);
        if groups > 1 {
            let backup = builder.group_first(1) as usize;
            builder.allocated[backup..backup + 2].fill(true);
        }

        builder
    }

    pub(crate) fn allocate(&mut self, length: u16) -> u32 {
        let first = self.next;
        let end = first + u32::from(length);
        self.allocated[first as usize..end as usize].fill(true);
        self.next = end;

        first
    }

    pub(crate) fn allocate_group(&mut self, group: u32) -> u32 {
        let first = self.group_first(group) + if group == 1 { 2 } else { 0 };
        self.allocated[first as usize] = true;

        first
    }

    pub(crate) fn block_mut(&mut self, number: u32) -> &mut [u8] {
        let len = usize::from(self.size.bytes());
        self.blocks.entry(number).or_insert_with(|| vec![0; len])
    }

    pub(crate) fn group_first(&self, group: u32) -> u32 {
        self.first + group * self.group_blocks
    }

    fn inode_table(&self, group: u32) -> u32 {
        let blocks_per_table = INODES * u32::from(INODE_BYTES) / u32::from(self.size.bytes());
        self.first + 2 + 2 * self.groups + group * blocks_per_table
    }

    #[expect(
        clippy::expect_used,
        reason = "fixed recipe counts fit and writing to String cannot fail"
    )]
    pub(crate) fn finish(mut self) -> Image {
        let mut nodes = std::mem::take(&mut self.nodes);
        nodes.sort_by_key(|node| node.number);
        let mut inode_bits = vec![false; (self.groups * INODES) as usize];
        inode_bits[..10].fill(true);
        for node in &nodes {
            inode_bits[(node.number - 1) as usize] = true;
        }
        let mut descriptors = Vec::new();
        for group in 0..self.groups {
            descriptors.extend(self.write_group(
                group,
                GroupInodes {
                    nodes: &nodes,
                    used: &inode_bits,
                },
            ));
        }
        let primary = self.first + 1;
        self.block_mut(primary)[..descriptors.len()].copy_from_slice(&descriptors);
        if self.groups > 1 {
            let backup = self.group_first(1) + 1;
            self.block_mut(backup)[..descriptors.len()].copy_from_slice(&descriptors);
        }

        let mut journal_backup = [0; 60];
        for node in &nodes {
            let ctx = NodeContext {
                size: self.size,
                seed: self.seed,
            };
            let bytes = node.encode(ctx);
            let group = (node.number - 1) / INODES;
            let within = ((node.number - 1) % INODES) as usize * usize::from(INODE_BYTES);
            let bs = usize::from(self.size.bytes());
            let block = self.inode_table(group)
                + u32::try_from(within / bs).expect("inode table offset fits");
            let offset = within % bs;
            self.block_mut(block)[offset..offset + usize::from(INODE_BYTES)]
                .copy_from_slice(&bytes);
            node.describe(&mut self.manifest);
            if node.number == JOURNAL {
                journal_backup.copy_from_slice(&bytes[0x28..0x64]);
            }
        }

        let used_blocks = self.allocated[self.first as usize..]
            .iter()
            .filter(|&&bit| bit)
            .count();
        let used_inodes = inode_bits.iter().filter(|&&bit| bit).count();
        let free = Free {
            blocks: self.total - self.first - u32::try_from(used_blocks).expect("block count fits"),
            inodes: self.groups * INODES - u32::try_from(used_inodes).expect("inode count fits"),
        };
        let superblock = self.superblock(&journal_backup, SuperCopy { free, group: 0 });
        let primary = if self.first == 1 { 0 } else { 1024 };
        self.block_mut(self.first)[primary..primary + 1024].copy_from_slice(&superblock);
        if self.groups > 1 {
            let backup = self.superblock(&journal_backup, SuperCopy { free, group: 1 });
            let block = self.group_first(1);
            self.block_mut(block)[..1024].copy_from_slice(&backup);
        }
        writeln!(self.manifest, "journal {}", hex(&journal_header(self.size)))
            .expect("writing to String");
        Image {
            blocks: self.blocks,
            block_size: self.size,
            total: self.total,
            manifest: self.manifest,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "each group has at most 32768 blocks and 128 inodes"
    )]
    fn write_group(&mut self, group: u32, inodes: GroupInodes<'_>) -> [u8; 64] {
        let index = group as usize * INODES as usize;
        let used = &inodes.used[index..index + INODES as usize];
        let unused = used.iter().rev().take_while(|&&bit| !bit).count();
        let free_inodes = used.iter().filter(|&&bit| !bit).count();
        let directories = inodes
            .nodes
            .iter()
            .filter(|node| (node.number - 1) / INODES == group && node.is_dir())
            .count();
        let first = self.group_first(group);
        let available = (self.total - first).min(self.group_blocks);
        let bits = &self.allocated[first as usize..(first + available) as usize];
        let free_blocks = bits.iter().filter(|&&bit| !bit).count();
        let block_bits = bitmap(bits, usize::from(self.size.bytes()));
        let inode_bits = bitmap(used, usize::from(self.size.bytes()));
        let block_sum = crc32c(self.seed, [&block_bits]).to_le_bytes();
        let inode_sum = crc32c(self.seed, [&inode_bits[..INODES as usize / 8]]).to_le_bytes();
        let block_bitmap = self.first + 2 + group;
        let inode_bitmap = block_bitmap + self.groups;
        self.blocks.insert(block_bitmap, block_bits);
        self.blocks.insert(inode_bitmap, inode_bits);

        let mut descriptor = [0; 64];
        u32_at(&mut descriptor, 0, block_bitmap);
        u32_at(&mut descriptor, 4, inode_bitmap);
        u32_at(&mut descriptor, 8, self.inode_table(group));
        for (field, value) in [
            (0x0c, free_blocks),
            (0x0e, free_inodes),
            (0x10, directories),
            (0x1c, unused),
        ] {
            u16_at(
                &mut descriptor,
                field,
                u16::try_from(value).expect("group count fits"),
            );
        }
        u16_at(&mut descriptor, 0x12, 4);
        descriptor[0x18..0x1a].copy_from_slice(&block_sum[..2]);
        descriptor[0x1a..0x1c].copy_from_slice(&inode_sum[..2]);
        descriptor[0x38..0x3a].copy_from_slice(&block_sum[2..]);
        descriptor[0x3a..0x3c].copy_from_slice(&inode_sum[2..]);
        let sum = crc32c(self.seed, [&group.to_le_bytes(), &descriptor]).to_le_bytes();
        descriptor[0x1e..0x20].copy_from_slice(&sum[..2]);

        descriptor
    }

    fn superblock(&self, journal: &[u8; 60], copy: SuperCopy) -> [u8; 1024] {
        let SuperCopy { free, group } = copy;
        let mut block = [0; 1024];
        for (field, value) in [
            (0x00, self.groups * INODES),
            (0x04, self.total),
            (0x0c, free.blocks),
            (0x10, free.inodes),
            (0x14, self.first),
            (0x18, self.size.log()),
            (0x1c, self.size.log()),
            (0x20, self.group_blocks),
            (0x24, self.group_blocks),
            (0x28, INODES),
            (0x30, TIME),
            (0x40, TIME),
            (0x4c, 1),
            (0x54, LOST_FOUND),
            (0x5c, 0x0c),
            (0x60, 0x02c2),
            (0x64, 0x046b),
            (0xe0, JOURNAL),
            (0x100, 0x000c),
            (0x108, TIME),
            (
                0x14c,
                u32::from(JOURNAL_BLOCKS) * u32::from(self.size.bytes()),
            ),
            (0x268, LOST_FOUND),
        ] {
            u32_at(&mut block, field, value);
        }
        for (field, value) in [
            (0x36, u16::MAX),
            (0x38, 0xef53),
            (0x3a, 1),
            (0x3c, 2),
            (0x58, 256),
            (0x5a, group),
            (0xfe, 64),
            (0x15c, 32),
            (0x15e, 32),
        ] {
            u16_at(&mut block, field, value);
        }

        block[0x68..0x78].copy_from_slice(&UUID);
        block[0xfd] = 1;
        block[0x10c..0x148].copy_from_slice(journal);
        block[0x174] = 4;
        block[0x175] = 1;
        let sum = crc32c(u32::MAX, [&block[..0x3fc]]);
        u32_at(&mut block, 0x3fc, sum);

        block
    }
}

#[derive(Clone, Copy)]
struct Free {
    blocks: u32,
    inodes: u32,
}

fn bitmap(used: &[bool], bytes: usize) -> Vec<u8> {
    let mut bits = vec![0; bytes];
    for bit in 0..bytes * 8 {
        if used.get(bit).copied().unwrap_or(true) {
            bits[bit / 8] |= 1 << (bit % 8);
        }
    }

    bits
}

pub(crate) fn journal_header(size: BlockSize) -> [u8; 68] {
    let mut bytes = [0; 68];
    for (offset, value) in [
        (0, 0xc03b_3998_u32),
        (4, 4),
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

struct GroupInodes<'a> {
    nodes: &'a [Node],
    used: &'a [bool],
}

struct SuperCopy {
    free: Free,
    group: u16,
}
