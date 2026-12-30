//! Damaged files never cost another file its blocks, and each step of a removal
//! stays within its limits.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::changed::CREDITS;
use super::super::free::Work;
use super::super::life::Unmounted;
use super::super::opening::{OpenStep, Opening};
use super::super::orphans::Usage;
use super::super::space::{Contents, Freed};
use super::super::superblock::Change;
use super::super::volume::{Progress, SyncScope};
use super::super::write::SetSize;
use super::super::{Cause, OpenError, WriteError};
use super::bytes::{crc, le16, le32, put_split, put16, put32, split16};
use super::disk::{Drive, Fault, Image, span};
use super::files::{
    Extent, Shape, change_record, free_blocks, number_of, orphan_volume, plant_tree,
    seal_descriptor, settle, wide_volume,
};
use super::life::{Life, NOTHING, open};
use super::walk::{Layout, Tree, walk};
use crate::cache::Budget;
use crate::journal::Refusal;
use crate::{Corruption, InodeId, Timestamp};

const NOW: Timestamp = Timestamp {
    seconds: 1_900_000_000,
    nanoseconds: 0,
};

/// What is wrong with the file `lost+found/one`, whose tree has one level.
type Damage = (String, alloc::boxed::Box<dyn Fn(&mut Image)>);

/// The leaf that this entry of the root names, in a tree with one level.
fn leaf_of(record: &[u8], entry: usize) -> usize {
    le32(record, 0x34 + entry * 12 + 4) as usize
}

/// Changes the last extent of a leaf of the file `one`, which has three.
fn change_last_extent(
    image: &mut Image,
    (number, leaf): (u32, usize),
    change: impl FnOnce(&mut [u8]),
) {
    let layout = Layout::read(image);
    let record = layout.record(image, number);
    let seed = layout.inode_seed(number, &record);
    let leaf = leaf_of(&record, leaf);
    image.edit(span(leaf * layout.block, layout.block), |bytes| {
        let last = 12 + (usize::from(le16(bytes, 2)) - 1) * 12;
        change(&mut bytes[last..last + 12]);
        let end = 12 + usize::from(le16(bytes, 4)) * 12;
        let sum = crc(seed, &bytes[..end]);
        put32(bytes, end, sum);
    });
}

/// Makes the last extent of the file start at `block`.
fn move_last_extent(image: &mut Image, number: u32, block: usize) {
    change_last_extent(image, (number, 2), |extent| {
        put16(extent, 4, 1);
        put32(extent, 8, u32::try_from(block).unwrap());
    });
}

/// Changes the descriptor of the group with the inode or with the last extent.
fn change_descriptor(image: &mut Image, group: usize, change: &dyn Fn(&mut [u8])) {
    let layout = Layout::read(image);
    let mut raw = layout.descriptor(image, group);
    change(&mut raw);
    seal_descriptor(&layout, group, &mut raw);
    image.edit(span(layout.descriptor_at(group), 64), |bytes| {
        bytes.copy_from_slice(&raw);
    });
}

fn damages(image: &Image) -> Vec<Damage> {
    let layout = Layout::read(image);
    let number = number_of(image, "lost+found/one");
    let record = layout.record(image, number);
    assert_eq!(le16(&record, 0x2a), 3);
    let leaf = leaf_of(&record, 2);
    let bytes = image.bytes(leaf * layout.block, layout.block);
    let last = le32(&bytes, 12 + (usize::from(le16(&bytes, 2)) - 1) * 12 + 8) as usize;
    let group = (last - layout.first) / layout.per_group;
    let home = (number as usize - 1) / layout.inodes_per_group as usize;
    let [own, other] = [0, 5].map(|group| layout.descriptor(image, group));
    let table = layout.inodes_per_group as usize * 256 / layout.block;

    let mut fixed = vec![
        ("the superblock", 1024 / layout.block),
        ("the descriptors", layout.first + 1),
        ("a copy of the superblock", layout.first + layout.per_group),
        ("a block bitmap", le32(&own, 0) as usize),
        (
            "the block bitmap of another group",
            le32(&other, 0) as usize,
        ),
        ("an inode bitmap", le32(&own, 4) as usize),
        ("the start of an inode table", le32(&other, 8) as usize),
        (
            "the end of an inode table",
            le32(&own, 8) as usize + table - 1,
        ),
        ("the start of the journal", layout.journal[0]),
        (
            "the end of the journal",
            layout.journal[layout.journal.len() - 1],
        ),
        ("a free block", free_blocks(image)[0]),
        ("no block", layout.blocks),
    ];
    if let Some(&block) = layout.orphan_blocks.last() {
        fixed.push(("the orphan file", block));
        let resize = le32(&layout.record(image, 7), 0x28 + 13 * 4) as usize;
        assert_ne!(resize, 0);
        fixed.push(("the block of the resize inode", resize));
    }

    let mut damages: Vec<Damage> = Vec::new();
    for (what, block) in fixed {
        damages.push((
            format!("an extent in {what}"),
            alloc::boxed::Box::new(move |image| move_last_extent(image, number, block)),
        ));
        if block == 0 {
            // This means that there is no attribute block.
            continue;
        }
        damages.push((
            format!("an attribute block in {what}"),
            alloc::boxed::Box::new(move |image| {
                change_record(image, number, |record| {
                    put32(record, 0x68, u32::try_from(block).unwrap());
                });
            }),
        ));
    }
    // The leaves start at the logical blocks 0, 9, and 13.
    for (what, leaf, logical) in [
        ("an extent in front of its leaf", 2, 3),
        ("an extent behind its leaf", 1, 13),
    ] {
        damages.push((
            what.into(),
            alloc::boxed::Box::new(move |image| {
                change_last_extent(image, (number, leaf), |extent| put32(extent, 0, logical));
            }),
        ));
    }
    let mut record_damage = |what: &str, change: fn(&mut [u8])| {
        damages.push((
            what.into(),
            alloc::boxed::Box::new(move |image| change_record(image, number, change)),
        ));
    };
    record_damage("too few blocks", |record| put32(record, 0x1c, 8));
    record_damage("a leaf behind the next one", |record| {
        put32(record, 0x40, 13)
    });
    record_damage("a wrong leaf", |record| {
        let leaf = le32(record, 0x38) + 1;
        put32(record, 0x38, leaf);
    });
    let mut group_damage = |what: &str, group: usize, change: fn(&mut [u8])| {
        damages.push((
            what.into(),
            alloc::boxed::Box::new(move |image| change_descriptor(image, group, &change)),
        ));
    };
    group_damage("a block bitmap without its flag", group, |raw| {
        let flags = le16(raw, 0x12) | 2;
        put16(raw, 0x12, flags);
    });
    group_damage("a wrong sum of a block bitmap", group, |raw| {
        let sum = split16(raw, 0x18, 0x38) ^ 1;
        put_split(raw, [0x18, 0x38], sum);
    });
    group_damage("a wrong sum of an inode bitmap", home, |raw| {
        let sum = split16(raw, 0x1a, 0x3a) ^ 1;
        put_split(raw, [0x1a, 0x3a], sum);
    });
    let blocks = u32::try_from(layout.group_length(group)).unwrap();
    let inodes = layout.inodes_per_group;
    for (what, group, at, full) in [
        ("a full count of free blocks", group, [0x0c, 0x2c], blocks),
        ("a full count of free inodes", home, [0x0e, 0x2e], inodes),
    ] {
        damages.push((
            what.into(),
            alloc::boxed::Box::new(move |image| {
                change_descriptor(image, group, &|raw| put_split(raw, at, full));
            }),
        ));
    }

    damages
}

/// Everything but the journal, the superblock, and what the steps before the
/// damage may change.
pub(super) fn outside(before: &Image, after: &Image, layout: &Layout) -> Vec<usize> {
    after
        .changes()
        .filter(|&(offset, bytes)| {
            layout.log_place(offset).is_none()
                && !(1024..2048).contains(&offset)
                && before.bytes(offset, bytes.len()) != bytes
        })
        .map(|(offset, _)| offset / layout.block)
        .collect()
}

fn steps_until_error(life: &mut Life, id: InodeId) -> Result<WriteError, String> {
    for _ in 0..8 {
        match life.release(id) {
            Ok(Progress::More) => {}
            Ok(Progress::Done) => return Err("the damage was not found".into()),
            Err(error) => return Ok(error),
        }
    }

    Err("the release does not end".into())
}

/// The state field that the log or the home superblock has.
fn state(image: &Image, layout: &Layout) -> u16 {
    let log = super::journal::read_log(image, layout, super::journal::header(image, layout));
    let logged = log
        .done
        .iter()
        .flatten()
        .rfind(|tag| tag.target == 1024 / layout.block)
        .map(|tag| tag.image(image, layout));

    match logged {
        Some(bytes) => le16(&bytes, 1024 % layout.block + 0x3a),
        None => le16(&image.bytes(1024, 512), 0x3a),
    }
}

/// The damage was there before the file lost its name.
fn damaged_first(whole: &Image, damage: &dyn Fn(&mut Image)) -> Result<(), String> {
    let layout = Layout::read(whole);
    let tree = walk(whole)?.tree;
    let mut image = whole.clone();
    damage(&mut image);
    let mut life = Life::with_tree(image, tree, 111);
    life.open().map_err(|error| format!("{error:?}"))?;
    let error = match life.unlink("one", Usage::InUse) {
        Ok(id) => {
            life.sync(SyncScope::All)
                .map_err(|error| format!("{error:?}"))?;
            steps_until_error(&mut life, id)?
        }
        Err(error) => error,
    };
    let WriteError::Corrupted(corruption) = error else {
        return Err(format!("{error:?}"));
    };

    let frozen = Cause::Corrupted(corruption);
    let now = life.now();
    let waiting = life.volume.as_ref().unwrap().waiting().frozen;
    if waiting.is_none() {
        // The scan for the name read the damaged inode, so nothing began.
        life.unmount().map_err(|error| format!("{error:?}"))?;
        let mut before = whole.clone();
        damage(&mut before);
        let after = life.drive.image();
        if state(&after, &layout) != 1
            || outside(whole, &after, &layout) != outside(whole, &before, &layout)
        {
            return Err("a refused scan changed the volume".into());
        }
        return Ok(());
    }

    let next = life.release(life.planted("one"));
    let touched = outside(whole, &life.drive.image(), &layout);
    let marked = state(&life.drive.image(), &layout);
    let ended = life.volume.take().unwrap().unmount(now).map(drop);
    if waiting != Some(frozen)
        || next != Err(WriteError::ReadOnly(frozen))
        || ended.map_err(|failed| failed.error) != Err(WriteError::ReadOnly(frozen))
        || marked != 3
    {
        return Err(format!("{waiting:?}, {next:?}, state {marked}"));
    }
    // Only the damage differs from the volume before.
    let mut damaged = whole.clone();
    damage(&mut damaged);
    if touched != outside(whole, &damaged, &layout) {
        return Err(format!("the blocks {touched:?} changed"));
    }

    Ok(())
}

/// A mount finds the damage in a file that waits.
fn damaged_later(waiting: &Image, damage: &dyn Fn(&mut Image)) -> Result<(), String> {
    let layout = Layout::read(waiting);
    let mut image = waiting.clone();
    damage(&mut image);
    let drive = Drive::new(image.clone());
    let opened = open(drive.clone(), NOW, [5; 12]).map(drop);
    if !matches!(opened, Err(OpenError::Refused(Refusal::Metadata(_)))) {
        return Err(format!("{opened:?}"));
    }
    let touched = outside(&image, &drive.image(), &layout);
    if !touched.is_empty() {
        return Err(format!("the blocks {touched:?} changed"));
    }
    // What the check of the inode finds is refused before the first write.
    if drive.requests().writes == 0 {
        return Ok(());
    }
    if state(&drive.image(), &layout) != 3 {
        return Err("the volume has no mark".into());
    }
    let again = open(Drive::new(drive.image()), NOW, [6; 12]).map(drop);
    if !matches!(again, Err(OpenError::Refused(_))) {
        return Err(format!("the next mount gave {again:?}"));
    }

    Ok(())
}

#[test]
fn a_damaged_file_frees_no_other_block() {
    for name in ["file-1k", "list-4k"] {
        let whole = orphan_volume(name);
        let mut life = Life::new(whole.clone(), 110);
        life.open().unwrap();
        life.unlink("one", Usage::InUse).unwrap();
        life.sync(SyncScope::All).unwrap();
        life.volume.as_mut().unwrap().checkpoint().unwrap();
        let waiting = life.drive.image().flatten();
        for (what, damage) in damages(&whole) {
            damaged_first(&whole, &damage)
                .and_then(|()| damaged_later(&waiting, &damage))
                .unwrap_or_else(|error| panic!("{what} on {name}: {error}"));
        }
    }
}

/// The disk after a crash while this file waits for its removal or, with a size,
/// for its shortening. The log is empty.
fn waiting_disk(whole: &Image, name: &str, size: Option<u64>) -> Image {
    let mut life = Life::new(whole.clone(), 123);
    life.open().unwrap();
    match size {
        Some(size) => life.shorten_to(life.planted(name), size).unwrap(),
        None => drop(life.unlink(name, Usage::Unused).unwrap()),
    }
    life.sync(SyncScope::All).unwrap();
    life.volume.as_mut().unwrap().checkpoint().unwrap();

    life.drive.image().flatten()
}

/// What the record of an inode shows is found before anything changes: before
/// the entry of a call, and before the first write of a mount.
#[test]
fn a_damaged_record_is_found_before_the_first_write() {
    type Change = fn(&mut [u8]);
    let maps: [(&str, Change); 1] = [("no extents and no blocks", |record| {
        put32(record, 0x20, 0);
        put32(record, 0x1c, 0);
    })];
    // Three extents of 4, 4, and 3 blocks, at 0, 6, and 12.
    let flat: [(&str, Change); 14] = [
        ("no magic", |record| put16(record, 0x28, 0)),
        ("more entries than room", |record| put16(record, 0x2a, 5)),
        ("no room", |record| put16(record, 0x2c, 0)),
        ("too much room", |record| put16(record, 0x2c, 5)),
        ("extents as nodes", |record| put16(record, 0x2e, 1)),
        ("a deep tree", |record| put16(record, 0x2e, 6)),
        ("an extent in front of the last one", |record| {
            put32(record, 0x40, 3);
        }),
        ("an extent behind all logical blocks", |record| {
            put32(record, 0x4c, u32::MAX - 1);
        }),
        ("an empty extent", |record| put16(record, 0x50, 0)),
        ("an extent behind the volume", |record| {
            put32(record, 0x54, 1 << 20);
        }),
        ("an extent far behind the volume", |record| {
            put16(record, 0x52, 0x8000);
        }),
        ("a block in two extents", |record| {
            let block = le32(record, 0x3c) + 3;
            put32(record, 0x54, block);
        }),
        ("too few blocks", |record| {
            let blocks = le32(record, 0x1c) - 1;
            put32(record, 0x1c, blocks);
        }),
        ("no blocks", |record| put32(record, 0x1c, 0)),
    ];
    // Three leaves, for the blocks from 0, 9, and 12.
    let deep: [(&str, Change); 5] = [
        ("two leaves for one block", |record| put32(record, 0x40, 0)),
        ("a leaf in front of the last one", |record| {
            put32(record, 0x4c, 5);
        }),
        ("a leaf twice", |record| {
            let leaf = le32(record, 0x38);
            put32(record, 0x50, leaf);
        }),
        ("a leaf outside the volume", |record| {
            put32(record, 0x50, 1 << 20);
        }),
        // Each leaf needs itself and a block.
        ("too few blocks", |record| {
            let blocks = le32(record, 0x1c) / 11 * 6 - 1;
            put32(record, 0x1c, blocks);
        }),
    ];
    // The file has no blocks but one for attributes.
    let attributes: [(&str, Change); 2] = [
        ("its attributes as an extent", |record| {
            let block = le32(record, 0x68);
            put16(record, 0x2a, 1);
            put16(record, 0x38, 1);
            put32(record, 0x3c, block);
            put32(record, 4, 1);
            let blocks = le32(record, 0x1c) * 2;
            put32(record, 0x1c, blocks);
        }),
        ("no block for the attributes", |record| {
            put32(record, 0x1c, 0);
            put32(record, 4, 1);
        }),
    ];

    for volume in ["list-1k", "file-4k"] {
        let whole = orphan_volume(volume);
        let tree = walk(&whole).unwrap().tree;
        for (name, changes) in [
            ("flat", &maps[..]),
            ("dir", &maps),
            ("long0", &flat),
            ("one", &deep),
            ("alone", &attributes),
        ] {
            let number = number_of(&whole, &format!("lost+found/{name}"));
            let mut disks = vec![waiting_disk(&whole, name, None)];
            if name != "dir" && name != "alone" {
                disks.push(waiting_disk(&whole, name, Some(10)));
            }
            for (what, change) in changes {
                let context = format!("{what} in {name} on {volume}");
                for (index, disk) in disks.iter().enumerate() {
                    let mut image = disk.clone();
                    change_record(&mut image, number, change);
                    let drive = Drive::new(image);
                    let error = open(drive.clone(), NOW, [5; 12]).map(drop);
                    let damage = Refusal::Metadata(Corruption::Inode(number));
                    assert_eq!(
                        error,
                        Err(OpenError::Refused(damage)),
                        "{context}, disk {index}"
                    );
                    assert_eq!(drive.requests().writes, 0, "{context}, disk {index}");
                }

                let mut image = whole.clone();
                change_record(&mut image, number, change);
                for shorten in [false, true] {
                    if shorten && name == "dir" {
                        continue;
                    }
                    let mut life = Life::with_tree(image.clone(), tree.clone(), 124);
                    life.open().unwrap();
                    let error = if shorten {
                        life.shorten(life.planted(name), 0).unwrap_err()
                    } else {
                        life.unlink(name, Usage::Unused).unwrap_err()
                    };
                    let maps = le32(&life.layout().record(&image, number), 0x20) == 0;
                    assert_eq!(
                        matches!(error, WriteError::Unsupported(_)),
                        maps,
                        "{context}: {error:?}"
                    );
                    let waiting = life.volume.as_ref().unwrap().waiting();
                    assert_eq!(waiting.orphans, 0, "{context}");
                    assert_eq!(waiting.frozen.is_none(), maps, "{context}");
                }
            }
        }
    }
}

/// One step would free a leaf as the last block of the file and write it, or
/// free a block that an earlier step wrote.
#[test]
fn a_block_is_not_freed_and_written() {
    let whole = orphan_volume("list-1k");
    let layout = Layout::read(&whole);
    let tree = walk(&whole).unwrap().tree;
    let number = number_of(&whole, "lost+found/one");
    let leaf = leaf_of(&layout.record(&whole, number), 0);
    let ends = |life: &mut Life, error: WriteError, damaged: u32| {
        let damage = Corruption::Inode(damaged);
        assert_eq!(error, WriteError::Corrupted(damage));
        assert_eq!(state(&life.drive.image(), &layout), 3);
        let block = leaf as u64;
        let space = &life.volume.as_ref().unwrap().space;
        assert_eq!(space.waits(&(block..block + 1)), None);
    };

    let mut image = whole.clone();
    move_last_extent(&mut image, number, leaf);
    let mut life = Life::with_tree(image, tree.clone(), 125);
    life.open().unwrap();
    let id = life.planted("one");
    life.shorten(id, 1).unwrap();
    let error = life.go_on(id).unwrap_err();
    ends(&mut life, error, number);

    // The leaf belongs to another file, whose shortening changed it.
    let other = number_of(&whole, "lost+found/flat");
    let mut image = whole.clone();
    change_record(&mut image, other, |record| {
        put32(record, 0x34 + 3 * 12 + 8, u32::try_from(leaf).unwrap());
    });
    let mut life = Life::with_tree(image, tree, 126);
    life.open().unwrap();
    let id = life.planted("one");
    life.shorten(id, 1).unwrap();
    assert_eq!(life.go_on(id), Ok(Progress::Done));
    let id = life.unlink("flat", Usage::Unused).unwrap();
    let error = life.release(id).unwrap_err();
    ends(&mut life, error, other);
}

/// The operations that write in place use this check for any number.
#[test]
fn only_a_block_of_a_file_is_written_in_place() {
    let whole = orphan_volume("list-1k");
    let layout = Layout::read(&whole);
    let number = number_of(&whole, "lost+found/one");
    let leaf = leaf_of(&layout.record(&whole, number), 0);
    let group = (leaf - layout.first) / layout.per_group;
    let owner = Corruption::Inode(number);
    let check = |image: &Image, block: u64| {
        let mut life = Life::with_tree(image.clone(), walk(&whole).unwrap().tree, 127);
        life.open().unwrap();
        let file = life.handle(life.planted("one"));
        let volume = life.volume.as_mut().unwrap();
        let inode = volume.inode(file).unwrap();
        let mut work = Work {
            inode: &inode,
            budget: &mut Budget::for_change(),
        };
        let written = volume.check_written(block, &mut work);
        // The same block in the list of what is freed.
        volume
            .space
            .free(Freed {
                start: block,
                length: 1,
                contents: Contents::Metadata,
            })
            .unwrap();
        assert_eq!(volume.mark_free(&mut work), written, "{block}");

        written
    };

    assert_eq!(check(&whole, leaf as u64), Ok(()));
    let refused = Err(WriteError::Corrupted(owner));
    for block in [
        0,
        layout.blocks as u64,
        1 << 32,
        1 << 47,
        (1 << 48) - 1,
        u64::MAX,
    ] {
        assert_eq!(check(&whole, block), refused, "{block}");
    }

    let mut image = whole.clone();
    change_descriptor(&mut image, group, &|raw| {
        let flags = le16(raw, 0x12) | 2;
        put16(raw, 0x12, flags);
    });
    let error = check(&image, leaf as u64);
    assert!(
        matches!(error, Err(WriteError::Corrupted(Corruption::Descriptor(_)))),
        "{error:?}"
    );
}

/// An operation without room for the superblock is too large, and that is no
/// damage.
#[test]
fn a_full_operation_is_not_damage() {
    let mut life = Life::new(orphan_volume("list-1k"), 128);
    life.open().unwrap();
    let now = life.now();
    let volume = life.volume.as_mut().unwrap();
    for block in 0..CREDITS as u64 {
        let changed = &mut volume.reader.device.changed;
        assert!(changed.change(5000 + block, &[0; 1024]).is_ok());
    }
    let error = volume
        .reader
        .edit_superblock(Change::FirstOrphan(12))
        .map_err(WriteError::from);
    assert_eq!(error, Err(WriteError::TooLarge));
    assert_eq!(volume.finish_operation(error, now), error);
    let waiting = volume.waiting();
    assert_eq!((waiting.changes, waiting.frozen), (0, None));
}

/// The number of blocks has 48 bits. No test volume has a file that needs the
/// high ones.
#[test]
fn the_number_of_blocks_keeps_its_high_bits() {
    let mut image = orphan_volume("list-1k");
    let tree = walk(&image).unwrap().tree;
    let number = number_of(&image, "lost+found/flat");
    change_record(&mut image, number, |record| {
        put32(record, 0x1c, 2);
        put16(record, 0x74, 3);
    });
    let mut life = Life::with_tree(image, tree, 129);
    life.open().unwrap();
    let id = life.planted("flat");
    // The four extents have one block each, and two of them go.
    life.shorten(id, 2).unwrap();
    assert_eq!(life.go_on(id), Ok(Progress::Done));
    life.unmount().unwrap();
    let record = life.layout().record(&life.drive.image(), number);
    assert_eq!(
        (le32(&record, 0x1c), le16(&record, 0x74)),
        (u32::MAX - 1, 2)
    );
}

/// A leaf that stays is written in its place, so that place is checked too.
#[test]
fn a_leaf_in_fixed_metadata_is_not_changed() {
    for name in ["file-1k", "list-4k"] {
        let whole = orphan_volume(name);
        let layout = Layout::read(&whole);
        let tree = walk(&whole).unwrap().tree;
        let number = number_of(&whole, "lost+found/one");
        let leaf = leaf_of(&layout.record(&whole, number), 0);
        let shortened = |image: Image| {
            let mut life = Life::with_tree(image, tree.clone(), 117);
            life.open().unwrap();
            let id = life.planted("one");
            life.shorten(id, 1).unwrap();
            let end = life.go_on(id);
            if end.is_ok() {
                life.sync(SyncScope::All).unwrap();
                life.volume.as_mut().unwrap().checkpoint().unwrap();
            }

            (end, life.drive.image())
        };

        let (end, after) = shortened(whole.clone());
        assert_eq!(end, Ok(Progress::Done));
        let node = after.bytes(leaf * layout.block, layout.block);
        assert_eq!(le16(&node, 2), 1);
        // Nothing is left of the two other extents.
        assert!(node[24..48].iter().all(|&byte| byte == 0));

        let mut image = whole.clone();
        let place = layout.journal[layout.journal.len() - 1];
        let node = whole.bytes(leaf * layout.block, layout.block);
        image.write(place * layout.block, &node);
        change_record(&mut image, number, |record| {
            put32(record, 0x38, u32::try_from(place).unwrap());
        });
        let (end, after) = shortened(image);
        assert!(matches!(end, Err(WriteError::Corrupted(_))), "{end:?}");
        assert_eq!(after.bytes(place * layout.block, layout.block), node);
    }
}

#[test]
fn a_group_without_directories_loses_none() {
    let mut image = orphan_volume("list-1k");
    let tree = walk(&image).unwrap().tree;
    let layout = Layout::read(&image);
    let number = number_of(&image, "lost+found/dir");
    let group = (number as usize - 1) / layout.inodes_per_group as usize;
    change_descriptor(&mut image, group, &|raw| put_split(raw, [0x10, 0x30], 0));
    let mut life = Life::with_tree(image, tree, 121);
    life.open().unwrap();
    let id = life.unlink("dir", Usage::InUse).unwrap();
    let error = steps_until_error(&mut life, id).unwrap();
    assert!(matches!(
        error,
        WriteError::Corrupted(Corruption::Descriptor(_))
    ));
}

/// The last node above the leaves names one in front of its own first block.
#[test]
fn a_leaf_outside_the_range_of_its_node_is_refused() {
    let whole = orphan_volume("list-1k");
    let layout = Layout::read(&whole);
    let number = number_of(&whole, "lost+found/three");
    let record = layout.record(&whole, number);
    let seed = layout.inode_seed(number, &record);
    let upper = whole.bytes(leaf_of(&record, 0) * layout.block, layout.block);
    let last = 12 + (usize::from(le16(&upper, 2)) - 1) * 12;
    assert!(le16(&upper, 6) == 2 && le32(&upper, last) > 0);
    let node = le32(&upper, last + 4) as usize;
    let mut image = whole.clone();
    image.edit(span(node * layout.block, layout.block), |bytes| {
        put32(bytes, 12 + (usize::from(le16(bytes, 2)) - 1) * 12, 0);
        let end = 12 + usize::from(le16(bytes, 4)) * 12;
        let sum = crc(seed, &bytes[..end]);
        put32(bytes, end, sum);
    });
    let mut life = Life::with_tree(image.clone(), walk(&whole).unwrap().tree, 118);
    life.open().unwrap();
    let id = life.unlink("three", Usage::InUse).unwrap();
    let damage = Corruption::Extent(node as u64);
    assert_eq!(life.release(id), Err(WriteError::Corrupted(damage)));

    // A write into that node, and into its last leaf with the same damage.
    let start = u64::from(le32(&upper, last)) * layout.block as u64;
    let bytes = whole.bytes(node * layout.block, layout.block);
    let leaf = le32(&bytes, 12 + (usize::from(le16(&bytes, 2)) - 1) * 12 + 4) as usize;
    for (block, stream) in [(node, 119), (leaf, 120)] {
        let mut image = whole.clone();
        image.edit(span(block * layout.block, layout.block), |bytes| {
            put32(bytes, 12, 0);
            let end = 12 + usize::from(le16(bytes, 4)) * 12;
            let sum = crc(seed, &bytes[..end]);
            put32(bytes, end, sum);
        });
        let mut life = Life::damaged(&image, &walk(&whole).unwrap(), stream);
        life.open().unwrap();
        let id = life.planted("three");
        let end = life.tree().nodes[&id.number.0].size;
        let offset = if block == node { start } else { end - 1 };
        let damage = Corruption::Extent(block as u64);
        assert_eq!(
            life.write(id, (offset, 10)),
            Err(WriteError::Corrupted(damage))
        );
    }
}

/// An attribute block with a wrong count, with a wrong checksum, and a right one
/// inside the journal.
#[test]
fn a_damaged_attribute_block_is_not_changed() {
    let whole = orphan_volume("list-1k");
    let layout = Layout::read(&whole);
    let number = number_of(&whole, "lost+found/share1");
    let old = le32(&layout.record(&whole, number), 0x68) as usize;
    let journal = layout.journal[layout.journal.len() - 1];
    let place = |block: usize| span(block * layout.block, layout.block);
    let seal = |bytes: &mut [u8], block: usize| {
        put32(bytes, 0x10, 0);
        let start = crc(layout.seed, &(block as u64).to_le_bytes());
        let sum = crc(start, bytes);
        put32(bytes, 0x10, sum);
    };
    let bytes = whole.bytes(old * layout.block, layout.block);
    let mut same = bytes.clone();
    seal(&mut same, old);
    assert_eq!(same, bytes);

    type Change<'a> = (usize, &'a dyn Fn(&mut [u8]));
    let changes: [Change<'_>; 3] = [
        (old, &|bytes| {
            put32(bytes, 4, 0);
            seal(bytes, old);
        }),
        (old, &|bytes| bytes[0x10] ^= 1),
        (journal, &|bytes| seal(bytes, journal)),
    ];
    for (index, (block, change)) in changes.into_iter().enumerate() {
        let mut changed = bytes.clone();
        change(&mut changed);
        let mut image = whole.clone();
        image.edit(place(block), |bytes| bytes.copy_from_slice(&changed));
        change_record(&mut image, number, |record| {
            put32(record, 0x68, u32::try_from(block).unwrap());
        });
        let mut life = Life::with_tree(image, walk(&whole).unwrap().tree, 120);
        life.open().unwrap();
        // Reading the file checks its attributes too, so a scan can find the
        // damage. A scan is no change and freezes nothing.
        let (error, freezes) = match life.unlink("share1", Usage::InUse) {
            Ok(id) => (steps_until_error(&mut life, id).unwrap(), true),
            Err(error) => (error, false),
        };
        assert!(
            matches!(error, WriteError::Corrupted(_)),
            "{index}: {error:?}"
        );
        let volume = life.volume.as_mut().unwrap();
        assert_eq!(volume.waiting().frozen.is_some(), freezes, "{index}");
        assert_eq!(volume.sync(SyncScope::All, NOW).is_err(), freezes);
        let after = life.drive.image();
        assert_eq!(after.bytes(block * layout.block, layout.block), changed);
    }
}

/// A read that fails in the middle leaves nothing for the next operation.
#[test]
fn a_failed_read_drops_the_whole_operation() {
    type Call = fn(&mut Life, InodeId) -> Result<(), WriteError>;
    let calls: [Call; 4] = [
        |life, _| life.unlink("two", Usage::InUse).map(drop),
        |life, _| life.release(life.planted("one")).map(drop),
        // Has no blocks, so its entry goes before the bitmap is read.
        |life, _| life.release(life.planted("pipe")).map(drop),
        |life, cut| life.go_on(cut).map(drop),
    ];
    let mut failed = 0;
    for call in calls {
        for request in 0.. {
            let mut life = Life::new(orphan_volume("file-1k"), 122);
            life.open().unwrap();
            for name in ["one", "pipe"] {
                life.unlink(name, Usage::InUse).unwrap();
            }
            let id = life.planted("cut2");
            life.shorten(id, 1).unwrap();
            let state = |life: &Life| {
                let volume = life.volume.as_ref().unwrap();
                let orphans = volume.waiting().orphans;
                (orphans, volume.stats(), volume.space.waiting())
            };
            let before = state(&life);
            life.drive.plan(life.drive.total() + request, Fault::Fails);
            if call(&mut life, id).is_ok() {
                break;
            }
            failed += 1;
            // Another operation joins the transaction, and not what was dropped.
            let file = life.planted("flat");
            life.change(file, NOTHING).unwrap();
            assert_eq!(state(&life), before);
            call(&mut life, id).unwrap();
            life.unmount().unwrap();
            life.open().unwrap();
            life.unmount().unwrap();
            walk(&life.drive.image()).unwrap();
        }
    }
    assert!(failed > 10, "{failed}");
}

/// Bytes that change on the device after the mount has checked them.
#[test]
fn an_orphan_block_is_checked_again_before_it_changes() {
    let whole = orphan_volume("file-1k");
    let mut life = Life::new(whole, 119);
    life.open().unwrap();
    let place = life.layout().orphan_blocks[0] * life.layout().block;
    life.drive
        .edit(|image| image.edit(span(place + 100, 4), |bytes| bytes[0] ^= 1));
    let damage = Corruption::Inode(life.layout().orphan_file.unwrap());
    let error = life.unlink("one", Usage::InUse).unwrap_err();
    assert_eq!(error, WriteError::Corrupted(damage));
}

#[test]
fn a_file_that_cannot_change_keeps_its_name_and_size() {
    type Rule = (fn(&mut [u8]), fn(&WriteError) -> bool);
    let rules: [Rule; 5] = [
        (
            |record| put32(record, 0x20, 0x80010),
            |error| *error == WriteError::Protected,
        ),
        (
            |record| put32(record, 0x20, 0x80020),
            |error| *error == WriteError::Protected,
        ),
        (
            |record| put32(record, 0x20, 0x84000),
            |error| matches!(error, WriteError::Unsupported(_)),
        ),
        (
            |record| put32(record, 0x20, 0),
            |error| matches!(error, WriteError::Unsupported(_)),
        ),
        (
            |record| put16(record, 0x80, 20),
            |error| *error == WriteError::SmallInode,
        ),
    ];
    let whole = orphan_volume("list-1k");
    let number = number_of(&whole, "lost+found/one");
    let tree = walk(&whole).unwrap().tree;
    for (index, (change, is_right)) in rules.into_iter().enumerate() {
        let mut image = whole.clone();
        change_record(&mut image, number, change);
        let mut life = Life::with_tree(image, tree.clone(), 112);
        life.open().unwrap();
        let id = life.planted("one");
        let removed = life.unlink("one", Usage::Unused).unwrap_err();
        let shorter = life.shorten(id, 0).unwrap_err();
        assert!(is_right(&removed), "rule {index}: {removed:?}");
        assert!(is_right(&shorter), "rule {index}: {shorter:?}");
        let waiting = life.volume.as_ref().unwrap().waiting();
        assert_eq!((waiting.changes, waiting.orphans), (0, 0));
        assert_eq!(waiting.frozen, None);
        assert_eq!(life.release(id).unwrap_err(), WriteError::HasName);
    }
}

#[test]
fn only_a_file_without_a_name_is_released() {
    let mut life = Life::new(orphan_volume("file-1k"), 113);
    life.open().unwrap();
    let named = life.planted("two");
    assert_eq!(life.release(named), Err(WriteError::HasName));
    life.shorten(named, 1).unwrap();
    assert_eq!(life.release(named), Err(WriteError::HasName));
    let bad = Timestamp {
        nanoseconds: 1_000_000_000,
        ..NOW
    };
    let handle = life.handle(named);
    let volume = life.volume.as_mut().unwrap();
    assert_eq!(volume.release(handle, bad), Err(WriteError::InvalidTime));
    let change = SetSize {
        file: handle,
        size: 0,
        now: bad,
    };
    let error = volume.set_size(change);
    assert_eq!(error, Err(WriteError::InvalidTime));
    life.sync(SyncScope::All).unwrap();
    assert_eq!(life.go_on(named), Ok(Progress::More));
    // The step is more than a change of times.
    life.sync(SyncScope::Data).unwrap();
    assert_eq!(life.volume.as_ref().unwrap().waiting().changes, 0);

    // A file in use stays readable, and its metadata can change.
    let id = life.unlink("one", Usage::InUse).unwrap();
    let handle = life.handle(id);
    let now = life.now();
    let volume = life.volume.as_mut().unwrap();
    let inode = volume.inode(handle).unwrap();
    assert_eq!(inode.metadata.links, Some(0));
    let change = super::super::metadata::SetMetadata {
        file: handle,
        mode: Some(0o600),
        uid: None,
        gid: None,
        accessed: None,
        modified: None,
        now,
    };
    assert_eq!(volume.set_metadata(change).unwrap().metadata.mode, 0o600);
    assert_eq!(volume.waiting().orphans, 2);

    // Its handle is stale after the last step, and so is one of a mount before.
    while life.release(id).unwrap() == Progress::More {}
    assert_eq!(life.release(id), Err(WriteError::Stale));
    let volume = life.volume.take().unwrap();
    let end = volume.unmount(now).map_err(|failed| failed.error).unwrap();
    assert!(matches!(end, Unmounted::OrphansLeft { orphans: 1, .. }));
    life.open().unwrap();
    let volume = life.volume.as_mut().unwrap();
    assert_eq!(volume.release(handle, now), Err(WriteError::WrongVolume));
    assert_eq!(volume.waiting().orphans, 0);
    let file = life.files[0];
    life.change(file, NOTHING).unwrap();
}

/// Blocks from one group after another.
fn spread(image: &Image) -> impl Iterator<Item = usize> {
    let layout = Layout::read(image);
    let mut groups = vec![Vec::new(); layout.groups];
    for block in free_blocks(image) {
        groups[(block - layout.first) / layout.per_group].push(block);
    }

    (0..).flat_map(move |index| {
        // Neighbors have their descriptors in different blocks.
        let blocks: Vec<_> = (0..groups.len())
            .filter_map(|step| groups[step * 17 % groups.len()].get(index * 2).copied())
            .collect();
        blocks
    })
}

struct Steps {
    /// Free blocks after each step, less those before it.
    freed: Vec<u64>,
    changed: Vec<usize>,
    reads: Vec<usize>,
}

/// Gives `empty` a tree and removes it, with a commit after each step.
fn removal(shape: (&[usize], u16), blocks: impl Fn(&Image) -> Vec<usize>) -> Steps {
    let (mut life, id) = shortened(shape, blocks);
    let mut steps = Steps {
        freed: Vec::new(),
        changed: Vec::new(),
        reads: Vec::new(),
    };
    loop {
        let before = life.volume.as_ref().unwrap().stats().free_blocks;
        let reads = life.drive.requests().reads;
        let progress = life.go_on(id).unwrap();
        let volume = life.volume.as_ref().unwrap();
        steps.freed.push(volume.stats().free_blocks - before);
        steps.changed.push(volume.waiting().changes);
        steps.reads.push(life.drive.requests().reads - reads);
        life.sync(SyncScope::All).unwrap();
        if progress == Progress::Done {
            break;
        }
    }
    life.unmount().unwrap();
    walk(&life.drive.image()).unwrap();

    steps
}

/// The wide volume with a file without blocks.
fn empty_file() -> (Image, u32) {
    let mut image = wide_volume("file-1k", 64);
    let number = number_of(&image, "empty");
    change_record(&mut image, number, |record| {
        record[0x28..0x64].fill(0);
        put16(record, 0x28, 0xf30a);
        put16(record, 0x2c, 4);
        put32(record, 0x1c, 0);
    });
    settle(&mut image);

    (image, number)
}

/// A file on the wide volume that will lose all its blocks. The shape has the
/// extents of each leaf and the depth of the tree.
fn shortened(
    (leaves, depth): (&[usize], u16),
    blocks: impl Fn(&Image) -> Vec<usize>,
) -> (Life, InodeId) {
    let (image, number) = empty_file();
    let blocks = blocks(&image);
    let count: usize = leaves.iter().sum();
    let (data, tree) = blocks.split_at(count);
    let runs: Vec<_> = data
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
        runs_per_leaf: leaves[0],
        fanout: if depth == 5 { 2 } else { 20 },
        depth,
        free: tree,
    };

    shorten_all((image, number), &shape)
}

fn shorten_all((mut image, number): (Image, u32), shape: &Shape<'_>) -> (Life, InodeId) {
    plant_tree(&mut image, number, shape);
    settle(&mut image);
    let mut life = Life::new(image, 114);
    life.open().unwrap();
    let id = life.planted_root("empty");
    life.shorten(id, 0).unwrap();
    life.sync(SyncScope::All).unwrap();

    (life, id)
}

#[test]
fn a_step_changes_at_most_16_groups() {
    // Each block and each node lies in another group than the one before.
    let steps = removal((&[1; 40], 5), |image| spread(image).take(200).collect());
    assert!(steps.freed.len() >= 5, "{:?}", steps.freed);
    // 16 bitmaps, 4 blocks of descriptors, the superblock, the inode, and at
    // most 5 nodes that stay.
    assert!(
        steps.changed.iter().all(|&count| count <= 27),
        "{:?}",
        steps.changed
    );
    assert!(steps.freed.iter().all(|&freed| freed <= 16));
    assert!(
        steps.freed.iter().any(|&freed| freed >= 11),
        "{:?}",
        steps.freed
    );
    assert!(
        steps.reads.iter().all(|&reads| reads <= 192),
        "{:?}",
        steps.reads
    );
}

#[test]
fn a_step_frees_at_most_256_ranges_and_enters_16_leaves() {
    // Every second block of a few groups, so that no two make one range.
    let gaps = |image: &Image| free_blocks(image).into_iter().step_by(2).collect();
    let steps = removal((&[80; 7], 2), gaps);
    // The first step keeps places for the leaf and the node above it.
    assert_eq!(steps.freed.len(), 3, "{:?}", steps.freed);
    assert!(steps.freed.iter().all(|&freed| freed <= 256));
    assert!(steps.freed[0] >= 254, "{:?}", steps.freed);

    // With one level above the leaves, each step frees 16 leaves and their
    // blocks.
    let steps = removal((&[1; 40], 2), gaps);
    assert_eq!(steps.freed.len(), 3, "{:?}", steps.freed);

    // With five levels, the visits end a step earlier.
    let steps = removal((&[1; 40], 5), gaps);
    assert!(steps.freed.len() > 3, "{:?}", steps.freed);
}

/// One extent lies in two groups, and the leaf directly in front of it.
#[test]
fn neighbors_are_freed_apart_if_their_group_or_contents_differ() {
    let (image, number) = empty_file();
    let layout = Layout::read(&image);
    let border = layout.first + 20 * layout.per_group;
    let runs = [Extent {
        logical: 0,
        physical: border - 2,
        length: 5,
        unwritten: false,
    }];
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 1,
        fanout: 1,
        depth: 1,
        free: &[border - 3],
    };
    let (mut life, id) = shorten_all((image, number), &shape);
    assert_eq!(life.go_on(id), Ok(Progress::Done));
    let waits = |life: &Life| {
        let space = &life.volume.as_ref().unwrap().space;
        space.waits(&(border as u64 - 10..border as u64 + 10))
    };
    let [leaf, first] = [3, 2].map(|back| border as u64 - back);
    assert_eq!(waits(&life), Some(leaf..first));
    life.sync(SyncScope::All).unwrap();
    assert_eq!(waits(&life), Some(leaf..first));
    let space = &life.volume.as_ref().unwrap().space;
    assert_eq!(space.waits(&(first..first + 5)), None);
    life.unmount().unwrap();
    walk(&life.drive.image()).unwrap();
}

/// Each extent is a range of its own, and no sync ends their wait. A commit
/// ends the wait of the extents, and only a checkpoint that of the nodes.
#[test]
fn at_most_1024_freed_ranges_wait() {
    let extents = most_waiting((&[80; 20], 2));
    assert!((769..=1024).contains(&extents), "{extents}");
    let nodes = most_waiting((&[1; 1100], 3));
    assert!((769..=1024).contains(&nodes), "{nodes}");
}

fn most_waiting(leaves: (&[usize], u16)) -> usize {
    let gaps = |image: &Image| free_blocks(image).into_iter().step_by(2).collect();
    let (mut life, id) = shortened(leaves, gaps);
    let mut most = 0;
    loop {
        let progress = life.go_on(id).unwrap();
        most = most.max(life.volume.as_ref().unwrap().space.waiting());
        if progress == Progress::Done {
            return most;
        }
    }
}

/// Reads and writes of the steps that finish orphans.
#[test]
fn a_mount_finishes_orphans_in_bounded_steps() {
    let mut life = Life::new(orphan_volume("file-1k"), 115);
    life.open().unwrap();
    super::orphans::waiting_files(&mut life);
    life.sync(SyncScope::All).unwrap();
    let count = life.volume.as_ref().unwrap().waiting().orphans;
    let tree: Tree = life.tree().clone();

    let drive = Drive::new(life.drive.image().flatten());
    let mut opening = Opening::new(drive.clone(), NOW, [5; 12]).unwrap();
    let mut finishing = 0;
    let volume = loop {
        let before = drive.requests();
        let next = opening.step().unwrap();
        let after = drive.requests();
        assert!(after.reads - before.reads <= 192);
        // A commit takes at most 132 blocks, and a checkpoint 257.
        assert!(after.writes - before.writes <= 132 + 257);
        match next {
            OpenStep::More(next) => {
                finishing += usize::from(next.finishes_orphans());
                opening = next;
            }
            OpenStep::Ready(volume) => break volume,
        }
    };
    assert!(finishing > count);
    assert_eq!(volume.waiting().orphans, 0);
    volume.unmount(NOW).map_err(|failed| failed.error).unwrap();
    assert_eq!(walk(&drive.image()).unwrap().tree, tree);
}
