//! Damaged bitmaps, descriptors, and extents never bring new bytes to a block
//! that something else has.

use alloc::vec::Vec;

use super::super::WriteError;
use super::super::allocate::reserved_inodes;
use super::super::names::NewNode;
use super::super::volume::SyncScope;
use super::super::write::WriteStep;
use super::bytes::{crc, le16, le32, put_split, put16, put32, split16};
use super::damage::outside;
use super::disk::{Image, span};
use super::files::{change_record, free_blocks, fresh_volume, number_of, put_descriptor, volume};
use super::life::{Life, NOTHING};
use super::walk::{Layout, Walked, walk};
use super::writes::data_volume;
use crate::Corruption;

/// A damaged disk, which had these files before.
fn mounted(image: &Image, walked: &Walked) -> Life {
    let mut life = Life::damaged(image, walked, 401);
    life.allow_writes();
    life.open().unwrap();

    life
}

/// Changes the bitmap of a group, and its checksum. No other group has a free
/// block, and this one has as many as its descriptor says then.
fn change_only_map(image: &mut Image, (group, free): (usize, u32), change: impl Fn(&mut [u8])) {
    let layout = Layout::read(image);
    for other in 0..layout.groups {
        let mut raw = layout.descriptor(image, other);
        put_split(
            &mut raw,
            [0x0c, 0x2c],
            if other == group { free } else { 0 },
        );
        if other == group {
            let place = le32(&raw, 0) as usize * layout.block;
            image.edit(span(place, layout.block), &change);
            let bytes = image.bytes(place, layout.block);
            let sum = crc(layout.seed, &bytes[..layout.per_group / 8]);
            put_split(&mut raw, [0x18, 0x38], sum);
        }
        put_descriptor(image, other, &mut raw);
    }
}

/// Makes one block the only free one of the volume.
fn offer(image: &mut Image, block: usize) {
    let layout = Layout::read(image);
    let group = (block - layout.first) / layout.per_group;
    let index = (block - layout.first) % layout.per_group;
    change_only_map(image, (group, 1), |bytes| {
        bytes.fill(0xff);
        bytes[index / 8] &= !(1 << (index % 8));
    });
}

/// The first leaf of `lost+found/one`.
fn leaf_of_one(image: &Image) -> usize {
    let number = number_of(image, "lost+found/one");
    let record = Layout::read(image).record(image, number);

    le32(&record, 0x38) as usize
}

fn block_bitmap(image: &Image, block: usize) -> Corruption {
    let layout = Layout::read(image);
    let group = (block - layout.first) / layout.per_group;

    Corruption::BlockBitmap(le32(&layout.descriptor(image, group), 0).into())
}

/// Writes one block to the end of a file without blocks.
fn write_one(life: &mut Life) -> Result<WriteStep, WriteError> {
    let id = life.planted("empty");

    life.write_to_the_last(id, (0, 9))
}

#[test]
fn a_bitmap_that_offers_a_used_block_is_refused() {
    for name in ["list-1k", "file-4k"] {
        let whole = data_volume(name);
        let layout = Layout::read(&whole);
        let walked = walk(&whole).unwrap();
        let raw = layout.descriptor(&whole, 1);
        let [blocks, inodes, table] = [0, 4, 8].map(|field| le32(&raw, field) as usize);
        let superblock = layout.first + layout.per_group;
        let mut places = Vec::from([
            ("the superblock", layout.first),
            ("the descriptors", layout.first + 1),
            ("a copy of the superblock", superblock),
            ("a block bitmap", blocks),
            ("an inode bitmap", inodes),
            ("an inode table", table),
            ("the end of an inode table", table + 1),
            ("the journal", layout.journal[0]),
            (
                "the end of the journal",
                layout.journal[layout.journal.len() - 1],
            ),
        ]);
        if let Some(&block) = layout.orphan_blocks.first() {
            places.push(("the orphan file", block));
        }
        for (what, block) in places {
            let mut image = whole.clone();
            offer(&mut image, block);
            let mut life = mounted(&image, &walked);
            assert_eq!(
                write_one(&mut life),
                Err(WriteError::Corrupted(block_bitmap(&image, block))),
                "{what} on {name}"
            );
            let after = life.drive.image();
            assert_eq!(outside(&image, &after, &layout), [0; 0], "{what} on {name}");
            // The log uses only its first blocks here.
            let end = layout.journal[layout.journal.len() - 1] * layout.block;
            assert_eq!(after.bytes(end, 512), image.bytes(end, 512));
        }

        // A healthy volume with one free block takes it.
        let mut image = whole.clone();
        let free = free_blocks(&whole)[3];
        offer(&mut image, free);
        let mut life = mounted(&image, &walked);
        assert_eq!(write_one(&mut life), Ok(WriteStep::Written(9)));
        assert_eq!(life.place_of(life.planted("empty"), 0).1, free);
    }
}

/// The bitmap calls the block of a node free, and the node has an image that a
/// replay or a checkpoint would put over the new bytes.
#[test]
fn a_block_with_an_image_is_not_given_away() {
    let whole = data_volume("list-1k");
    let walked = walk(&whole).unwrap();
    let leaf = leaf_of_one(&whole);
    let mut image = whole.clone();
    offer(&mut image, leaf);

    // The conversion of an unwritten block changes the node.
    for commit in [false, true] {
        let mut life = mounted(&image, &walked);
        let one = life.planted("one");
        life.shorten(one, 1).unwrap();
        life.go_on(one).unwrap();
        // The leaf stays, and the blocks behind it wait.
        assert_eq!(leaf_of_one(&whole), leaf);
        if commit {
            life.sync(SyncScope::All).unwrap();
        }
        let changed = &life.volume.as_ref().unwrap().reader.device.changed;
        assert!(changed.holds(&(leaf as u64..leaf as u64 + 1)));
        let error = loop {
            let id = life.planted("empty");
            let end = life.tree().nodes[&id.number.0].size;
            match life.write_to_the_last(id, (end, 1024)) {
                Ok(_) => {}
                Err(error) => break error,
            }
        };
        assert_eq!(error, WriteError::Corrupted(block_bitmap(&image, leaf)));
    }
}

#[test]
fn a_bitmap_that_does_not_fit_its_descriptor_is_refused() {
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let free = free_blocks(&whole)[0];
    let group = (free - layout.first) / layout.per_group;
    let damage = WriteError::Corrupted(block_bitmap(&whole, free));

    // A wrong checksum.
    let mut image = whole.clone();
    offer(&mut image, free);
    let place = le32(&layout.descriptor(&image, group), 0) as usize * layout.block;
    image.edit(span(place, 4), |bytes| bytes[0] ^= 1);
    assert_eq!(write_one(&mut mounted(&image, &walked)), Err(damage));

    // A free block in the descriptor, and none in the bitmap.
    let mut image = whole.clone();
    change_only_map(&mut image, (group, 1), |bytes| bytes.fill(0xff));
    assert_eq!(write_one(&mut mounted(&image, &walked)), Err(damage));

    // More free blocks behind a file than the descriptor has. A new extent
    // begins there without a look at the number.
    let mut image = whole.clone();
    change_only_map(&mut image, (group, 1), |bytes| {
        bytes.fill(0xff);
        let index = free - layout.first - group * layout.per_group;
        for index in index..index + 3 {
            bytes[index / 8] &= !(1 << (index % 8));
        }
    });
    let mut life = mounted(&image, &walked);
    write_one(&mut life).unwrap();
    let id = life.planted("empty");
    let error = life.write_to_the_last(id, (1024, 1024));
    assert_eq!(error, Err(WriteError::NoSpace));
    // Now the volume as a whole has enough.
    let other = usize::from(group == 0);
    let mut raw = layout.descriptor(&image, other);
    put_split(&mut raw, [0x0c, 0x2c], 50);
    put_descriptor(&mut image, other, &mut raw);
    let number = number_of(&whole, "lost+found/empty");
    change_record(&mut image, number, |record| {
        put16(record, 0x2a, 1);
        put16(record, 0x38, 1);
        put32(record, 0x3c, u32::try_from(free - 1).unwrap());
        put32(record, 4, 1024);
        put32(record, 0x1c, 2);
    });
    let mut life = mounted(&image, &walked);
    let error = life.write_to_the_last(id, (1024, 3 * 1024));
    assert_eq!(error, Err(damage));
}

/// The numbers of a group without bitmaps must be those of its fixed metadata.
#[test]
fn a_wrong_number_of_a_group_without_bitmaps_is_refused() {
    type Change = fn(&mut [u8]);
    const GROUP: u32 = 10;
    let whole = fresh_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let damage =
        Corruption::Descriptor((layout.descriptor_at(GROUP as usize) / layout.block) as u64);
    let fewer: Change = |raw| {
        let free = split16(raw, 0x0c, 0x2c) - 1;
        put_split(raw, [0x0c, 0x2c], free);
    };
    let more: Change = |raw| {
        let free = split16(raw, 0x0c, 0x2c) + 1;
        put_split(raw, [0x0c, 0x2c], free);
    };
    let inodes: Change = |raw| {
        let free = split16(raw, 0x0e, 0x2e) - 1;
        put_split(raw, [0x0e, 0x2e], free);
    };
    for (change, refuses_inode) in [(fewer, false), (more, false), (inodes, true)] {
        let mut image = whole.clone();
        let mut raw = layout.descriptor(&image, GROUP as usize);
        assert_eq!(le16(&raw, 0x12), 3);
        change(&mut raw);
        put_descriptor(&mut image, GROUP as usize, &mut raw);
        let mut life = mounted(&image, &walked);
        let created = life.create_near("new", (GROUP, NewNode::File));
        let error = match created {
            Err(error) if refuses_inode => error,
            Ok(id) if !refuses_inode => life.write(id, (0, 9)).unwrap_err(),
            other => panic!("{other:?}"),
        };
        assert_eq!(error, WriteError::Corrupted(damage));
    }
}

#[test]
fn a_damaged_inode_bitmap_gives_no_inode() {
    type Change = fn(&Layout, &mut [u8]);
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let group = 1;
    let raw = layout.descriptor(&whole, group);
    let place = le32(&raw, 4) as usize * layout.block;
    let damage = Corruption::InodeBitmap(le32(&raw, 4).into());
    let bits = layout.inodes_per_group as usize;

    let changes: [(&str, bool, Change); 3] = [
        ("wrong checksum", false, |_, bytes| bytes[0] ^= 0x80),
        ("no free inode", true, |_, bytes| bytes.fill(0xff)),
        (
            "a free inode behind the unused ones",
            true,
            |layout, bytes| {
                bytes.fill(0xff);
                bytes[layout.inodes_per_group as usize / 8 - 1] = 0x7f;
            },
        ),
    ];
    for (what, sealed, change) in changes {
        let mut image = whole.clone();
        image.edit(span(place, layout.block), |bytes| change(&layout, bytes));
        let mut raw = raw.clone();
        put_split(&mut raw, [0x0e, 0x2e], 9);
        put_split(&mut raw, [0x1c, 0x32], 8);
        if sealed {
            let bytes = image.bytes(place, layout.block);
            let sum = crc(layout.seed, &bytes[..bits / 8]);
            put_split(&mut raw, [0x1a, 0x3a], sum);
        }
        put_descriptor(&mut image, group, &mut raw);
        let mut life = mounted(&image, &walked);
        let error = life.create_near("new", (1, NewNode::File)).unwrap_err();
        assert_eq!(error, WriteError::Corrupted(damage), "{what}");
    }
}

/// A file whose extents lie in fixed metadata, or on a node of another file.
#[test]
fn only_a_block_of_the_file_gets_new_bytes() {
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let number = number_of(&whole, "lost+found/long0");
    let block = layout.block as u64;
    let raw = layout.descriptor(&whole, 1);
    let leaf = leaf_of_one(&whole);
    let places = [
        ("a bitmap", le32(&raw, 0) as usize),
        ("an inode table", le32(&raw, 8) as usize),
        ("the journal", layout.journal[layout.journal.len() / 2]),
        ("the superblock", layout.first),
        ("a node with an image", leaf),
    ];
    for (what, place) in places {
        // The written extent, the unwritten one, and the last one.
        for (entry, start) in [(0, 0), (1, 6 * block), (2, 14 * block + 5)] {
            let mut image = whole.clone();
            change_record(&mut image, number, |record| {
                let at = 0x34 + entry * 12;
                let length = le16(record, at + 4);
                put16(record, at + 4, length & 0x8000 | 1);
                put32(record, at + 8, u32::try_from(place).unwrap());
                // The last extent has the end of the file, and nothing behind it.
                put32(record, 0x4c, 14);
                put16(record, 0x50, 1);
            });
            let mut life = mounted(&image, &walked);
            let one = life.planted("one");
            life.write_all(one, (3 * block, 1)).unwrap();
            life.change(one, NOTHING).unwrap();
            let id = life.planted("long0");
            let error = life.write(id, (start, 9)).unwrap_err();
            let damage = Corruption::Inode(number);
            assert_eq!(error, WriteError::Corrupted(damage), "{what}, {entry}");
            let same = |image: &Image| image.bytes(place * layout.block + 1024 % layout.block, 512);
            assert_eq!(
                same(&life.drive.image())[..0x3a],
                same(&image)[..0x3a],
                "{what}"
            );
        }
    }

    // The last block of a file that grows gets zeros behind the end.
    let mut image = whole.clone();
    change_record(&mut image, number, |record| {
        put32(
            record,
            0x34 + 24 + 8,
            u32::try_from(layout.journal[1]).unwrap(),
        );
        put16(record, 0x34 + 24 + 4, 1);
        put32(record, 4, 12 * 1024 + 300);
    });
    for grows in [false, true] {
        let mut life = mounted(&image, &walked);
        let id = life.planted("long0");
        let error = if grows {
            life.grow(id, 1 << 20)
        } else {
            life.write_all(id, (30 * block, 9))
        };
        let damage = Corruption::Inode(number);
        assert_eq!(error, Err(WriteError::Corrupted(damage)));
    }
}

/// A free inode in the used part of its table keeps its generation, so that old
/// handles stay stale. A record in the unused part can hold anything.
#[test]
fn a_new_inode_gets_the_next_generation() {
    let start = volume("list-1k");
    let layout = Layout::read(&start);
    let walked = walk(&start).unwrap();
    let is_empty = |group| {
        let first = group * layout.inodes_per_group + 1;
        let numbers = first..first + layout.inodes_per_group;
        walked.tree.nodes.range(numbers).next().is_none()
    };
    // The first inode of an empty group is used, and no later one.
    let near = (1..8).find(|&group| is_empty(group)).unwrap();
    let mut life = Life::new(start, 404);
    life.open().unwrap();
    life.create_near("first", (near, NewNode::File)).unwrap();
    life.unmount().unwrap();
    let whole = life.drive.image().flatten();
    let group = near as usize;
    let mut raw = layout.descriptor(&whole, group);
    let index = 1;
    let number = near * layout.inodes_per_group + 1 + index;
    let create = |image: &Image| {
        let mut life = Life::new(image.clone(), 402);
        life.open().unwrap();
        let id = life.create_near("new", (near, NewNode::File)).unwrap();
        assert_eq!(id.number.0, number);
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());

        id.generation
    };
    for (old, next) in [(0, 1), (41, 42), (u32::MAX, 1)] {
        let mut image = whole.clone();
        image.edit(span(layout.record_at(number), 256), |record| {
            record.fill(0);
            put32(record, 0x64, old);
        });
        for (unused, next) in [
            (layout.inodes_per_group - index - 1, next),
            (layout.inodes_per_group - index, 1),
        ] {
            put_split(&mut raw, [0x1c, 0x32], unused);
            put_descriptor(&mut image, group, &mut raw);
            assert_eq!(create(&image), next, "{old}, {unused} unused");
        }
    }
}

/// The checksum of a bitmap does not cover what lies behind the group.
#[test]
fn bits_behind_a_group_are_not_blocks() {
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let free = free_blocks(&whole)[0];
    let group = (free - layout.first) / layout.per_group;
    let mut image = whole.clone();
    offer(&mut image, free);
    let place = le32(&layout.descriptor(&image, group), 0) as usize * layout.block;
    image.edit(span(place, layout.block), |bytes| {
        bytes[layout.per_group / 8..].fill(0);
    });
    let mut life = mounted(&image, &walked);
    let id = life.planted("empty");
    // One block of three, and not a longer run that is none.
    let done = life.write_to_the_last(id, (0, 3 * layout.block));
    assert_eq!(done, Ok(WriteStep::Written(layout.block)));
    assert_eq!(life.place_of(id, 0).1, free);
}

/// Without a run of the wanted length, the longest one is taken, in the group
/// with the most usable blocks.
#[test]
fn a_fragmented_volume_gives_its_longest_run() {
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let mut image = whole.clone();
    let group = layout.groups - 2;
    // Runs of 1, 2, 5, and 3 blocks.
    let runs = [500..501, 510..512, 520..525, 530..533];
    change_only_map(&mut image, (group, 11), |bytes| {
        bytes.fill(0xff);
        for index in runs.iter().flat_map(Clone::clone) {
            bytes[index / 8] &= !(1 << (index % 8));
        }
    });
    // Fewer in the first group and in the last one.
    for other in [0, layout.groups - 1] {
        let mut raw = layout.descriptor(&image, other);
        put_split(&mut raw, [0x0c, 0x2c], 6);
        put_descriptor(&mut image, other, &mut raw);
    }
    let mut life = mounted(&image, &walked);
    let id = life.planted("empty");
    let done = life.write(id, (0, 40 * layout.block));
    assert_eq!(done, Ok(WriteStep::Written(5 * layout.block)));
    let first = layout.first + group * layout.per_group + 520;
    assert_eq!(life.place_of(id, 0).1, first);
}

/// A node of the tree changes in its place, so it must be a block of the file.
#[test]
fn a_node_in_fixed_metadata_gets_no_extent() {
    let whole = data_volume("file-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let number = number_of(&whole, "lost+found/one");
    let leaf = leaf_of_one(&whole);
    let node = whole.bytes(leaf * layout.block, layout.block);
    let mut image = whole.clone();
    let place = layout.journal[layout.journal.len() - 1];
    image.write(place * layout.block, &node);
    change_record(&mut image, number, |record| {
        put32(record, 0x38, u32::try_from(place).unwrap());
    });
    let mut life = mounted(&image, &walked);
    let one = life.planted("one");
    // The hole in the first leaf.
    let done = life.write(one, (3 * layout.block as u64, 9));
    let damage = WriteError::Corrupted(Corruption::Inode(number));
    assert_eq!(done, Err(damage));
    assert_eq!(
        life.drive.image().bytes(place * layout.block, layout.block),
        node
    );
}

/// Ten inodes have fixed numbers, or more. They can fill the first groups.
#[test]
fn small_groups_can_be_full_of_reserved_inodes() {
    for (first_unreserved, per_group, expected) in [
        (11, 8, [8, 2, 0]),
        (11, 128, [10, 0, 0]),
        (17, 8, [8, 8, 0]),
        (18, 8, [8, 8, 1]),
    ] {
        let reserved = [0, 1, 2].map(|group| reserved_inodes(first_unreserved, (group, per_group)));
        assert_eq!(reserved, expected);
    }
}

/// The orphan file has an inode number that a new file could get.
#[test]
fn the_inode_of_the_orphan_file_is_not_given_away() {
    let whole = data_volume("file-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let number = layout.orphan_file.unwrap();
    let mut image = whole.clone();
    let mut raw = layout.descriptor(&image, 0);
    let place = le32(&raw, 4) as usize * layout.block;
    image.edit(span(place, layout.block), |bytes| {
        let index = number as usize - 1;
        bytes[index / 8] &= !(1 << (index % 8));
    });
    let bytes = image.bytes(place, layout.block);
    let sum = crc(layout.seed, &bytes[..layout.inodes_per_group as usize / 8]);
    put_split(&mut raw, [0x1a, 0x3a], sum);
    put_descriptor(&mut image, 0, &mut raw);
    let mut life = Life::damaged(&image, &walked, 403);
    assert!(life.open().is_err());
}
