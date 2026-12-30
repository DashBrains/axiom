//! Damaged bitmaps, descriptors, and extents never bring new bytes to a block
//! that something else has.

use alloc::vec;
use alloc::vec::Vec;

use super::super::WriteError;
use super::super::allocate::reserved_inodes;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::space::Space;
use super::super::volume::{Progress, SyncScope};
use super::super::write::{ReadFrom, WriteStep};
use super::bounds::{plant_names, volume_with_directory};
use super::bytes::{crc, le16, le32, put_split, put16, put32, split16};
use super::damage::outside;
use super::directories::long_name;
use super::disk::{Image, span};
use super::files::{
    Extent, HOLE, Shape, change_record, free_blocks, fresh_volume, number_of, plant_full_path,
    plant_tree, put_descriptor, settle, volume, wide_volume,
};
use super::life::{Life, NOTHING};
use super::walk::{Layout, Walked, walk};
use super::writes::data_volume;
use crate::journal::GroupNumbers;
use crate::{Corruption, InodeId, Timestamp};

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
    offer_all(image, &[block]);
}

/// Makes these blocks of one group the only free ones of the volume.
fn offer_all(image: &mut Image, blocks: &[usize]) {
    let layout = Layout::read(image);
    let group = (blocks[0] - layout.first) / layout.per_group;
    let free = u32::try_from(blocks.len()).unwrap();
    change_only_map(image, (group, free), |bytes| {
        bytes.fill(0xff);
        for block in blocks {
            let index = block - layout.first - group * layout.per_group;
            bytes[index / 8] &= !(1 << (index % 8));
        }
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

/// The bitmap calls a node free that the same operation changes. Nothing goes to
/// the disk, because the node would later be written over the new bytes.
#[test]
fn an_operation_does_not_take_a_node_that_it_changes() {
    // The bytes of the file get the leaf that names them.
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let leaf = leaf_of_one(&whole);
    let mut image = whole.clone();
    offer(&mut image, leaf);
    let mut life = mounted(&image, &walked);
    let one = life.planted("one");
    let error = life.write_to_the_last(one, (2 * 1024, 9));
    let damage = block_bitmap(&image, leaf);
    assert_eq!(error, Err(WriteError::Corrupted(damage)));
    assert_eq!(outside(&image, &life.drive.image(), &layout), [0; 0]);

    // The target of a link gets the block of the directory with its name.
    let directory = number_of(&whole, "lost+found");
    let names = layout.blocks_of(&whole, directory);
    let mut image = whole.clone();
    offer(&mut image, names[0]);
    let mut life = mounted(&image, &walked);
    life.volume.as_mut().unwrap().reserved_blocks = 0;
    let node = NewNode::Symlink(&[b'a'; 100]);
    let error = life.create_near("new", (0, node)).unwrap_err();
    assert!(
        matches!(error, WriteError::Corrupted(Corruption::Inode(_))),
        "{error:?}"
    );
    assert_eq!(outside(&image, &life.drive.image(), &layout), [0; 0]);

    // The leaf is full, and its second half would go to the leaf itself.
    let mut whole = whole;
    let number = number_of(&whole, "empty");
    let written = Extent {
        logical: 0,
        physical: 0,
        length: 1,
        unwritten: false,
    };
    let first = plant_full_path(&mut whole, number, (1, written));
    settle(&mut whole);
    let walked = walk(&whole).unwrap();
    let record = layout.record(&whole, number);
    let leaf = (0..usize::from(le16(&record, 0x2a)))
        .map(|entry| 0x34 + entry * 12)
        .find(|&at| le32(&record, at) as usize == first)
        .map(|at| le32(&record, at + 4) as usize)
        .unwrap();
    let group = |block: usize| (block - layout.first) / layout.per_group;
    let in_group = |block: &usize| group(*block) == group(leaf);
    // For the bytes, for the leaf, and for the full root.
    let before = free_blocks(&whole).into_iter().find(in_group).unwrap();
    let behind = layout.blocks_of(&whole, number).into_iter();
    let behind = behind.filter(in_group).max().unwrap();
    assert!(before < leaf && leaf < behind);
    let mut image = whole.clone();
    offer_all(&mut image, &[before, leaf, behind]);
    let mut life = mounted(&image, &walked);
    let id = life.planted_root("empty");
    let hole = ((first + 9 * (1 + HOLE) + 2) * layout.block) as u64;
    let error = life.write_to_the_last(id, (hole, 9));
    let damage = block_bitmap(&image, leaf);
    assert_eq!(error, Err(WriteError::Corrupted(damage)));
    assert_eq!(outside(&image, &life.drive.image(), &layout), [0; 0]);
}

/// The nodes on the way to a logical block, from the root down.
fn nodes_to(image: &Image, number: u32, logical: usize) -> Vec<usize> {
    let layout = Layout::read(image);
    let mut node = layout.record(image, number)[0x28..0x64].to_vec();
    let mut nodes = Vec::new();
    while le16(&node, 6) > 0 {
        let count = usize::from(le16(&node, 2));
        let entries = (1..=count).map(|entry| entry * 12);
        let on_the_way = entries
            .take_while(|&at| le32(&node, at) as usize <= logical)
            .last();
        let block = le32(&node, on_the_way.unwrap() + 4) as usize;
        node = image.bytes(block * layout.block, layout.block).to_vec();
        nodes.push(block);
    }

    nodes
}

/// Offers these blocks to a call. It must refuse, and nothing may change.
fn check_not_taken<T: core::fmt::Debug>(
    (whole, walked): (&Image, &Walked),
    (offered, damage): (&[usize], Corruption),
    call: impl FnOnce(&mut Life) -> Result<T, WriteError>,
) {
    let mut image = whole.clone();
    offer_all(&mut image, offered);
    let mut life = mounted(&image, walked);
    life.volume.as_mut().unwrap().reserved_blocks = 0;
    let error = call(&mut life).unwrap_err();
    assert_eq!(error, WriteError::Corrupted(damage));
    let layout = Layout::read(whole);
    assert_eq!(outside(&image, &life.drive.image(), &layout), [0; 0]);
}

/// The bitmap calls a node free that the write only reads on its way down.
#[test]
fn a_write_does_not_take_a_node_that_it_reads() {
    let written = Extent {
        logical: 0,
        physical: 0,
        length: 1,
        unwritten: false,
    };
    for depth in [2, 4] {
        let mut whole = wide_volume("file-1k", 64);
        let number = number_of(&whole, "empty");
        plant_full_path(&mut whole, number, (depth, written));
        settle(&mut whole);
        let walked = walk(&whole).unwrap();
        // The first leaf has one extent, and a hole behind it.
        let nodes = nodes_to(&whole, number, 2);
        assert_eq!(nodes.len(), usize::from(depth));
        for &node in &nodes {
            let damage = block_bitmap(&whole, node);
            check_not_taken((&whole, &walked), (&[node], damage), |life| {
                let id = life.planted_root("empty");
                life.write_to_the_last(id, (2 * 1024, 9))
            });
        }
    }
}

/// A full leaf gets a second one. Its parent has room, so the nodes above that
/// one do not change.
#[test]
fn a_new_node_does_not_go_over_one_on_the_way() {
    let unwritten = Extent {
        logical: 0,
        physical: 0,
        length: 5,
        unwritten: true,
    };
    let mut whole = wide_volume("file-1k", 64);
    let layout = Layout::read(&whole);
    let number = number_of(&whole, "empty");
    let first = plant_full_path(&mut whole, number, (3, unwritten));
    settle(&mut whole);
    let walked = walk(&whole).unwrap();
    let nodes = nodes_to(&whole, number, first);
    let parent = nodes[1];
    let seed = layout.inode_seed(number, &layout.record(&whole, number));
    whole.edit(span(parent * layout.block, layout.block), |bytes| {
        let count = le16(bytes, 2);
        put16(bytes, 2, count - 1);
        let end = 12 + usize::from(le16(bytes, 4)) * 12;
        let sum = crc(seed, &bytes[..end]);
        put32(bytes, end, sum);
    });

    let middle = ((first + 9 * (5 + HOLE) + 2) * layout.block) as u64;
    for node in nodes {
        let damage = block_bitmap(&whole, node);
        check_not_taken((&whole, &walked), (&[node], damage), |life| {
            let id = life.planted_root("empty");
            life.write_to_the_last(id, (middle, 9))
        });
    }
}

/// Changes that give the directory `deep` one more name.
type Naming = fn(&mut Life, &[u8]) -> Result<(), WriteError>;

const LINK: Naming = |life, name| {
    let [deep, file] = ["deep", "short"].map(|name| life.planted_root(name));

    life.link((deep, name), file)
};

const RENAME: Naming = |life, name| {
    let deep = life.planted_root("deep");
    let names = [(life.root(), &b"moved"[..]), (deep, name)];

    life.rename(names, Usage::InUse).map(drop)
};

const FILE: Naming = |life, name| {
    let deep = life.planted_root("deep");

    life.create((deep, name), NewNode::File).map(drop)
};

const DIRECTORY: Naming = |life, name| {
    let deep = life.planted_root("deep");

    life.create((deep, name), NewNode::Directory).map(drop)
};

const LONG_LINK: Naming = |life, name| {
    let deep = life.planted_root("deep");

    life.create((deep, name), NewNode::Symlink(&[b'x'; 100]))
        .map(drop)
};

/// The directory `deep` with five full blocks, and two nodes above each of them
/// that have room.
fn thin_directory() -> Image {
    let mut image = volume_with_directory();
    let free = free_blocks(&image);
    let runs: Vec<_> = (0..5)
        .map(|logical| Extent {
            logical,
            // No two of them lie next to each other.
            physical: free[600 + 2 * logical],
            length: 1,
            unwritten: false,
        })
        .collect();
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 2,
        fanout: 2,
        depth: 2,
        free: &free[620..],
    };
    plant_names(&mut image, |image, number| {
        plant_tree(image, number, &shape);
    });

    image
}

/// The bitmap offers a node of the directory that gets a name. A node changes
/// only if it gets an entry, so most of them have no image.
#[test]
fn a_new_name_does_not_take_a_node_of_its_directory() {
    let whole = thin_directory();
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let number = number_of(&whole, "deep");
    let free = free_blocks(&whole);

    // No block has room for this name, so the directory gets one more.
    let name = long_name(9999);
    for node in nodes_to(&whole, number, 4) {
        let damage = block_bitmap(&whole, node);
        for naming in [LINK, RENAME, FILE] {
            check_not_taken((&whole, &walked), (&[node], damage), |life| {
                naming(life, &name)
            });
        }
        // These need a block of their own too, which comes first.
        let start = node - (node - layout.first) % layout.per_group;
        let mut free = free.iter().copied();
        let before = free.find(|free| (start..node).contains(free)).unwrap();
        for naming in [DIRECTORY, LONG_LINK] {
            check_not_taken((&whole, &walked), (&[before, node], damage), |life| {
                naming(life, &name)
            });
        }
    }
}

/// The directory has room for the name, and is read only after the new block has
/// its place.
#[test]
fn a_new_block_is_not_read_as_a_node_of_the_directory() {
    let whole = thin_directory();
    let walked = walk(&whole).unwrap();
    let number = number_of(&whole, "deep");
    let mut life = mounted(&whole, &walked);
    let deep = life.planted_root("deep");
    let new = life.create((deep, b"x"), NewNode::File).unwrap();

    for node in nodes_to(&whole, number, 0) {
        // The first block of the new directory is in memory by then.
        let damage = Corruption::Extent(node as u64);
        check_not_taken((&whole, &walked), (&[node], damage), |life| {
            DIRECTORY(life, b"x")
        });
        // The target of a link comes last.
        let damage = Corruption::Inode(new.number.0);
        check_not_taken((&whole, &walked), (&[node], damage), |life| {
            LONG_LINK(life, b"x")
        });
    }
}

/// No operation reads a tree between the choice of a block and its first bytes as
/// metadata. The check is there for one that would.
#[test]
fn a_block_that_was_read_does_not_become_a_new_one() {
    let whole = data_volume("list-1k");
    let walked = walk(&whole).unwrap();
    let leaf = leaf_of_one(&whole) as u64;
    let mut life = mounted(&whole, &walked);
    let one = life.planted("one");
    let at = ReadFrom {
        file: life.handle(one),
        offset: 0,
    };
    let now = Timestamp {
        seconds: 1_900_000_000,
        nanoseconds: 0,
    };
    let volume = life.volume.as_mut().unwrap();
    volume.make_room(now).unwrap();
    volume.read(at, &mut [0; 9]).unwrap();

    let damage = Corruption::Extent(leaf);
    let refused = volume.reader.create_block(leaf, damage).map(drop);
    assert_eq!(refused, Err(WriteError::Corrupted(damage)));
    let free = *free_blocks(&whole).last().unwrap() as u64;
    let made = volume.reader.create_block(free, damage).map(drop);
    assert_eq!(made, Ok(()));
}

/// A change of a file near one of its blocks.
type Change = fn(&mut Life, InodeId, u64) -> Result<(), WriteError>;

/// The bitmap offers the block with the attributes of the file or directory that
/// changes. The writer reads it with the inode.
#[test]
fn a_block_of_attributes_is_not_given_away() {
    let mut whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let file = number_of(&whole, "lost+found/tail");
    let directory = number_of(&whole, "lost+found");
    let block = le32(&layout.record(&whole, file), 0x68);
    change_record(&mut whole, directory, |record| {
        put32(record, 0x68, block);
        let sectors = le32(record, 0x1c);
        put32(record, 0x1c, sectors + 2);
    });
    let block = block as usize;
    let damage = block_bitmap(&whole, block);

    check_not_taken((&whole, &walked), (&[block], damage), |life| {
        let id = life.planted("tail");
        life.write_to_the_last(id, (100 * 1024, 9))
    });
    for node in [NewNode::Directory, NewNode::Symlink(&[b'a'; 100])] {
        check_not_taken((&whole, &walked), (&[block], damage), |life| {
            life.create_near("new", (0, node))
        });
    }
}

/// A write behind the end clears the rest of the old last block. The bitmap
/// offers that block for the new bytes, or for a node.
#[test]
fn the_old_last_block_is_not_given_away() {
    let mut whole = data_volume("list-1k");
    let free = free_blocks(&whole);
    let tail = free[16];
    let number = plant_blocks(&mut whole, [free[10], free[12], free[14], tail]);
    change_record(&mut whole, number, |record| put32(record, 4, 6 * 1024 + 9));
    settle(&mut whole);
    let walked = walk(&whole).unwrap();
    let layout = Layout::read(&whole);
    let group = |block: usize| (block - layout.first) / layout.per_group;
    assert_eq!(group(free[0]), group(tail));

    for offered in [&[tail][..], &[free[0], tail]] {
        let damage = block_bitmap(&whole, tail);
        check_not_taken((&whole, &walked), (offered, damage), |life| {
            let id = life.planted("empty");
            life.write_to_the_last(id, (20 * 1024, 9))
        });
    }
}

/// A file on `list-1k` without a tree of nodes that has these blocks.
fn plant_blocks(image: &mut Image, blocks: [usize; 4]) -> u32 {
    let number = number_of(image, "lost+found/empty");
    let runs: Vec<_> = (0..4)
        .map(|index| Extent {
            logical: 2 * index,
            physical: blocks[index],
            length: 1,
            unwritten: false,
        })
        .collect();
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 4,
        fanout: 4,
        depth: 0,
        free: &[],
    };
    plant_tree(image, number, &shape);

    number
}

/// The end of a shortening changes the record of the file that waits before this
/// one, and reads its block of attributes. This file has just freed that block.
#[test]
fn a_freed_block_is_not_read_by_the_same_operation() {
    let mut whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let free = free_blocks(&whole);
    let number = plant_blocks(&mut whole, [free[10], free[12], free[14], free[16]]);
    change_record(&mut whole, number, |record| put32(record, 4, 6 * 1024 + 9));
    settle(&mut whole);
    let walked = walk(&whole).unwrap();
    let other = number_of(&whole, "lost+found/tail");
    let block = le32(&layout.record(&whole, other), 0x68);

    for (block, damaged) in [(block, true), (u32::try_from(free[16]).unwrap(), false)] {
        let mut image = whole.clone();
        change_record(&mut image, number, |record| put32(record, 0x34 + 44, block));
        let mut life = mounted(&image, &walked);
        let [file, other] = ["empty", "tail"].map(|name| life.planted(name));
        life.shorten(file, 1).unwrap();
        life.shorten(other, 1).unwrap();
        let expected = if damaged {
            Err(WriteError::Corrupted(Corruption::Inode(number)))
        } else {
            Ok(Progress::Done)
        };
        assert_eq!(life.go_on(file), expected);
    }
}

/// An extent of the file names a node of its own tree.
#[test]
fn bytes_do_not_go_over_a_node_of_the_same_file() {
    let mut whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let number = number_of(&whole, "lost+found/both2");
    let seed = layout.inode_seed(number, &layout.record(&whole, number));
    let size = walked.tree.nodes[&number].size;
    let last = usize::try_from((size - 1) / 1024).unwrap();
    let end = u32::try_from(last * 1024 + 9).unwrap();
    change_record(&mut whole, number, |record| put32(record, 4, end));
    for logical in [0, last] {
        let nodes = nodes_to(&whole, number, logical);
        let leaf = *nodes.last().unwrap();
        for &node in &nodes {
            let mut image = whole.clone();
            image.edit(span(leaf * layout.block, layout.block), |bytes| {
                let count = usize::from(le16(bytes, 2));
                let entry = if logical == 0 { 1 } else { count };
                put16(bytes, entry * 12 + 4, 1);
                put32(bytes, entry * 12 + 8, u32::try_from(node).unwrap());
                let end = 12 + usize::from(le16(bytes, 4)) * 12;
                let sum = crc(seed, &bytes[..end]);
                put32(bytes, end, sum);
            });
            let mut changes: Vec<Change> = vec![|life, id, at| life.write(id, (at, 9)).map(drop)];
            if logical == last {
                changes.extend([
                    // The rest of the old last block would get zeros.
                    (|life, id, _| life.write(id, (1 << 20, 9)).map(drop)) as Change,
                    |life, id, _| life.grow(id, 1 << 20).map(drop),
                    |life, id, _| {
                        life.shorten_to(id, 1)?;
                        life.go_on(id).map(drop)
                    },
                ]);
            }
            for (index, change) in changes.into_iter().enumerate() {
                let mut life = mounted(&image, &walked);
                let id = life.planted("both2");
                let error = change(&mut life, id, logical as u64 * 1024);
                let damage = Corruption::Inode(number);
                assert_eq!(
                    error,
                    Err(WriteError::Corrupted(damage)),
                    "{logical}, {index}"
                );
                let after = life.drive.image();
                assert_eq!(outside(&image, &after, &layout), [0; 0]);
            }
        }
    }
}

/// Bytes of one file go over a leaf of another one, which an earlier call left in
/// memory. The next change sees what the disk has, and not a tree that is gone.
#[test]
fn a_node_under_new_bytes_is_read_again() {
    let whole = data_volume("list-1k");
    let walked = walk(&whole).unwrap();
    let leaf = leaf_of_one(&whole);
    let mut image = whole.clone();
    offer(&mut image, leaf);
    let mut life = mounted(&image, &walked);
    let one = life.planted("one");
    life.read_bytes(one, (0, 9)).unwrap();
    assert_eq!(write_one(&mut life), Ok(WriteStep::Written(9)));
    let empty = life.planted("empty");
    assert_eq!(life.place_of(empty, 0).1, leaf);

    let error = life.write(one, (0, 9));
    let damage = Corruption::Extent(leaf as u64);
    assert_eq!(error, Err(WriteError::Corrupted(damage)));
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

/// The blocks after a file go to it first, also if fewer than wanted are free there.
#[test]
fn a_file_goes_on_where_it_ends() {
    let whole = data_volume("list-1k");
    let layout = Layout::read(&whole);
    let walked = walk(&whole).unwrap();
    let mut image = whole.clone();
    let group = layout.groups - 2;
    let runs = [500..503, 510..560];
    change_only_map(&mut image, (group, 53), |bytes| {
        bytes.fill(0xff);
        for index in runs.iter().flat_map(Clone::clone) {
            bytes[index / 8] &= !(1 << (index % 8));
        }
    });
    let mut life = mounted(&image, &walked);
    let id = life.planted("empty");
    let first = layout.first + group * layout.per_group;
    // The first block, two more in front of a used one, and then a run for all.
    for (logical, wanted, count, place) in [(0, 1, 1, 500), (1, 10, 2, 501), (3, 10, 10, 510)] {
        let span = ((logical * layout.block) as u64, wanted * layout.block);
        let done = life.write(id, span);
        assert_eq!(done, Ok(WriteStep::Written(count * layout.block)));
        assert_eq!(life.place_of(id, logical).1, first + place);
    }
}

/// Files stay near their directories, and directories go to groups with room.
#[test]
fn groups_are_chosen_by_what_is_free() {
    let mut life = Life::new(volume("list-1k"), 402);
    life.open().unwrap();
    let geometry = &life.volume.as_ref().unwrap().reader.sb.geometry;
    let space = |free: [(usize, u32); 3]| {
        let empty = GroupNumbers {
            free_blocks: 0,
            free_inodes: 0,
        };
        let mut groups = vec![empty; 40];
        for (group, count) in free {
            groups[group] = GroupNumbers {
                free_blocks: count,
                free_inodes: count,
            };
        }
        Space::allocate(groups, geometry).unwrap()
    };

    let some = space([(3, 5), (10, 9), (30, 7)]);
    // The first one from the wanted group on that has enough, going round.
    for (near, wanted, group) in [
        (3, 5, 3),
        (3, 6, 10),
        (11, 1, 30),
        (31, 1, 3),
        (31, 6, 10),
        (3, 10, 10),
        (12, 10, 10),
    ] {
        assert_eq!(some.group_with_blocks(near, wanted), Some(group));
    }
    for (near, group) in [(3, 3), (4, 10), (31, 3)] {
        assert_eq!(some.group_for_file(near), Some(group));
    }
    // The one with the most of the next 16, not counting the parent's, then the
    // first one after them.
    for (near, group) in [
        (0, 10),
        (3, 10),
        (10, 30),
        (13, 30),
        (14, 30),
        (29, 30),
        (35, 10),
    ] {
        assert_eq!(some.group_for_directory(near), Some(group), "{near}");
    }
    let far = space([(20, 1), (25, 9), (39, 9)]);
    assert_eq!(far.group_for_directory(0), Some(20));

    let edge = space([(5, 1), (16, 8), (17, 9)]);
    assert_eq!(edge.group_for_directory(0), Some(16));

    let none = space([(0, 0); 3]);
    assert_eq!(none.group_with_blocks(0, 1), None);
    assert_eq!(none.group_for_file(0), None);
    assert_eq!(none.group_for_directory(0), None);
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
