//! Places for files that wait, and entries that Axiom cannot have made.

use alloc::vec::Vec;

use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::{OpenError, WriteError};
use super::bytes::{crc, le16, le32, put_split, put16, put32};
use super::cuts::Plan;
use super::disk::{Drive, Image, span};
use super::files::{
    add_files, change_record, change_superblock, empty_file, number_of, orphan_volume,
    seal_descriptor, seal_record, shrink_orphan_file, volume, wide_volume,
};
use super::life::{Life, open};
use super::recovery::{Checker, Depth};
use super::walk::{Layout, walk};
use crate::journal::Refusal;
use crate::{Corruption, InodeId, Timestamp};

const NOW: Timestamp = Timestamp {
    seconds: 1_900_000_000,
    nanoseconds: 0,
};

/// An open volume with this many empty files. Its orphan file has one block.
fn many_files(name: &str, count: usize) -> Life {
    let mut image = volume(name);
    shrink_orphan_file(&mut image, 1);
    add_files(&mut image, count);
    let mut life = Life::new(image.flatten(), 101);
    life.open().unwrap();

    life
}

/// The names that [`add_files`] gave.
fn names(life: &Life) -> Vec<alloc::string::String> {
    life.tree()
        .names
        .keys()
        .filter(|(_, name)| name.len() == 4 && name[0] == b'0')
        .map(|(_, name)| alloc::string::String::from_utf8(name.clone()).unwrap())
        .collect()
}

fn refuses(life: &mut Life, call: impl FnOnce(&mut Life) -> Result<(), WriteError>) {
    let states = life.states.len();
    let waiting = life.volume.as_ref().unwrap().waiting();
    assert_eq!(call(life), Err(WriteError::TooManyOrphans));
    assert_eq!(life.states.len(), states);
    assert_eq!(life.volume.as_ref().unwrap().waiting(), waiting);
    assert_eq!(waiting.frozen, None);
}

/// Fills the table in each way. One place stays for a file that nobody uses.
fn fills(name: &str, capacity: usize) {
    let mut life = many_files(name, 300);
    if name.starts_with("list") {
        let volume = life.volume.as_mut().unwrap();
        volume.orphans.set_capacity(capacity);
    }
    let names = names(&life);
    let mut names = names.iter();
    let mut next = || names.next().unwrap().as_str();

    // A file that already has an entry needs no other place.
    let early = next();
    let first = life.planted(early);
    grow_size(&mut life, first);
    life.shorten(first, 0).unwrap();
    let mut used = Vec::new();
    for _ in 0..capacity - 17 {
        used.push(life.unlink(next(), Usage::InUse).unwrap());
    }
    life.unlink(early, Usage::InUse).unwrap();
    let refused = next();
    refuses(&mut life, |life| {
        life.unlink(refused, Usage::InUse).map(drop)
    });

    let mut cut = Vec::new();
    for _ in 0..15 {
        let id = life.planted(next());
        grow_size(&mut life, id);
        life.shorten(id, 0).unwrap();
        cut.push(id);
    }
    assert_eq!(life.orphans.len(), capacity - 1);
    let id = life.planted(refused);
    grow_size(&mut life, id);
    refuses(&mut life, |life| life.shorten(id, 0));

    let last = life.unlink(next(), Usage::Unused).unwrap();
    assert_eq!(life.orphans.len(), capacity);
    let more = next();
    refuses(&mut life, |life| life.unlink(more, Usage::Unused).map(drop));
    let directory = life.lost_found();
    let names = [refused, more].map(|name| (directory, name.as_bytes()));
    refuses(&mut life, |life| {
        life.rename(names, Usage::Unused).map(drop)
    });

    // The place that a removal frees is the next one that is taken.
    assert_eq!(life.release(last), Ok(Progress::Done));
    assert_eq!(life.release(last), Err(WriteError::Stale));
    let last = life.unlink(more, Usage::Unused).unwrap();
    assert_eq!(life.release(last), Ok(Progress::Done));
    assert_eq!(life.release(used[3]), Ok(Progress::Done));
    life.unlink(refused, Usage::InUse).unwrap();
    assert_eq!(life.go_on(cut[1]), Ok(Progress::Done));

    // The rest waits for the next mount.
    let tree = life.tree().clone();
    life.unmount().unwrap();
    life.open().unwrap();
    life.unmount().unwrap();
    assert_eq!(walk(&life.drive.image()).unwrap().tree, tree);
}

/// Gives an empty file one byte in a hole, so that it can be shortened.
fn grow_size(life: &mut Life, id: InodeId) {
    life.grow(id, 1).unwrap();
}

#[test]
fn a_full_orphan_file_refuses_more() {
    fills("file-1k", 254);
}

#[test]
fn a_full_list_refuses_more() {
    fills("list-1k", 40);
}

/// The list as the superblock and the inodes name it.
fn listed(life: &mut Life) -> Vec<u32> {
    let layout = Layout::read(&life.drive.image());
    let device = &mut life.volume.as_mut().unwrap().reader.device;
    let mut read = |offset: usize, at: usize| {
        let start = offset / layout.block * layout.block;
        let mut bytes = alloc::vec![0; layout.block];
        crate::BlockRead::read(device, start as u64, &mut bytes).unwrap();
        le32(&bytes, offset - start + at)
    };
    let mut list = Vec::new();
    let mut next = read(1024, 0xe8);
    while next != 0 {
        list.push(next);
        next = read(layout.record_at(next), 0x14);
    }

    list
}

#[test]
fn a_long_list_keeps_its_order() {
    let mut life = many_files("list-1k", 420);
    let mut want = Vec::new();
    for name in names(&life) {
        let id = life.unlink(&name, Usage::InUse).unwrap();
        want.insert(0, id);
    }
    let numbers = |ids: &[InodeId]| ids.iter().map(|id| id.number.0).collect::<Vec<_>>();
    assert_eq!(listed(&mut life), numbers(&want));
    // The start, the end, and random places.
    for step in 0..100 {
        let index = match step {
            0 => 0,
            1 => want.len() - 1,
            _ => life.random.below(want.len()),
        };
        let id = want.remove(index);
        assert_eq!(life.release(id), Ok(Progress::Done));
        if step % 10 < 2 {
            assert_eq!(listed(&mut life), numbers(&want));
        }
    }
    life.sync(SyncScope::All).unwrap();

    // The next mount reads 320 entries, in steps of 16. Their inodes fill 80
    // blocks, so that the list is also cut between two transactions.
    let tree = life.tree().clone();
    let area = life.area.clone();
    let mut life = Life::with_tree(life.drive.image().flatten(), tree, 102);
    life.area = area;
    life.open().unwrap();
    life.unmount().unwrap();
    let plan = Plan {
        stride: 37,
        ..Plan::full(10, 103)
    };
    Checker::new(&life.trace(), Depth::Flat).all(plan).unwrap();
}

/// The disk of a volume that is in use and has nothing to replay.
fn in_use(name: &str) -> Image {
    let mut life = Life::new(orphan_volume(name), 104);
    life.open().unwrap();

    life.drive.image()
}

/// Puts entries in the first places of a block of the orphan file.
fn put_entries(image: &mut Image, logical: usize, entries: &[u32]) {
    let layout = Layout::read(image);
    let number = layout.orphan_file.unwrap();
    let block = layout.orphan_blocks[logical];
    let seed = layout.inode_seed(number, &layout.record(image, number));
    image.edit(span(block * layout.block, layout.block), |bytes| {
        for (index, entry) in entries.iter().enumerate() {
            put32(bytes, index * 4, *entry);
        }
        let end = bytes.len() - 8;
        let sum = crc(crc(seed, &(block as u64).to_le_bytes()), &bytes[..end]);
        put32(bytes, end + 4, sum);
    });
}

fn refused(image: Image, what: &str) {
    let drive = Drive::new(image);
    let error = open(drive.clone(), NOW, [3; 12]).map(drop);
    assert!(
        matches!(
            error,
            Err(OpenError::Refused(
                Refusal::Corrupted | Refusal::Unsupported | Refusal::Metadata(Corruption::Inode(_))
            ))
        ),
        "{what}: {error:?}"
    );
    assert_eq!(drive.requests().writes, 0, "{what}");
}

fn first_free_inode(image: &Image) -> u32 {
    let layout = Layout::read(image);
    let tree = walk(image).unwrap().tree;

    (layout.first_inode..)
        .find(|number| !tree.nodes.contains_key(number) && layout.orphan_file != Some(*number))
        .unwrap()
}

#[test]
fn entries_that_no_mount_of_axiom_made_are_refused() {
    type Damage = (&'static str, fn(&mut [u8]));
    const RECORDS: [Damage; 5] = [
        ("immutable", |record| {
            let flags = le32(record, 0x20) | 0x10;
            put32(record, 0x20, flags);
        }),
        ("journaled", |record| {
            let flags = le32(record, 0x20) | 0x4000;
            put32(record, 0x20, flags);
        }),
        ("a block map", |record| {
            let flags = le32(record, 0x20) & !0x80000;
            put32(record, 0x20, flags);
        }),
        ("a small inode", |record| put16(record, 0x80, 20)),
        ("no type", |record| put16(record, 0, 0o644)),
    ];
    for name in ["list-1k", "file-1k", "list-4k", "file-4k"] {
        let image = in_use(name);
        let layout = Layout::read(&image);
        let filed = layout.orphan_file.is_some();
        let plant = |image: &mut Image, inode: u32| {
            if filed {
                put_entries(image, 0, &[inode]);
            } else {
                change_superblock(image, |sb| put32(sb, 0xe8, inode));
            }
        };
        let total = layout.inodes_per_group * u32::try_from(layout.groups).unwrap();
        // The resize inode, the journal, a free one, one outside the table, the
        // root directory, and the link and the directory still have names.
        let numbers = [
            7,
            8,
            first_free_inode(&volume(name)),
            total + 1,
            u32::MAX,
            2,
            number_of(&image, "lost+found/link"),
            number_of(&image, "lost+found/dir"),
            layout.orphan_file.unwrap_or(1),
        ];
        for number in numbers {
            let mut image = image.clone();
            plant(&mut image, number);
            refused(image, &alloc::format!("{name}: inode {number}"));
        }

        let file = number_of(&image, "lost+found/one");
        for (what, damage) in RECORDS {
            let mut image = image.clone();
            change_record(&mut image, file, damage);
            plant(&mut image, file);
            refused(image, what);
        }

        // Entries of the other form.
        let mut other = image.clone();
        if filed {
            change_superblock(&mut other, |sb| put32(sb, 0xe8, file));
        } else {
            change_superblock(&mut other, |sb| {
                let flags = le32(sb, 0x64) | 0x10000;
                put32(sb, 0x64, flags);
            });
        }
        refused(other, "another form");

        // The same file twice.
        let second = number_of(&image, "lost+found/two");
        let mut twice = image.clone();
        if filed {
            put_entries(&mut twice, 0, &[file, second, file]);
            refused(twice, "two entries");
        } else {
            plant(&mut twice, file);
            let mut itself = twice.clone();
            change_record(&mut itself, file, |record| put32(record, 0x14, file));
            refused(itself, "a list with one entry that names itself");
            change_record(&mut twice, file, |record| put32(record, 0x14, second));
            change_record(&mut twice, second, |record| put32(record, 0x14, file));
            refused(twice, "a loop");
        }
    }
}

#[test]
fn more_than_4096_entries_are_refused() {
    let mut life = Life::new(volume("file-4k"), 105);
    life.open().unwrap();
    let mut image = life.drive.image();
    let layout = Layout::read(&image);
    let places = (layout.block - 8) / 4;
    let count = layout.orphan_blocks.len();
    assert!(places * count > 4096);
    // The count comes before the check of any inode.
    let entries: Vec<u32> = (0..4097).map(|index| 20 + index).collect();
    for (logical, entries) in entries.chunks(places).enumerate() {
        put_entries(&mut image, logical, entries);
    }
    let drive = Drive::new(image);
    let error = open(drive.clone(), NOW, [3; 12]).map(drop);
    let number = layout.orphan_file.unwrap();
    assert_eq!(
        error,
        Err(OpenError::Refused(Refusal::Metadata(Corruption::Inode(
            number
        ))))
    );
    assert_eq!(drive.requests().writes, 0);
}

#[test]
fn a_file_without_a_name_is_hidden_until_it_waits() {
    let mut image = orphan_volume("list-1k");
    let number = number_of(&image, "lost+found/one");
    change_record(&mut image, number, |record| {
        assert_eq!(le16(record, 0x1a), 1);
        put16(record, 0x1a, 0);
    });
    let record = Layout::read(&image).record(&image, number);
    let id = InodeId {
        number: crate::InodeNumber(number),
        generation: le32(&record, 0x64),
    };
    let mut volume = open(Drive::new(image), NOW, [3; 12]).unwrap();
    let handle = super::super::Handle {
        mount: volume.reader.mount,
        id,
    };
    assert_eq!(
        volume.inode(handle).map(drop),
        Err(WriteError::Corrupted(Corruption::Inode(number)))
    );
}

/// A volume in use with a list of this many files without a name.
fn long_list(count: u32) -> Image {
    const FIRST_GROUP: u32 = 20;
    let mut life = Life::new(wide_volume("file-1k", 64), 106);
    life.open().unwrap();
    let mut image = life.drive.image().flatten();
    let layout = Layout::read(&image);
    let first = FIRST_GROUP * layout.inodes_per_group + 1;
    change_superblock(&mut image, |sb| {
        // The volume had an orphan file until now.
        for (at, flag) in [(0x5c, 0x1000), (0x64, 0x10000)] {
            let features = le32(sb, at) & !flag;
            put32(sb, at, features);
        }
        put32(sb, 0xe8, first);
    });

    for index in 0..count {
        let next = if index + 1 < count {
            first + index + 1
        } else {
            0
        };
        image.edit(span(layout.record_at(first + index), 256), |record| {
            record.copy_from_slice(&empty_file(first + index));
            put16(record, 0x1a, 0);
            put32(record, 0x14, next);
            seal_record(&layout, first + index, record);
        });
    }
    let bits = layout.inodes_per_group as usize;
    for group in 0..count.div_ceil(layout.inodes_per_group) {
        let group = (FIRST_GROUP + group) as usize;
        let mut raw = layout.descriptor(&image, group);
        let bitmap = alloc::vec![0xff; layout.block];
        image.write(le32(&raw, 4) as usize * layout.block, &bitmap);
        put_split(
            &mut raw,
            [0x1a, 0x3a],
            crc(layout.seed, &bitmap[..bits / 8]),
        );
        put_split(&mut raw, [0x0e, 0x2e], 0);
        put_split(&mut raw, [0x1c, 0x32], 0);
        let flags = le16(&raw, 0x12) & !1;
        put16(&mut raw, 0x12, flags);
        seal_descriptor(&layout, group, &mut raw);
        image.edit(span(layout.descriptor_at(group), 64), |bytes| {
            bytes.copy_from_slice(&raw);
        });
    }

    image
}

#[test]
fn a_list_can_have_4096_entries() {
    let volume = open(Drive::new(long_list(4096)), NOW, [3; 12]).unwrap();
    assert_eq!(volume.waiting().orphans, 0);
    refused(long_list(4097), "4,097 entries");
}
