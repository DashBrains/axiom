//! What a change of names can cost at most: a directory whose tree is full at
//! its end, and an index with as many blocks as one operation can change.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::super::WriteError;
use super::super::entries::INDEX_VISITS;
use super::super::free::Work;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::bytes::{crc, le16, le32, put16, put32};
use super::directories::{check_costs, index_volume, long_name};
use super::disk::{Image, span};
use super::files::{
    change_record, free_blocks, number_of, plant_filler, plant_full_end, put_tail, settle,
    wide_volume,
};
use super::life::Life;
use super::refusals::refused;
use super::std::eprintln;
use super::walk::{Layout, walk};
use crate::cache::Budget;
use crate::{Corruption, Unsupported};

/// Long names in one block of 1 KiB. A fourth one does not fit.
const PER_BLOCK: usize = 3;

/// A volume with 64 groups and an empty directory `deep` in the root.
pub(super) fn volume_with_directory() -> Image {
    let mut life = Life::new(wide_volume("file-1k", 64), 501);
    life.open().unwrap();
    let root = life.root();
    life.create((root, b"deep"), NewNode::Directory).unwrap();
    life.create((root, b"moved"), NewNode::Directory).unwrap();
    life.unmount().unwrap();

    life.drive.image().flatten()
}

/// Keeps one free block in each of a few groups that lie far apart. The
/// descriptors of the first seven lie in four blocks.
fn keep_far_blocks(image: &mut Image) {
    let layout = Layout::read(image);
    let free = free_blocks(image);
    let keep: Vec<_> = [9, 11, 20, 37, 39, 50, 52, 60]
        .iter()
        .map(|group| {
            let start = layout.first + group * layout.per_group;
            let mut own = free.iter().copied();
            own.rfind(|block| (start..start + layout.per_group).contains(block))
                .unwrap()
        })
        .collect();
    plant_filler(image, &keep);
}

/// Writes records with these names and inodes to a block. The last one has the
/// rest of the block.
fn put_records(bytes: &mut [u8], records: &[(&[u8], u32, u8)]) {
    let end = bytes.len() - 12;
    let mut at = 0;
    bytes.fill(0);
    for (index, &(name, number, kind)) in records.iter().enumerate() {
        let used = (8 + name.len()).next_multiple_of(4);
        let length = if index + 1 == records.len() {
            end - at
        } else {
            used
        };
        put32(bytes, at, number);
        put16(bytes, at + 4, u16::try_from(length).unwrap());
        bytes[at + 6] = u8::try_from(name.len()).unwrap();
        bytes[at + 7] = kind;
        bytes[at + 8..at + 8 + name.len()].copy_from_slice(name);
        at += length;
    }
}

/// The directory gets a tree of this depth, and no block has room for a long
/// name.
fn full_directory(whole: &Image, depth: u16) -> Image {
    let mut image = whole.clone();
    plant_names(&mut image, |image, number| {
        plant_full_end(image, number, depth);
    });
    keep_far_blocks(&mut image);

    image.flatten()
}

/// Gives the directory `deep` a tree, and names in all its blocks. None has room
/// for one more long name.
pub(super) fn plant_names(image: &mut Image, plant: impl FnOnce(&mut Image, u32)) {
    let layout = Layout::read(image);
    let [number, file] = ["deep", "empty"].map(|name| number_of(image, name));
    let seed = layout.inode_seed(number, &layout.record(image, number));
    plant(image, number);
    let blocks = layout.blocks_of(image, number);
    for (logical, &block) in blocks.iter().enumerate() {
        let names: Vec<_> = (0..PER_BLOCK)
            .map(|index| long_name(logical * PER_BLOCK + index))
            .collect();
        let mut records: Vec<_> = names.iter().map(|name| (&name[..], file, 1)).collect();
        if logical == 0 {
            records.splice(0..0, [(&b"."[..], number, 2), (&b".."[..], 2, 2)]);
        }
        image.edit(span(block * layout.block, layout.block), |bytes| {
            put_records(bytes, &records);
            put_tail(bytes, seed);
        });
    }
    change_record(image, file, |record| {
        let links = 1 + blocks.len() * PER_BLOCK;
        put16(record, 0x1a, u16::try_from(links).unwrap());
    });
    settle(image);
}

/// Changes that give the directory `deep` one more name.
type Call = fn(&mut Life, &[u8]);

/// Each needs a new block of the directory.
const GROWING: [Call; 7] = [
    |life, name| {
        let deep = life.planted_root("deep");
        life.create((deep, name), NewNode::Directory).unwrap();
    },
    |life, name| {
        let deep = life.planted_root("deep");
        let target = [b'x'; 100];
        life.create((deep, name), NewNode::Symlink(&target))
            .unwrap();
    },
    |life, name| {
        let deep = life.planted_root("deep");
        life.create((deep, name), NewNode::Symlink(b"x")).unwrap();
    },
    |life, name| {
        let deep = life.planted_root("deep");
        life.create((deep, name), NewNode::File).unwrap();
    },
    |life, name| {
        let [deep, file] = ["deep", "short"].map(|name| life.planted_root(name));
        life.link((deep, name), file).unwrap();
    },
    |life, name| {
        let deep = life.planted_root("deep");
        let from = (life.root(), &b"moved"[..]);
        life.rename([from, (deep, name)], Usage::InUse).unwrap();
    },
    // Over the last name of a directory, in the last block.
    |life, name| {
        let deep = life.planted_root("deep");
        let last = life.names_in(deep).pop().unwrap();
        life.remove((deep, &last), Usage::InUse).unwrap();
        life.create((deep, &last), NewNode::Directory).unwrap();
        let from = (life.root(), &b"moved"[..]);
        life.rename([from, (deep, &last)], Usage::InUse).unwrap();
        life.rename([(deep, &last), (deep, name)], Usage::InUse)
            .unwrap();
    },
];

#[test]
fn the_dearest_names_stay_within_their_credits_and_visits() {
    let whole = volume_with_directory();
    let mut most = 0;
    for depth in 0..=4 {
        let image = full_directory(&whole, depth);
        for (index, call) in GROWING.into_iter().enumerate() {
            let mut life = Life::new(image.clone(), 502);
            life.open().unwrap();
            life.volume.as_mut().unwrap().reserved_blocks = 0;
            call(&mut life, &long_name(9999));
            let trace = life.trace();
            check_costs(&trace);
            for (what, cost) in &trace.names {
                most = most.max(cost.credits);
                if depth == 4 {
                    eprintln!("call {index}, {what}: {cost:?}");
                }
            }
            // The next mount removes what has no name.
            life.unmount().unwrap();
            life.open().unwrap();
            life.unmount().unwrap();
            assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
        }
    }
    // The new block of the directory and five nodes, five old ones with the
    // root in the inode, bitmaps of seven groups, and their descriptors.
    assert!(most >= 26, "{most}");
}

/// A sync of data covers the names. The totals are right for another system too,
/// which only replays the log.
#[test]
fn a_data_sync_has_each_change_of_a_name() {
    let remove: Call = |life, _| {
        let moved = (life.root(), &b"moved"[..]);
        life.remove(moved, Usage::InUse).unwrap();
    };
    let whole = full_directory(&volume_with_directory(), 1);
    let cases = GROWING.into_iter().chain([remove]);
    for (index, call) in cases.enumerate() {
        let mut life = Life::new(whole.clone(), 506);
        life.open().unwrap();
        life.volume.as_mut().unwrap().reserved_blocks = 0;
        life.sync(SyncScope::All).unwrap();
        call(&mut life, &long_name(9999));
        check_data_sync(&mut life, &format!("call {index}"));
    }

    let mut life = Life::new(index_volume(), 507);
    life.open().unwrap();
    let directory = life.planted_root("index");
    life.sync(SyncScope::All).unwrap();
    life.drop_index(directory).unwrap();
    check_data_sync(&mut life, "drop index");
}

fn check_data_sync(life: &mut Life, what: &str) {
    let volume = life.volume.as_ref().unwrap();
    assert_ne!(volume.waiting().changes, 0, "{what}");
    life.sync(SyncScope::Data).unwrap();
    let volume = life.volume.as_mut().unwrap();
    assert_eq!(volume.waiting().changes, 0, "{what}");

    volume.checkpoint().unwrap();
    let stats = volume.stats();
    let sb = life.drive.image().bytes(1024, 1024);
    assert_eq!(u64::from(le32(&sb, 0x0c)), stats.free_blocks, "{what}");
    assert_eq!(le32(&sb, 0x10), stats.free_inodes, "{what}");
}

/// A new block of the directory `deep` needs a node too, so a name takes two.
#[test]
fn a_new_node_of_a_directory_leaves_the_reserve() {
    type Call = fn(&mut Life, &[u8]) -> Result<(), WriteError>;
    let calls: [Call; 3] = [
        |life, name| {
            let deep = life.planted_root("deep");
            life.create((deep, name), NewNode::File).map(drop)
        },
        |life, name| {
            let [deep, file] = ["deep", "short"].map(|name| life.planted_root(name));
            life.link((deep, name), file)
        },
        |life, name| {
            let deep = life.planted_root("deep");
            let from = (life.root(), &b"moved"[..]);
            life.rename([from, (deep, name)], Usage::InUse).map(drop)
        },
    ];
    let image = full_directory(&volume_with_directory(), 0);
    let name = long_name(9999);
    for call in calls {
        let mut life = Life::new(image.clone(), 505);
        life.open().unwrap();
        let free = life.volume.as_ref().unwrap().stats().free_blocks;
        life.volume.as_mut().unwrap().reserved_blocks = free - 1;
        refused(&mut life, WriteError::NoSpace, |life| call(life, &name));

        life.volume.as_mut().unwrap().reserved_blocks = free - 2;
        call(&mut life, &name).unwrap();
        let left = life.volume.as_ref().unwrap().stats().free_blocks;
        assert_eq!(left, free - 2);
    }
}

/// No volume of the tests is as large as such a directory, so only the inode in
/// memory has its size.
#[test]
fn a_directory_has_less_than_4_gib() {
    let mut life = Life::new(volume_with_directory(), 508);
    life.open().unwrap();
    let deep = life.handle(life.planted_root("deep"));
    let volume = life.volume.as_mut().unwrap();
    let mut inode = volume.inode(deep).unwrap();
    for (size, fits) in [(0xffff_f800, true), (0xffff_fc00, false)] {
        inode.metadata.size = size;
        let mut work = Work {
            inode: &inode,
            budget: &mut Budget::for_change(),
        };
        let growth = volume.plan_growth(&mut work).map(drop);
        let want = if fits {
            Ok(())
        } else {
            Err(WriteError::FileTooLarge)
        };
        assert_eq!(growth, want);
    }
}

/// Writes the checksum of a block of an index with `count` places at `start`.
fn seal_index(bytes: &mut [u8], seed: u32, (start, count): (usize, usize)) {
    let sum = crc(seed, &bytes[..start + 8 * count]);
    let tail = bytes.len() - 8;
    let sum = crc(crc(sum, &bytes[tail..tail + 4]), &[0; 4]);
    put32(bytes, tail + 4, sum);
}

/// The entry `..` of an indexed directory names another parent than the one that
/// has its name.
#[test]
fn a_wrong_parent_in_an_index_is_damage() {
    let whole = index_volume();
    let walked = walk(&whole).unwrap();
    let layout = Layout::read(&whole);
    let number = number_of(&whole, "index");
    let seed = layout.inode_seed(number, &layout.record(&whole, number));
    let block = layout.blocks_of(&whole, number)[0];
    let mut image = whole.clone();
    image.edit(span(block * layout.block, layout.block), |bytes| {
        put32(bytes, 12, number);
        let count = usize::from(le16(bytes, 34));
        seal_index(bytes, seed, (32, count));
    });

    let mut life = Life::damaged(&image, &walked, 509);
    life.open().unwrap();
    let names = [(life.root(), &b"index"[..]), (life.lost_found(), b"index")];
    let error = life.rename(names, Usage::InUse).unwrap_err();
    let damage = Corruption::Directory(block as u64);
    assert_eq!(error, WriteError::Corrupted(damage));
}

/// Gives the directory `deep` an index with this many blocks between the root
/// and the leaves, on the deepest tree. Without any, the tree has only its root.
fn indexed_directory(whole: &Image, interiors: usize) -> Image {
    let mut image = whole.clone();
    let layout = Layout::read(&image);
    let [number, file] = ["deep", "empty"].map(|name| number_of(&image, name));
    let seed = layout.inode_seed(number, &layout.record(&image, number));
    let blocks = plant_full_end(&mut image, number, if interiors > 0 { 5 } else { 0 });
    let leaves: Vec<_> = (interiors + 1..blocks.len()).collect();
    let shares: Vec<_> = (0..interiors)
        .map(|index| {
            let [start, end] = [index, index + 1].map(|index| index * leaves.len() / interiors);
            &leaves[start..end]
        })
        .collect();

    let index = |start: usize, children: &[usize]| {
        let mut bytes = vec![0; layout.block];
        let limit = (layout.block - start - 8) / 8;
        put16(&mut bytes, start, u16::try_from(limit).unwrap());
        put16(
            &mut bytes,
            start + 2,
            u16::try_from(children.len()).unwrap(),
        );
        for (place, &child) in children.iter().enumerate() {
            let at = start + 8 * place;
            if place > 0 {
                put32(&mut bytes, at, u32::try_from(child).unwrap() * 1000);
            }
            put32(&mut bytes, at + 4, u32::try_from(child).unwrap());
        }

        bytes
    };
    for (logical, &block) in blocks.iter().enumerate() {
        let bytes = if logical == 0 {
            let children: Vec<_> = (1..=interiors).collect();
            let children = if interiors > 0 { &children } else { &leaves };
            let mut bytes = index(32, children);
            let dots = [(&b"."[..], number, 2), (&b".."[..], 2, 2)];
            put_records(&mut bytes[..36], &dots);
            put16(&mut bytes, 16, u16::try_from(layout.block - 12).unwrap());
            bytes[28] = 1;
            bytes[29] = 8;
            bytes[30] = u8::from(interiors > 0);
            let limit = (layout.block - 32 - 8) / 8;
            put16(&mut bytes, 32, u16::try_from(limit).unwrap());
            put16(&mut bytes, 34, u16::try_from(children.len()).unwrap());
            seal_index(&mut bytes, seed, (32, children.len()));
            bytes
        } else if let Some(children) = shares.get(logical - 1) {
            let mut bytes = index(8, children);
            put16(&mut bytes, 4, u16::try_from(layout.block).unwrap());
            seal_index(&mut bytes, seed, (8, children.len()));
            bytes
        } else {
            let mut bytes = vec![0; layout.block];
            let name = format!("name{logical}");
            put_records(&mut bytes, &[(name.as_bytes(), file, 1)]);
            put_tail(&mut bytes, seed);
            bytes
        };
        image.write(block * layout.block, &bytes);
    }
    change_record(&mut image, file, |record| {
        put16(record, 0x1a, u16::try_from(1 + leaves.len()).unwrap());
    });
    change_record(&mut image, number, |record| {
        put32(record, 0x20, 0x81000);
    });
    settle(&mut image);

    image.flatten()
}

/// The root of the index names the leaves itself.
#[test]
fn a_small_index_goes_too() {
    let mut life = Life::new(indexed_directory(&volume_with_directory(), 0), 510);
    life.open().unwrap();
    let deep = life.planted_root("deep");
    refused(&mut life, WriteError::Indexed, |life| {
        life.create((deep, b"new"), NewNode::File)
    });
    life.drop_index(deep).unwrap();
    assert_eq!(life.names["drop index"].credits, 2);
    life.create((deep, b"new"), NewNode::File).unwrap();
    life.list(deep).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// A block between the root and the leaves gets no new checksum over damage.
#[test]
fn a_damaged_index_stays() {
    let whole = indexed_directory(&volume_with_directory(), 8);
    let walked = walk(&whole).unwrap();
    let layout = Layout::read(&whole);
    let block = layout.blocks_of(&whole, number_of(&whole, "deep"))[2];
    let mut image = whole.clone();
    image.edit(span(block * layout.block, layout.block), |bytes| {
        bytes[20] ^= 1;
    });
    let mut life = Life::damaged(&image, &walked, 511);
    life.open().unwrap();
    let deep = life.planted_root("deep");
    let damage = Corruption::Directory(block as u64);
    assert_eq!(life.drop_index(deep), Err(WriteError::Corrupted(damage)));
}

/// The new block of the directory needs a node. One block is free, and another
/// one only after a commit.
#[test]
fn a_directory_gets_the_blocks_that_wait() {
    let image = full_directory(&volume_with_directory(), 0);
    let mut life = Life::new(image, 512);
    life.open().unwrap();
    life.volume.as_mut().unwrap().reserved_blocks = 0;
    let root = life.root();
    let free = |life: &Life| life.volume.as_ref().unwrap().stats().free_blocks;
    let target = [b'x'; 100];
    let mut links = 0;
    while free(&life) > 1 {
        let name = format!("{links}");
        life.create((root, name.as_bytes()), NewNode::Symlink(&target))
            .unwrap();
        links += 1;
    }
    life.sync(SyncScope::All).unwrap();
    let gone = life.remove((root, b"0"), Usage::Unused).unwrap().unwrap();
    while life.release(gone).unwrap() == Progress::More {}
    let volume = life.volume.as_ref().unwrap();
    assert_eq!((free(&life), volume.space.all_usable()), (2, 1));

    let deep = life.planted_root("deep");
    life.create((deep, &long_name(9999)), NewNode::File)
        .unwrap();
    assert_eq!(free(&life), 0);
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

#[test]
fn the_largest_index_goes_in_one_operation() {
    let whole = volume_with_directory();
    let mut life = Life::new(indexed_directory(&whole, 32), 503);
    life.open().unwrap();
    let deep = life.planted_root("deep");
    life.drop_index(deep).unwrap();
    let cost = life.names["drop index"];
    eprintln!("an index with 32 blocks below its root: {cost:?}");
    assert_eq!(cost.credits, 34);
    assert!(cost.visits <= INDEX_VISITS);
    // The bound that other changes have would not be enough.
    assert!(cost.visits > 192);
    life.create((deep, b"new"), NewNode::File).unwrap();
    life.list(deep).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());

    let mut life = Life::new(indexed_directory(&whole, 33), 504);
    life.open().unwrap();
    let deep = life.planted_root("deep");
    let refused = life.drop_index(deep);
    let limit = Unsupported::IndexBlocks;
    assert_eq!(refused, Err(WriteError::Unsupported(limit)));
    // Its names can still go.
    let name = life.names_in(deep).pop().unwrap();
    life.remove((deep, &name), Usage::InUse).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}
