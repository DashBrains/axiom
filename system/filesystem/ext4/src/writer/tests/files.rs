//! The volumes that the crash tests start from.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use super::bytes::{Rng, crc, le16, le32, put_split, put16, put32, split16};
use super::disk::{Image, span};
use super::std;
use super::walk::{Layout, RECORD, walk, walk_owners};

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

/// The volume with this name and more groups, all in one flexible group. With 1
/// KiB blocks, 64 descriptors fill 4 blocks.
pub(super) fn wide_volume(name: &str, groups: usize) -> Image {
    let old = volume(name);
    let layout = Layout::read(&old);
    let mut bytes = old.bytes(0, old.len());
    let blocks = layout.first + groups * layout.per_group;
    bytes.resize(blocks * layout.block, 0);
    let mut image = Image::new(bytes);
    for group in layout.groups..groups {
        // Behind the blocks that a copy of the superblock can take, so that long
        // extents fit on both sides.
        let free = layout.first + group * layout.per_group + layout.per_group * 5 / 8;
        let mut raw = [0; 64];
        for (at, block) in [(0, free), (4, free + 1), (8, free + 2)] {
            put32(&mut raw, at, u32::try_from(block).unwrap());
        }
        seal_descriptor(&layout, group, &mut raw);
        image.edit(span(layout.descriptor_at(group), 64), |bytes| {
            bytes.copy_from_slice(&raw);
        });
    }
    let more = [groups, layout.groups].map(|groups| (groups * 64).div_ceil(layout.block));
    change_superblock(&mut image, |sb| {
        let reserved = usize::from(le16(sb, 0xce)) + more[1] - more[0];
        put16(sb, 0xce, u16::try_from(reserved).unwrap());
        put32(
            sb,
            0,
            u32::try_from(groups).unwrap() * layout.inodes_per_group,
        );
        put32(sb, 4, u32::try_from(blocks).unwrap());
        sb[0x174] = 6;
    });
    settle(&mut image);

    image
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
    let seed = layout.inode_seed(LOST_FOUND, &layout.record(image, LOST_FOUND));
    let per_block = (layout.block - 24 - 12) / 12;
    for (index, numbers) in new.chunks(per_block).enumerate() {
        image.edit(span(blocks[index] * layout.block, layout.block), |bytes| {
            fill_directory(bytes, numbers, if index == 0 { 24 } else { 0 });
            let end = layout.block - 12;
            let sum = crc(seed, &bytes[..end]);
            put32(bytes, end + 8, sum);
        });
    }

    for number in new {
        image.edit(span(layout.record_at(number), RECORD), |record| {
            record.copy_from_slice(&empty_file(number));
            seal_record(&layout, number, record);
        });
    }
    settle(image);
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

pub(super) fn empty_file(number: u32) -> [u8; RECORD] {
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

/// The free blocks of a volume.
pub(super) fn free_blocks(image: &Image) -> Vec<usize> {
    let owners = walk(image).unwrap().owners;

    (0..owners.len())
        .filter(|&block| owners[block].is_none())
        .collect()
}

/// An extent tree.
pub(super) struct Shape<'a> {
    pub(super) runs: &'a [Extent],
    pub(super) runs_per_leaf: usize,
    /// Entries in each block above the leaves.
    pub(super) fanout: usize,
    pub(super) depth: u16,
    /// Blocks for the tree itself.
    pub(super) free: &'a [usize],
}

#[derive(Clone, Copy)]
pub(super) struct Extent {
    pub(super) logical: usize,
    pub(super) physical: usize,
    pub(super) length: usize,
    pub(super) unwritten: bool,
}

/// Gives an inode this tree, and a size that ends with the last extent. Returns
/// the number of blocks that the tree takes.
pub(super) fn plant_tree(image: &mut Image, number: u32, shape: &Shape<'_>) -> usize {
    let layout = Layout::read(image);
    let seed = layout.inode_seed(number, &layout.record(image, number));
    let room = (layout.block - 16) / 12;
    let mut free = shape.free.iter();
    let mut used = 0;
    let mut entries: Vec<_> = shape.runs.iter().map(extent).collect();
    for depth in 0..shape.depth {
        let fanout = if depth == 0 {
            shape.runs_per_leaf
        } else {
            shape.fanout
        };
        entries = entries
            .chunks(fanout.min(room))
            .map(|entries| {
                let block = *free.next().unwrap();
                let mut bytes = vec![0; layout.block];
                node(&mut bytes, [entries.len(), room], depth);
                bytes[12..12 + entries.len() * 12].copy_from_slice(entries.as_flattened());
                let end = 12 + room * 12;
                let sum = crc(seed, &bytes[..end]);
                put32(&mut bytes, end, sum);
                image.write(block * layout.block, &bytes);
                used += 1;

                index(le32(&entries[0], 0), block)
            })
            .collect();
    }

    let blocks: usize = shape.runs.iter().map(|run| run.length).sum();
    let end = shape.runs.last().map_or(0, |run| run.logical + run.length);
    change_record(image, number, |record| {
        put_split32(record, [4, 0x6c], (end * layout.block) as u64);
        let attributes = usize::from(le32(record, 0x68) != 0);
        put_blocks(record, blocks + used + attributes, &layout);
        record[0x28..0x64].fill(0);
        node(&mut record[0x28..0x64], [entries.len(), 4], shape.depth);
        record[0x34..0x34 + entries.len() * 12].copy_from_slice(entries.as_flattened());
    });

    used
}

/// The flag of an inode that counts whole blocks and not sectors.
pub(super) const HUGE: u32 = 0x40000;

fn put_blocks(record: &mut [u8], blocks: usize, layout: &Layout) {
    let unit = if le32(record, 0x20) & HUGE == 0 {
        layout.block / 512
    } else {
        1
    };
    put32(record, 0x1c, u32::try_from(blocks * unit).unwrap());
}

/// Writes the two 32-bit halves of a field.
fn put_split32(record: &mut [u8], [low, high]: [usize; 2], value: u64) {
    let [a, b, c, d, e, f, g, h] = value.to_le_bytes();
    record[low..low + 4].copy_from_slice(&[a, b, c, d]);
    record[high..high + 4].copy_from_slice(&[e, f, g, h]);
}

/// Writes the head of a node with this number of entries and room.
fn node(bytes: &mut [u8], counts: [usize; 2], depth: u16) {
    put16(bytes, 0, 0xf30a);
    put16(bytes, 2, u16::try_from(counts[0]).unwrap());
    put16(bytes, 4, u16::try_from(counts[1]).unwrap());
    put16(bytes, 6, depth);
}

fn extent(run: &Extent) -> [u8; 12] {
    let mut entry = [0; 12];
    let length = run.length + if run.unwritten { 32768 } else { 0 };
    put32(&mut entry, 0, u32::try_from(run.logical).unwrap());
    put16(&mut entry, 4, u16::try_from(length).unwrap());
    put32(&mut entry, 8, u32::try_from(run.physical).unwrap());

    entry
}

fn index(logical: u32, block: usize) -> [u8; 12] {
    let mut entry = [0; 12];
    put32(&mut entry, 0, logical);
    put32(&mut entry, 4, u32::try_from(block).unwrap());

    entry
}

/// Makes the bitmaps, the descriptors, and the totals match what the inodes
/// own.
pub(super) fn settle(image: &mut Image) {
    let layout = Layout::read(image);
    let walked = walk_owners(image).unwrap();
    let mut totals = [0; 2];
    for group in 0..layout.groups {
        let mut raw = layout.descriptor(image, group);
        let first = layout.first + group * layout.per_group;
        let blocks = layout.group_length(group);
        let used_block = |index: usize| index >= blocks || walked.owners[first + index].is_some();
        let free = mark(
            image,
            &mut raw,
            Bitmap {
                layout: &layout,
                used: &used_block,
                fields: [0x00, 0x18, 0x38],
                counts: [0x0c, 0x2c],
                flag: 2,
                bits: layout.per_group,
            },
        );
        totals[0] += free;

        let count = layout.inodes_per_group;
        let start = u32::try_from(group).unwrap() * count + 1;
        let used_inode = |index: usize| {
            let number = start + u32::try_from(index).unwrap();
            index >= count as usize
                || number < layout.first_inode
                || walked.tree.nodes.contains_key(&number)
                || layout.orphan_file == Some(number)
        };
        totals[1] += mark(
            image,
            &mut raw,
            Bitmap {
                layout: &layout,
                used: &used_inode,
                fields: [0x04, 0x1a, 0x3a],
                counts: [0x0e, 0x2e],
                flag: 1,
                bits: count as usize,
            },
        );
        let last = (0..count).rev().find(|&index| used_inode(index as usize));
        let unused = count - last.map_or(0, |index| index + 1);
        let before = split16(&raw, 0x1c, 0x32);
        let unused = before.min(unused);
        // Other tools read the records in front of the unused ones.
        for index in (count - before..count - unused).filter(|&index| !used_inode(index as usize)) {
            image.edit(span(layout.record_at(start + index), RECORD), |record| {
                record.fill(0);
            });
        }
        put_split(&mut raw, [0x1c, 0x32], unused);
        put_split(&mut raw, [0x10, 0x30], walked.directories[group]);
        seal_descriptor(&layout, group, &mut raw);
        image.edit(span(layout.descriptor_at(group), 64), |bytes| {
            bytes.copy_from_slice(&raw);
        });
    }
    change_superblock(image, |sb| {
        put32(sb, 0x0c, totals[0]);
        put32(sb, 0x10, totals[1]);
    });
}

pub(super) fn seal_descriptor(layout: &Layout, group: usize, raw: &mut [u8]) {
    put16(raw, 0x1e, 0);
    let start = crc(layout.seed, &u32::try_from(group).unwrap().to_le_bytes());
    let sum = crc(start, raw).to_le_bytes();
    raw[0x1e..0x20].copy_from_slice(&sum[..2]);
}

/// One of the two bitmaps of a group.
struct Bitmap<'a> {
    layout: &'a Layout,
    used: &'a dyn Fn(usize) -> bool,
    /// Where the descriptor has its block and both halves of its checksum.
    fields: [usize; 3],
    /// Where the descriptor has the number of free bits.
    counts: [usize; 2],
    /// The descriptor's flag for a bitmap that was never written.
    flag: u16,
    /// Those that the checksum covers.
    bits: usize,
}

/// Writes a bitmap, unless its group still has none and needs none. Returns the
/// number of free bits.
fn mark(image: &mut Image, raw: &mut [u8], bitmap: Bitmap<'_>) -> u32 {
    let Bitmap {
        layout,
        used,
        fields: [block, low, high],
        counts,
        flag,
        bits,
    } = bitmap;
    let free = (0..bits).filter(|&index| !used(index)).count();
    let free = u32::try_from(free).unwrap();
    let flags = le16(raw, 0x12);
    if flags & flag != 0 && split16(raw, counts[0], counts[1]) == free {
        return free;
    }
    let mut bytes = vec![0xff; layout.block];
    for index in (0..bits).filter(|&index| !used(index)) {
        bytes[index / 8] &= !(1 << (index % 8));
    }
    image.write(le32(raw, block) as usize * layout.block, &bytes);
    put16(raw, 0x12, flags & !flag);
    put_split(raw, [low, high], crc(layout.seed, &bytes[..bits / 8]));
    put_split(raw, counts, free);

    free
}

/// What to plant as one inode.
pub(super) struct Plant<'a> {
    pub(super) name: &'a str,
    /// The type and permission bits.
    pub(super) mode: u16,
    pub(super) depth: u16,
    /// The extents, those of a leaf in a slice.
    pub(super) leaves: &'a [&'a [Piece]],
    pub(super) attributes: Attributes,
}

/// One extent of a file, before it has a place on the disk.
#[derive(Clone, Copy)]
pub(super) struct Piece {
    pub(super) logical: usize,
    pub(super) length: usize,
    unwritten: bool,
    /// The blocks in front of the border of two groups, if the volume has a free
    /// one.
    border: Option<usize>,
}

/// One written block.
pub(super) const fn one(logical: usize) -> Piece {
    Piece {
        logical,
        length: 1,
        unwritten: false,
        border: None,
    }
}

impl Piece {
    pub(super) const fn unwritten(self) -> Self {
        Self {
            unwritten: true,
            ..self
        }
    }

    pub(super) const fn long(self, length: usize) -> Self {
        Self { length, ..self }
    }

    pub(super) const fn over_border(self, front: usize) -> Self {
        Self {
            border: Some(front),
            ..self
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Attributes {
    None,
    /// The first file with this value has the block, and later ones share it.
    Shared(usize),
}

const FILE: u16 = 0o100_644;
const DIRECTORY: u16 = 0o40_755;
const LINK: u16 = 0o120_777;
const PIPE: u16 = 0o010_644;

/// Leaves with one block each. Every third is unwritten, and there are holes.
fn leaves(count: usize) -> Vec<[Piece; 1]> {
    (0..count)
        .map(|index| {
            let piece = one(index * 2);
            [if index % 3 == 1 {
                piece.unwritten()
            } else {
                piece
            }]
        })
        .collect()
}

/// The names in `lost+found` of [`orphan_volume`].
pub(super) const PLANTED: [&str; 27] = [
    "flat", "one", "two", "three", "cut0", "cut1", "cut2", "cut3", "both0", "both1", "both2",
    "both3", "alone", "share1", "share2", "share3", "share4", "empty", "dir", "link", "inline",
    "pipe", "twice", "tail", "long0", "long1", "big",
];

/// The volume with files for every kind of orphan, all in `lost+found`.
pub(super) fn orphan_volume(name: &str) -> Image {
    std::thread_local! {
        static MADE: RefCell<BTreeMap<String, Image>> = const { RefCell::new(BTreeMap::new()) };
    }
    if let Some(image) = MADE.with_borrow(|made| made.get(name).cloned()) {
        return image;
    }

    let mut image = volume(name);
    let many = leaves(17);
    let many: Vec<&[Piece]> = many.iter().map(|leaf| &leaf[..]).collect();
    let small: [&[Piece]; 1] = [&[one(0), one(1), one(5), one(7).unwritten()]];
    let few: [&[Piece]; 3] = [
        &[one(0), one(1), one(4)],
        &[one(9).unwritten(), one(11)],
        &[one(12), one(13), one(20).unwritten()],
    ];
    let first: [&[Piece]; 1] = [&[one(0)]];
    let flat: [&[Piece]; 1] = [&[
        one(0).long(4),
        one(6).long(4).unwritten().over_border(1),
        one(12).long(3),
    ]];
    let long: [&[Piece]; 3] = [
        &[one(0).long(4)],
        &[one(5).long(4).unwritten()],
        &[one(10).long(2)],
    ];
    // The last bytes lie behind 4 GiB.
    let far = (5 << 30) / Layout::read(&image).block;
    let big: [&[Piece]; 1] = [&[one(0), one(far).long(3)]];
    let shape = |name: &str| -> (u16, &[&[Piece]]) {
        match name {
            "one" | "cut1" | "both1" => (1, &few),
            "two" | "cut2" => (2, &many),
            "three" | "cut3" => (3, &many),
            "both2" => (2, &few),
            "both3" => (3, &few),
            "empty" | "alone" | "inline" | "pipe" => (0, &[]),
            "dir" | "link" | "share1" | "share2" | "share3" | "share4" => (0, &first),
            "long0" => (0, &flat),
            "long1" => (1, &long),
            "big" => (0, &big),
            _ => (0, &small),
        }
    };
    let plants: Vec<_> = PLANTED
        .iter()
        .map(|&name| {
            let (depth, leaves) = shape(name);
            Plant {
                name,
                mode: match name {
                    "dir" => DIRECTORY,
                    "link" | "inline" => LINK,
                    "pipe" => PIPE,
                    _ => FILE,
                },
                depth,
                leaves,
                attributes: match name {
                    "alone" => Attributes::Shared(0),
                    "share1" | "share2" | "share3" | "share4" => Attributes::Shared(1),
                    "cut1" | "both2" => Attributes::Shared(2),
                    "tail" => Attributes::Shared(3),
                    _ => Attributes::None,
                },
            }
        })
        .collect();
    shrink_orphan_file(&mut image, 2);
    plant(&mut image, &plants);
    walk(&image).unwrap();
    let image = image.flatten();
    MADE.with_borrow_mut(|made| made.insert(name.into(), image.clone()));

    image
}

/// Leaves this many blocks in the orphan file, so that a mount reads less.
pub(super) fn shrink_orphan_file(image: &mut Image, blocks: usize) {
    let layout = Layout::read(image);
    let Some(number) = layout.orphan_file else {
        return;
    };
    let runs: Vec<_> = layout.orphan_blocks[..blocks]
        .iter()
        .enumerate()
        .map(|(logical, &physical)| Extent {
            logical,
            physical,
            length: 1,
            unwritten: false,
        })
        .collect();
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: blocks,
        fanout: 1,
        depth: 0,
        free: &[],
    };
    plant_tree(image, number, &shape);
    settle(image);
}

/// Adds these files to `lost+found`, whose first blocks get their names.
pub(super) fn plant(image: &mut Image, plants: &[Plant<'_>]) {
    let layout = Layout::read(image);
    let walked = walk(image).unwrap();
    let total = layout.inodes_per_group * u32::try_from(layout.groups).unwrap();
    // One inode of every group in turn, so that all bitmaps change.
    let mut inodes: Vec<u32> = (layout.first_inode..=total)
        .filter(|number| {
            !walked.tree.nodes.contains_key(number) && layout.orphan_file != Some(*number)
        })
        .collect();
    inodes.sort_by_key(|number| {
        let index = (number - 1) % layout.inodes_per_group;
        (index / 16, number % 7, *number)
    });
    let mut free: Vec<usize> = free_blocks(image);
    let mut long = place_long(&layout, &mut free, plants);
    // Neighbors in this order lie far apart.
    let count = free.len();
    let step = (count / 5..).find(|step| gcd(*step, count) == 1).unwrap();
    free = (0..count).map(|index| free[index * step % count]).collect();

    let mut free = free.into_iter();
    let mut shared = BTreeMap::new();
    let mut names = Vec::new();
    for (plant, &number) in plants.iter().zip(&inodes) {
        let kind = plant.mode >> 12;
        image.edit(span(layout.record_at(number), RECORD), |record| {
            record.copy_from_slice(&empty_file(number));
            put16(record, 0, plant.mode);
            put16(record, 0x1a, if kind == 4 { 2 } else { 1 });
            if plant.name == "inline" {
                put32(record, 4, 5);
                put32(record, 0x20, 0);
                record[0x28..0x34].fill(0);
                record[0x28..0x2d].copy_from_slice(b"there");
            }
            if plant.name == "long1" {
                put32(record, 0x20, 0x80000 | HUGE);
            }
            if plant.name == "pipe" {
                put32(record, 0x20, 0);
                record[0x28..0x34].fill(0);
            }
            seal_record(&layout, number, record);
        });
        if let Attributes::Shared(key) = plant.attributes {
            let (block, users) = shared
                .entry(key)
                .or_insert_with(|| (free.next().unwrap(), 0_u32));
            *users += 1;
            write_attributes(image, *block, *users);
            let block = u32::try_from(*block).unwrap();
            change_record(image, number, |record| {
                put32(record, 0x68, block);
                put_blocks(record, 1, &layout);
            });
        }
        let runs: Vec<_> = plant
            .leaves
            .iter()
            .flat_map(|leaf| *leaf)
            .map(|piece| Extent {
                logical: piece.logical,
                physical: if piece.length == 1 {
                    free.next().unwrap()
                } else {
                    long.next().unwrap()
                },
                length: piece.length,
                unwritten: piece.unwritten,
            })
            .collect();
        if !runs.is_empty() {
            plant_runs(image, number, (plant, &runs, &mut free));
        }
        names.push((plant.name, number, kind));
    }
    write_names(image, &names);
    let directories = plants.iter().filter(|plant| plant.mode >> 12 == 4).count();
    change_record(image, LOST_FOUND, |record| {
        let links = le16(record, 0x1a) + u16::try_from(directories).unwrap();
        put16(record, 0x1a, links);
    });
    settle(image);
}

/// Takes the places of all extents with several blocks, in the order of the
/// plants. Those over a border come first, because there are few free ones.
fn place_long(
    layout: &Layout,
    free: &mut Vec<usize>,
    plants: &[Plant<'_>],
) -> impl Iterator<Item = usize> + use<> {
    let pieces: Vec<Piece> = plants
        .iter()
        .flat_map(|plant| plant.leaves.iter().copied().flatten().copied())
        .filter(|piece| piece.length > 1)
        .collect();
    let mut places = vec![0; pieces.len()];
    for wanted in [true, false] {
        for (place, piece) in places.iter_mut().zip(&pieces) {
            if piece.border.is_some() != wanted {
                continue;
            }
            let length = piece.length;
            let fits = |&at: &usize| free[at..].get(length - 1) == Some(&(free[at] + length - 1));
            let borders = piece.border.and_then(|front| {
                (1..layout.groups)
                    .map(|group| layout.first + group * layout.per_group - front)
                    .filter_map(|start| free.binary_search(&start).ok())
                    .find(fits)
            });
            let at = borders.or_else(|| (0..free.len()).find(fits)).unwrap();
            *place = free[at];
            free.drain(at..at + length);
        }
    }

    places.into_iter()
}

fn plant_runs(
    image: &mut Image,
    number: u32,
    (plant, runs, free): (&Plant<'_>, &[Extent], &mut dyn Iterator<Item = usize>),
) {
    let layout = Layout::read(image);
    let longest = plant.leaves.iter().map(|leaf| leaf.len()).max().unwrap();
    let fanout = if plant.depth == 3 { 7 } else { 18 };
    let mut nodes = Vec::new();
    let mut entries = runs.len();
    for depth in 0..plant.depth {
        entries = entries.div_ceil(if depth == 0 { longest } else { fanout });
        nodes.extend((0..entries).map(|_| free.next().unwrap()));
    }
    plant_tree(
        image,
        number,
        &Shape {
            runs,
            runs_per_leaf: longest,
            fanout,
            depth: plant.depth,
            free: &nodes,
        },
    );
    match plant.mode >> 12 {
        4 => {
            let seed = layout.inode_seed(number, &layout.record(image, number));
            let mut bytes = vec![0; layout.block];
            let end = layout.block - 12;
            for (at, inode, length) in [(0, number, 12), (12, LOST_FOUND, end - 12)] {
                put32(&mut bytes, at, inode);
                put16(&mut bytes, at + 4, u16::try_from(length).unwrap());
                bytes[at + 6] = if at == 0 { 1 } else { 2 };
                bytes[at + 7] = 2;
                bytes[at + 8..at + 10].copy_from_slice(b"..");
            }
            bytes[9] = 0;
            put_tail(&mut bytes, seed);
            image.write(runs[0].physical * layout.block, &bytes);
        }
        10 => {
            let mut bytes = vec![0; layout.block];
            bytes[..80].fill(b'x');
            image.write(runs[0].physical * layout.block, &bytes);
            change_record(image, number, |record| put32(record, 4, 80));
        }
        // Each block says where it belongs, so that a swap shows.
        8 => {
            for run in runs.iter().filter(|run| !run.unwritten) {
                for index in 0..run.length {
                    let mut tag = [0; 512];
                    put32(&mut tag, 0, number);
                    tag[4..12].copy_from_slice(&((run.logical + index) as u64).to_le_bytes());
                    image.write((run.physical + index) * layout.block, &tag);
                }
            }
        }
        _ => {}
    }
}

fn put_tail(bytes: &mut [u8], seed: u32) {
    let end = bytes.len() - 12;
    bytes[end..end + 8].copy_from_slice(&[0, 0, 0, 0, 12, 0, 0, 0xde]);
    let sum = crc(seed, &bytes[..end]);
    put32(bytes, end + 8, sum);
}

/// An attribute block with one `user` attribute. `attribute-hash.md` of `mkext4`
/// has the rule for its hash.
fn write_attributes(image: &mut Image, block: usize, users: u32) {
    let layout = Layout::read(image);
    let mut bytes = vec![0; layout.block];
    put32(&mut bytes, 0, 0xea02_0000);
    put32(&mut bytes, 4, users);
    put32(&mut bytes, 8, 1);
    let value = layout.block - 8;
    bytes[value..].copy_from_slice(b"12345678");
    let entry = 0x20;
    bytes[entry] = 1;
    bytes[entry + 1] = 1;
    put16(&mut bytes, entry + 2, u16::try_from(value).unwrap());
    put32(&mut bytes, entry + 8, 8);
    bytes[entry + 16] = b'a';
    let mut hash = u32::from(b'a');
    for word in bytes[value..].as_chunks::<4>().0 {
        hash = hash.rotate_left(16) ^ u32::from_le_bytes(*word);
    }
    put32(&mut bytes, entry + 12, hash);
    let start = crc(layout.seed, &(block as u64).to_le_bytes());
    let sum = crc(start, &bytes);
    put32(&mut bytes, 0x10, sum);
    image.write(block * layout.block, &bytes);
}

/// Replaces the names in the first blocks of the empty `lost+found`.
fn write_names(image: &mut Image, names: &[(&str, u32, u16)]) {
    let layout = Layout::read(image);
    let blocks = layout.blocks_of(image, LOST_FOUND);
    let seed = layout.inode_seed(LOST_FOUND, &layout.record(image, LOST_FOUND));
    let hints = [0, 5, 3, 0, 2, 0, 4, 0, 1, 0, 7, 0, 6];
    for (index, names) in names.chunks(names.len().div_ceil(2)).enumerate() {
        image.edit(span(blocks[index] * layout.block, layout.block), |bytes| {
            let end = layout.block - 12;
            let mut at = if index == 0 { 24 } else { 0 };
            if index == 0 {
                put16(bytes, 16, 12);
            }
            for (place, &(name, number, kind)) in names.iter().enumerate() {
                let length = if place + 1 == names.len() {
                    end - at
                } else {
                    (8 + name.len()).next_multiple_of(4)
                };
                put32(bytes, at, number);
                put16(bytes, at + 4, u16::try_from(length).unwrap());
                bytes[at + 6] = u8::try_from(name.len()).unwrap();
                bytes[at + 7] = hints[usize::from(kind)];
                bytes[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
                at += length;
            }
            put_tail(bytes, seed);
        });
    }
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}
