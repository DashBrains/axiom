//! The volumes that the crash tests start from.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::bytes::{Rng, crc, le16, le32, put_split, put16, put32, split16};
use super::disk::{Image, span};
use super::walk::{Layout, RECORD, walk};

pub(super) const NOBLE: &[u8] = include_bytes!("../../../tests/images/noble-4k.sparse");
pub(super) const RESOLUTE: &[u8] = include_bytes!("../../../tests/images/resolute-4k.sparse");
pub(super) const INDEX: &[u8] = include_bytes!("../../../tests/images/index-1k.sparse");

/// Both block sizes with both forms of orphans. Those with an orphan file
/// have a stored checksum seed.
pub(super) const VOLUMES: [(&str, &[u8]); 4] = [
    (
        "list-1k",
        include_bytes!("../../../tests/images/crash-list-1k.sparse"),
    ),
    (
        "file-1k",
        include_bytes!("../../../tests/images/crash-file-1k.sparse"),
    ),
    (
        "list-4k",
        include_bytes!("../../../tests/images/crash-list-4k.sparse"),
    ),
    (
        "file-4k",
        include_bytes!("../../../tests/images/crash-file-4k.sparse"),
    ),
];

pub(super) fn unpack(packed: &[u8]) -> Vec<u8> {
    let size = usize::try_from(u64::from_le_bytes(packed[16..24].try_into().unwrap())).unwrap();
    let mut bytes = vec![0; size];
    let mut at = 32;
    for _ in 0..le32(packed, 12) {
        let start = u64::from_le_bytes(packed[at..at + 8].try_into().unwrap());
        let start = usize::try_from(start).unwrap();
        let length = le32(packed, at + 8) as usize;
        bytes[start..start + length].copy_from_slice(&packed[at + 12..at + 12 + length]);
        at += 12 + length;
    }

    bytes
}

/// The volume with this name, with old bytes in every free block, in every
/// unused inode record, and in the whole log.
pub(super) fn volume(name: &str) -> Image {
    let (_, packed) = VOLUMES
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .unwrap();
    let mut bytes = unpack(packed);
    let image = Image::new(bytes.clone());
    let layout = Layout::read(&image);
    let walked = walk(&image).unwrap();

    let mut random = Rng::new(7);
    let mut fill = |bytes: &mut [u8]| {
        for word in bytes.as_chunks_mut::<8>().0 {
            *word = (random.next() | 1).to_le_bytes();
        }
    };
    for (block, owner) in walked.owners.iter().enumerate() {
        if owner.is_none() {
            fill(&mut bytes[block * layout.block..][..layout.block]);
        }
    }
    for &block in &layout.journal[1..] {
        fill(&mut bytes[block * layout.block..][..layout.block]);
    }
    let inodes = layout.inodes_per_group * u32::try_from(layout.groups).unwrap();
    for number in layout.first_inode..=inodes {
        if !walked.tree.nodes.contains_key(&number) && layout.orphan_file != Some(number) {
            fill(&mut bytes[layout.record_at(number)..][..RECORD]);
        }
    }
    if layout.block == 4096 {
        // Loaders own the first 1,024 bytes. These look like a journal block.
        bytes[..4].copy_from_slice(&0xc03b_3998_u32.to_be_bytes());
    }

    Image::new(bytes)
}

/// Computes the checksum of the superblock again.
pub(super) fn change_superblock(image: &mut Image, change: impl FnOnce(&mut [u8])) {
    image.edit(span(1024, 1024), |sb| {
        change(sb);
        let sum = crc(u32::MAX, &sb[..0x3fc]);
        put32(sb, 0x3fc, sum);
    });
}

/// Changes an inode record and computes its checksum again.
pub(super) fn change_record(image: &mut Image, number: u32, change: impl FnOnce(&mut [u8])) {
    let layout = Layout::read(image);
    let at = layout.record_at(number);
    image.edit(span(at, RECORD), |record| {
        change(record);
        seal_record(&layout, number, record);
    });
}

pub(super) fn seal_record(layout: &Layout, number: u32, record: &mut [u8]) {
    record[0x7c..0x7e].fill(0);
    if le16(record, 0x80) >= 4 {
        record[0x82..0x84].fill(0);
    }
    let sum = crc(layout.inode_seed(number, record), record).to_le_bytes();
    record[0x7c..0x7e].copy_from_slice(&sum[..2]);
    if le16(record, 0x80) >= 4 {
        record[0x82..0x84].copy_from_slice(&sum[2..]);
    }
}

pub(super) fn number_of(image: &Image, name: &str) -> u32 {
    let tree = walk(image).unwrap().tree;
    let mut number = 2;
    for part in name.split('/').filter(|part| !part.is_empty()) {
        number = *tree
            .names
            .get(&(number, String::from(part).into_bytes()))
            .unwrap();
    }

    number
}

/// Fills `lost+found` with this many empty files.
pub(super) fn add_files(image: &mut Image, count: usize) {
    let layout = Layout::read(image);
    let walked = walk(image).unwrap();
    let total = layout.inodes_per_group * u32::try_from(layout.groups).unwrap();
    let new: Vec<u32> = (layout.first_inode..=total)
        .filter(|number| {
            !walked.tree.nodes.contains_key(number) && layout.orphan_file != Some(*number)
        })
        .take(count)
        .collect();
    assert_eq!(new.len(), count);

    let blocks: Vec<usize> = (0..layout.blocks)
        .filter(|&block| walked.owners[block] == Some(LOST_FOUND))
        .collect();
    let record = layout.record(image, LOST_FOUND);
    let seed = layout.inode_seed(LOST_FOUND, &record);
    let per_block = (layout.block - 24 - 12) / 12;
    for (index, numbers) in new.chunks(per_block).enumerate() {
        image.edit(span(blocks[index] * layout.block, layout.block), |bytes| {
            fill_directory(bytes, numbers, if index == 0 { 24 } else { 0 });
            let end = layout.block - 12;
            let sum = crc(seed, &bytes[..end]);
            put32(bytes, end + 8, sum);
        });
    }

    for group in 0..layout.groups {
        let first = u32::try_from(group).unwrap() * layout.inodes_per_group + 1;
        let used: Vec<u32> = new
            .iter()
            .filter(|&&number| (first..first + layout.inodes_per_group).contains(&number))
            .map(|number| number - first)
            .collect();
        for index in &used {
            let number = first + index;
            image.edit(span(layout.record_at(number), RECORD), |record| {
                record.copy_from_slice(&empty_file(number));
                seal_record(&layout, number, record);
            });
        }
        if !used.is_empty() {
            use_inodes(image, group, &used);
        }
    }
    change_superblock(image, |sb| {
        let free = le32(sb, 0x10) - u32::try_from(count).unwrap();
        put32(sb, 0x10, free);
    });
}

const LOST_FOUND: u32 = 11;

/// Each name has 4 bytes. The first block keeps its two dots, which take 24.
fn fill_directory(bytes: &mut [u8], numbers: &[u32], start: usize) {
    let end = bytes.len() - 12;
    let mut at = start;
    if start > 0 {
        put16(bytes, 16, 12);
    }
    for (index, number) in numbers.iter().enumerate() {
        let last = index + 1 == numbers.len();
        let length = if last { end - at } else { 12 };
        put32(bytes, at, *number);
        put16(bytes, at + 4, u16::try_from(length).unwrap());
        bytes[at + 6] = 4;
        bytes[at + 7] = 1;
        bytes[at + 8..at + 12].copy_from_slice(format!("{number:04}").as_bytes());
        at += length;
    }
}

fn empty_file(number: u32) -> [u8; RECORD] {
    let mut record = [0; RECORD];
    put16(&mut record, 0, 0o100_644);
    for at in [0x08, 0x0c, 0x10, 0x90] {
        put32(&mut record, at, 1_704_067_200);
    }
    put16(&mut record, 0x1a, 1);
    put32(&mut record, 0x20, 0x80000);
    put16(&mut record, 0x28, 0xf30a);
    put16(&mut record, 0x2c, 4);
    put32(&mut record, 0x64, number * 7);
    put16(&mut record, 0x80, 32);

    record
}

fn use_inodes(image: &mut Image, group: usize, used: &[u32]) {
    let layout = Layout::read(image);
    let mut raw = layout.descriptor(image, group);
    let count = layout.inodes_per_group as usize;
    let fresh = le16(&raw, 0x12) & 1 != 0;
    let mut sum = 0;
    let at = le32(&raw, 4) as usize * layout.block;
    image.edit(span(at, layout.block), |bitmap| {
        if fresh {
            bitmap[..count / 8].fill(0);
            bitmap[count / 8..].fill(0xff);
        }
        for &index in used {
            bitmap[index as usize / 8] |= 1 << (index % 8);
        }
        sum = crc(layout.seed, &bitmap[..count / 8]);
    });

    let flags = le16(&raw, 0x12) & !1;
    put16(&mut raw, 0x12, flags);
    put_split(&mut raw, [0x1a, 0x3a], sum);
    let free = split16(&raw, 0x0e, 0x2e) - u32::try_from(used.len()).unwrap();
    put_split(&mut raw, [0x0e, 0x2e], free);
    let unused = split16(&raw, 0x1c, 0x32).min(layout.inodes_per_group - used[used.len() - 1] - 1);
    put_split(&mut raw, [0x1c, 0x32], unused);
    put16(&mut raw, 0x1e, 0);
    let start = crc(layout.seed, &u32::try_from(group).unwrap().to_le_bytes());
    let sum = crc(start, &raw).to_le_bytes();
    raw[0x1e..0x20].copy_from_slice(&sum[..2]);
    image.edit(span(layout.descriptor_at(group), 64), |bytes| {
        bytes.copy_from_slice(&raw);
    });
}

/// The free blocks of a volume.
pub(super) fn free_blocks(image: &Image) -> Vec<usize> {
    let owners = walk(image).unwrap().owners;

    (0..owners.len())
        .filter(|&block| owners[block].is_none())
        .collect()
}

/// An extent tree with two levels of blocks.
pub(super) struct Shape<'a> {
    /// The first logical and physical block and the length of each run.
    pub(super) runs: &'a [(usize, usize, usize)],
    pub(super) runs_per_leaf: usize,
    /// Blocks for the tree itself.
    pub(super) free: &'a [usize],
}

/// Gives a file this tree. Returns the number of blocks that the tree takes.
pub(super) fn plant_tree(image: &mut Image, number: u32, shape: &Shape<'_>) -> usize {
    let layout = Layout::read(image);
    let seed = layout.inode_seed(number, &layout.record(image, number));
    let room = (layout.block - 16) / 12;
    let mut free = shape.free.iter();
    let mut plant = |depth: u16, entries: &[[u8; 12]]| {
        let block = *free.next().unwrap();
        let mut bytes = vec![0; layout.block];
        node(&mut bytes, [entries.len(), room], depth);
        bytes[12..12 + entries.len() * 12].copy_from_slice(entries.as_flattened());
        let end = 12 + room * 12;
        let sum = crc(seed, &bytes[..end]);
        put32(&mut bytes, end, sum);
        image.write(block * layout.block, &bytes);
        let first = le32(&entries[0], 0);

        index(first, block)
    };
    let leaves: Vec<_> = shape
        .runs
        .chunks(shape.runs_per_leaf)
        .map(|runs| {
            let entries: Vec<_> = runs.iter().map(|&run| extent(run)).collect();
            plant(0, &entries)
        })
        .collect();
    let nodes: Vec<_> = leaves.chunks(room).map(|leaves| plant(1, leaves)).collect();
    let used = leaves.len() + nodes.len();

    let blocks: usize = shape.runs.iter().map(|run| run.2).sum();
    change_record(image, number, |record| {
        put32(record, 4, u32::try_from(blocks * layout.block).unwrap());
        let sectors = (blocks + used) * layout.block / 512;
        put32(record, 0x1c, u32::try_from(sectors).unwrap());
        record[0x28..0x64].fill(0);
        node(&mut record[0x28..0x64], [nodes.len(), 4], 2);
        record[0x34..0x34 + nodes.len() * 12].copy_from_slice(nodes.as_flattened());
    });

    used
}

/// Writes the head of a node with this number of entries and room.
fn node(bytes: &mut [u8], counts: [usize; 2], depth: u16) {
    put16(bytes, 0, 0xf30a);
    put16(bytes, 2, u16::try_from(counts[0]).unwrap());
    put16(bytes, 4, u16::try_from(counts[1]).unwrap());
    put16(bytes, 6, depth);
}

fn extent((logical, physical, length): (usize, usize, usize)) -> [u8; 12] {
    let mut entry = [0; 12];
    put32(&mut entry, 0, u32::try_from(logical).unwrap());
    put16(&mut entry, 4, u16::try_from(length).unwrap());
    put32(&mut entry, 8, u32::try_from(physical).unwrap());

    entry
}

fn index(logical: u32, block: usize) -> [u8; 12] {
    let mut entry = [0; 12];
    put32(&mut entry, 0, logical);
    put32(&mut entry, 4, u32::try_from(block).unwrap());

    entry
}
