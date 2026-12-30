//! Files that are written and grown, cut at every write and flush.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::WriteError;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::write::{ReadFrom, WriteStep};
use super::audit::audit;
use super::bytes::{le16, put16, put32, split16};
use super::cuts::Plan;
use super::disk::{Image, span};
use super::files::{
    Extent, Shape, VOLUMES, change_record, change_superblock, free_blocks, fresh_volume, number_of,
    plant_filler, plant_tree, roomy_volume, settle, volume,
};
use super::life::{Cost, Life, NOTHING, Trace};
use super::orphans::{Pace, Script, Traced};
use super::recovery::{Checker, Counts, Depth};
use super::std::{eprintln, thread};
use super::walk::{Layout, walk};
use crate::InodeId;
use crate::mistake::{Mistake, with};

/// Where a write or a new size ends, seen from the end of the block that a
/// shortening ended in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum End {
    Inside,
    Exactly,
    OneBehind,
    Far,
}

/// Whether the bytes behind the old end come from the caller or are zeros.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Growth {
    Data,
    Zeros,
}

/// Only a write in the place of older bytes leaves nothing but new times.
#[test]
fn a_sync_of_data_commits_only_what_a_read_needs() {
    let mut life = Life::new(data_volume("file-4k"), 207);
    life.open().unwrap();
    let block = life.layout().block as u64;
    let id = life.planted("long0");
    life.sync(SyncScope::All).unwrap();
    for (start, commits) in [
        (block, false),
        (4 * block, true),
        (6 * block, true),
        (15 * block, true),
        (15 * block, false),
    ] {
        life.write_all(id, (start, 100)).unwrap();
        let flushes = life.drive.requests().flushes;
        life.sync(SyncScope::Data).unwrap();
        let flushes = life.drive.requests().flushes - flushes;
        let changes = life.volume.as_ref().unwrap().waiting().changes;
        assert_eq!(
            (changes == 0, flushes),
            (commits, if commits { 2 } else { 1 })
        );
        life.sync(SyncScope::Data).unwrap();
        life.sync(SyncScope::All).unwrap();
        // Everything is durable now, so a sync writes and flushes nothing.
        let requests = life.drive.requests();
        life.sync(SyncScope::Data).unwrap();
        life.sync(SyncScope::All).unwrap();
        assert_eq!(life.drive.requests(), requests);
    }
}

/// What one write can cost: the credits that ADR 0058 gives it, and visits.
pub(super) const WRITE_CREDITS: usize = 24;
pub(super) const WRITE_VISITS: u16 = 110;

/// Free blocks that an ordinary write leaves on the volumes of these tests.
pub(super) const RESERVE: u32 = 5;

/// The files of the tests for orphans, on a volume that is less full.
pub(super) fn data_volume(name: &str) -> Image {
    let mut image = roomy_volume(name);
    change_superblock(&mut image, |sb| put32(sb, 8, RESERVE));

    image.flatten()
}

/// A mounted volume whose trace has writes.
fn script(name: &str, pace: (Pace, u64)) -> Script {
    let mut script = Script::on(data_volume(name), pace);
    script.life.allow_writes();

    script
}

/// Shortens a file to an end inside a block, and grows it again in each way.
/// The shortening is durable then, or it is in the same transaction.
fn edges(name: &str) -> Trace {
    let mut script = script(name, (Pace::Mixed, 200));
    let block = script.life.layout().block;
    let id = script.life.planted("both0");
    let cut = block + 700;
    for earlier in [false, true] {
        for end in [End::Inside, End::Exactly, End::OneBehind, End::Far] {
            for growth in [Growth::Data, Growth::Zeros] {
                script.write(id, (0, 3 * block + 9));
                script.life.sync(SyncScope::All).unwrap();
                script.life.shorten_to(id, cut as u64).unwrap();
                if earlier {
                    script.life.sync(SyncScope::All).unwrap();
                }
                let last = match end {
                    End::Inside => 2 * block - 100,
                    End::Exactly => 2 * block,
                    End::OneBehind => 2 * block + 1,
                    End::Far => 6 * block + 3,
                };
                match growth {
                    // Far behind, the block of the old end gets only zeros.
                    Growth::Data if end == End::Far => {
                        script.life.write_all(id, (last as u64 - 9, 9))
                    }
                    Growth::Data => script
                        .life
                        .write_all(id, (cut as u64 - 50, last - cut + 50)),
                    Growth::Zeros => script.life.grow(id, last as u64),
                }
                .unwrap();
                script.life.read_around(id, (cut as u64, 1)).unwrap();
                // Now also a part of the block again, in its place.
                script
                    .life
                    .write_all(id, (block as u64 + 100, 200))
                    .unwrap();
                script.life.sync(SyncScope::Data).unwrap();
                script.life.read_around(id, (cut as u64, 1)).unwrap();
            }
        }
    }

    // A second file that ends between two blocks does not end the wait of the
    // first one.
    let other = script.life.planted("flat");
    for id in [id, other] {
        script.life.shorten(id, 1).unwrap();
        script.write(id, (0, 2 * block));
    }
    script.life.sync(SyncScope::All).unwrap();
    script.life.shorten_to(id, block as u64 + 100).unwrap();
    script.life.shorten(other, 1).unwrap();
    script.life.write_all(id, (block as u64 + 300, 50)).unwrap();
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Files with one written block right behind their end, which lies between two
/// blocks. `e2fsck` accepts them. The number is that of the block.
const HIDDEN: [(&str, usize); 10] = [
    ("share1", 0),
    ("share2", 0),
    ("share3", 0),
    ("share4", 0),
    ("flat", 5),
    ("cut0", 5),
    ("both0", 5),
    ("twice", 5),
    ("tail", 5),
    ("long0", 14),
];

/// The volume with these files, and old bytes in the blocks behind their ends.
pub(super) fn hidden_volume(name: &str) -> Image {
    let mut image = data_volume(name);
    let layout = Layout::read(&image);
    let places = walk(&image).unwrap().places;
    for (name, blocks) in HIDDEN {
        let number = number_of(&image, &format!("lost+found/{name}"));
        let place = places[&(number, blocks)];
        image.edit(span(place * layout.block, layout.block), |bytes| {
            bytes.fill(0xa5);
        });
        change_record(&mut image, number, |record| {
            put32(record, 4, u32::try_from(blocks * layout.block).unwrap());
        });
    }

    image.flatten()
}

/// Makes these files longer in each way, and shortens and removes one.
fn hidden(name: &str) -> Trace {
    let mut script = Script::on(hidden_volume(name), (Pace::Mixed, 212));
    script.life.allow_writes();
    let block = script.life.layout().block;
    let end = |name: &str| {
        let (_, blocks) = HIDDEN.iter().find(|(file, _)| *file == name).unwrap();
        blocks * block
    };

    // Into the block, and far behind it.
    for (name, more) in [("share1", 100), ("flat", 3 * block + 9)] {
        let id = script.life.planted(name);
        let size = (end(name) + more) as u64;
        script.life.grow(id, size).unwrap();
        script.life.read_around(id, (size, 1)).unwrap();
        script.pause();
    }
    for (name, start, length) in [
        // Behind the block, in a hole and next to it.
        ("share3", 20 * block + 7, 50),
        ("share4", block, block),
        // From its middle, from its start, and from the block in front of it.
        ("share2", 100, 50),
        ("cut0", 5 * block, 10),
        ("long0", 13 * block + 100, block),
        // Into the hole in front of it, up to the end and over it.
        ("twice", 3 * block, block),
        ("tail", 3 * block + 5, 3 * block),
    ] {
        script.write(script.life.planted(name), (start, length));
        script.life.sync(SyncScope::Data).unwrap();
    }
    script.remount();
    // Both blocks go: the one behind the old end, and those behind the new one.
    let id = script.life.planted("both0");
    script.shorten_to(id, block + 9);
    while script.life.go_on(id).unwrap() == Progress::More {}
    script.life.grow(id, 6 * block as u64).unwrap();
    script.life.read_bytes(id, (0, 7 * block)).unwrap();
    script.pause();
    let id = script.unlink("share3", Usage::Unused);
    script.release(id);
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Each way in which a file can grow over a block behind its end, and whether the
/// writer has to look for that block. A write that starts in it finds it anyway.
#[test]
fn each_way_to_grow_hides_the_block_behind_the_end() {
    type Way = fn(&mut Life, InodeId, u64) -> Result<(), WriteError>;
    let ways: [(Way, bool); 6] = [
        (|life, id, end| life.grow(id, end + 100), true),
        (|life, id, end| life.grow(id, end + 100_000), true),
        (|life, id, end| life.write_all(id, (end + 100_000, 9)), true),
        (|life, id, end| life.write_all(id, (end + 100, 9)), false),
        (|life, id, end| life.write_all(id, (end, 9)), false),
        (|life, id, end| life.write_all(id, (end - 50, 100)), false),
    ];
    for name in ["list-1k", "file-4k"] {
        let image = hidden_volume(name);
        let shows = |way: Way| {
            let mut life = Life::new(image.clone(), 213);
            life.open().unwrap();
            let id = life.planted("long0");
            let end = life.tree().nodes[&id.number.0].size;
            way(&mut life, id, end).unwrap();
            let file = life.handle(id);
            let mut bytes = vec![0; 2 * life.layout().block];
            let at = ReadFrom { file, offset: end };
            let count = life.volume.as_mut().unwrap().read(at, &mut bytes).unwrap();
            bytes[..count].windows(20).any(|bytes| bytes == [0xa5; 20])
        };
        for (index, (way, looks)) in ways.into_iter().enumerate() {
            assert!(!shows(way), "way {index}");
            let forgotten = with(Mistake::KeepBlockAtEnd, || shows(way));
            assert_eq!(forgotten, looks, "way {index}");
        }
    }
}

/// Other tools accept a block behind the end only in a tree without nodes.
#[test]
fn a_new_extent_in_front_of_the_end_frees_the_block_behind_it() {
    for name in ["list-1k", "file-4k"] {
        let image = hidden_volume(name);
        let written = |file: &str, logical: usize| {
            let mut life = Life::new(image.clone(), 214);
            life.open().unwrap();
            let id = life.planted(file);
            let span = ((logical * life.layout().block) as u64, 9);
            let first = life.write(id, span).unwrap();
            life.write_all(id, span).unwrap();
            life.unmount().unwrap();

            (first, walk(&life.drive.image()))
        };
        // Into a hole and into an unwritten extent. Both trees get a node.
        for (file, logical) in [("flat", 3), ("long0", 7)] {
            let (first, walked) = written(file, logical);
            assert_eq!(first, WriteStep::More, "{file}");
            walked.unwrap();
            let kept = with(Mistake::KeepBlockForNode, || written(file, logical));
            assert_eq!(kept.0, WriteStep::Written(9), "{file}");
            let error = kept.1.err().unwrap();
            assert!(error.contains("behind its end"), "{file}: {error}");
        }
        // A write in place needs no extent.
        let (first, walked) = written("long0", 13);
        assert_eq!(first, WriteStep::Written(9));
        let number = number_of(&image, "lost+found/long0");
        assert!(walked.unwrap().places.contains_key(&(number, 14)));
    }
}

/// The last block behind the end takes the entry of the shortening with it.
#[test]
fn a_write_that_ends_a_shortening_removes_its_entry() {
    for name in ["list-1k", "file-4k"] {
        let mut life = Life::new(data_volume(name).flatten(), 215);
        life.open().unwrap();
        let id = life.planted("twice");
        life.shorten(id, 5).unwrap();
        let orphans = |life: &Life| life.volume.as_ref().unwrap().waiting().orphans;
        assert_eq!(orphans(&life), 1);

        let span = ((3 * life.layout().block) as u64, 9);
        assert_eq!(life.write(id, span), Ok(WriteStep::More));
        assert_eq!(orphans(&life), 0);
        assert_eq!(life.write(id, span), Ok(WriteStep::Written(9)));
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }
}

/// Gives the file `empty` a block and a half, and an extent of up to four
/// unwritten blocks that begins behind this end.
fn plant_reserved(image: &mut Image) {
    let free = free_blocks(image);
    let (start, length) = (1..=4)
        .rev()
        .find_map(|length| {
            let run = free
                .windows(length)
                .find(|blocks| blocks[length - 1] == blocks[0] + length - 1)?;
            Some((run[0], length))
        })
        .unwrap();
    let mut single = free
        .iter()
        .filter(|&&block| !(start..start + length).contains(&block));
    let mut run = |logical| Extent {
        logical,
        physical: *single.next().unwrap(),
        length: 1,
        unwritten: false,
    };
    let runs = [
        run(0),
        run(1),
        Extent {
            logical: 2,
            physical: start,
            length,
            unwritten: true,
        },
    ];
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 4,
        fanout: 1,
        depth: 0,
        free: &[],
    };
    let number = number_of(image, "empty");
    plant_tree(image, number, &shape);
    let size = Layout::read(image).block * 3 / 2;
    change_record(image, number, |record| {
        put32(record, 4, u32::try_from(size).unwrap());
    });
    settle(image);
}

/// Writes in holes, in unwritten extents, over their ends, and over what is
/// there, in trees of every depth.
fn holes(name: &str) -> Trace {
    let mut image = data_volume(name);
    plant_reserved(&mut image);
    let mut script = Script::on(image.flatten(), (Pace::Mixed, 201));
    script.life.allow_writes();
    let block = script.life.layout().block as u64;

    // The blocks behind the end get bytes one by one, and then two at a time.
    let id = script.life.planted_root("empty");
    script.write_at(id, (block + 400, 50));
    script.write_at(id, (3 * block + 5, 10));
    script.life.grow(id, 5 * block + 9).unwrap();
    script.write_at(id, (5 * block + 20, 2 * script.life.layout().block));
    script.life.shorten_to(id, 4 * block + 1).unwrap();
    script.write_at(id, (6 * block, 1));

    for (name, start, length) in [
        // An unwritten extent of four blocks: its middle, its start, its end.
        ("long0", 7 * block + 9, 100),
        ("long0", 6 * block, block),
        ("long0", 8 * block, 2 * block),
        // From a written extent through a hole and an unwritten one.
        ("long1", 3 * block + 5, 8 * block),
        // The hole in front of the first extent of a leaf, and behind the last.
        ("one", 8 * block, 1),
        ("one", 30 * block + 17, 2 * block),
        ("two", block, block),
        ("two", 3 * block + 1, 5 * block),
        ("three", 33 * block, 3 * block),
        ("three", 0, 40 * block),
        ("big", (5 << 30) - 10, 20),
        ("empty", 0, 1),
        ("empty", 100 * block, 3),
        ("empty", 50 * block, 70 * block),
        ("share1", 0, 2 * block),
    ] {
        let id = script.life.planted(name);
        let length = usize::try_from(length).unwrap();
        script.write_at(id, (start, length));
    }
    script.life.unmount().unwrap();

    script.life.trace()
}

/// A sync of data after each kind of write, in a transaction of its own.
fn data_syncs(name: &str) -> Trace {
    let mut script = script(name, (Pace::Mixed, 206));
    let block = script.life.layout().block as u64;
    let id = script.life.planted("long0");
    let half = script.life.layout().block / 2;
    script.life.sync(SyncScope::All).unwrap();
    for round in 0..2 {
        // In place, in the hole, in the unwritten extent, and behind the end.
        for start in [
            block,
            (4 + round) * block,
            (6 + round) * block,
            (15 + round) * block,
            15 * block,
        ] {
            script.life.write_all(id, (start + 3, half)).unwrap();
            // A later change of times alone needs no commit.
            script.life.change(id, NOTHING).unwrap();
            script.life.sync(SyncScope::Data).unwrap();
        }
        let size = script.life.tree().nodes[&id.number.0].size;
        script.life.grow(id, size + 1).unwrap();
        script.life.sync(SyncScope::Data).unwrap();
        script.life.write_all(id, (0, half)).unwrap();
        script.life.sync(SyncScope::All).unwrap();
    }
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Empties files and writes them again, so that freed blocks are wanted soon.
fn rewriting(name: &str) -> Trace {
    let mut script = script(name, (Pace::Mixed, 202));
    let block = script.life.layout().block;
    for round in 0..6 {
        for name in ["flat", "cut1", "two"] {
            let id = script.life.planted(name);
            let size = usize::try_from(script.life.tree().nodes[&id.number.0].size).unwrap();
            if size > 0 {
                script.life.shorten(id, 0).unwrap();
            }
            // The write finishes the shortening itself.
            let length = (9 + round) * block + 40 * round;
            script.write(id, (0, length));
        }
        if round == 3 {
            script.remount();
        }
    }
    // An open file takes data also when its last name is gone.
    let id = script.unlink("cut2", Usage::InUse);
    script
        .life
        .write_all(id, (20 * block as u64 + 1, 3 * block))
        .unwrap();
    script.pause();
    script.life.write_all(id, (0, 2 * block)).unwrap();
    script.pause();
    script.release(id);
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Fills groups whose bitmaps were never written. Each holds the bitmaps and the
/// inode table of another one.
fn groups(name: &str) -> Trace {
    let mut script = Script::on(fresh_volume(name), (Pace::Mixed, 204));
    script.life.allow_writes();
    let block = script.life.layout().block;
    let mut files = Vec::new();
    for (index, group) in [9, 12, 9, 15].into_iter().enumerate() {
        let id = script
            .life
            .create_near(&format!("new{index}"), (group, NewNode::File))
            .unwrap();
        assert_eq!(
            (id.number.0 - 1) / script.life.layout().inodes_per_group,
            group
        );
        script.pause();
        script.write(id, (index * block + 5, 3 * block));
        files.push(id);
    }
    for index in 0..3 {
        script
            .life
            .create_near(&format!("dir{index}"), (7, NewNode::Directory))
            .unwrap();
        script.pause();
    }
    // From one group without a bitmap to the next one.
    let id = files[1];
    let rest = script.life.volume.as_ref().unwrap().space.usable(12) as usize;
    let mut offset = 64 * block;
    while offset < (64 + rest + 9) * block {
        script.write(id, (offset, 40 * block));
        offset += 40 * block;
    }
    let id = script.unlink_new("new0", files[0]);
    script.release(id);
    let id = script
        .life
        .create_near("again", (9, NewNode::File))
        .unwrap();
    script.write(id, (0, 2 * block));
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Uses every group for which `mke2fs` wrote no bitmap.
fn first_use(name: &str) -> Trace {
    let mut start = volume(name);
    if name == "list-4k" {
        // More than the 32 bytes of the inodes that are there.
        change_superblock(&mut start, |sb| put16(sb, 0x15e, 40));
    }
    let start = start.flatten();
    let mut script = Script::on(start.clone(), (Pace::Mixed, 209));
    script.life.allow_writes();
    let layout = script.life.layout().clone();
    let block = layout.block;
    let flags = |image: &Image, group| le16(&layout.descriptor(image, group), 0x12) & NO_BITMAPS;
    let fresh: Vec<_> = (0..layout.groups)
        .filter(|&group| flags(&start, group) != 0)
        .collect();
    assert!(fresh.len() >= 4);
    for (index, &group) in fresh.iter().enumerate() {
        let near = u32::try_from(group).unwrap();
        let id = script
            .life
            .create_near(&format!("new{index}"), (near, NewNode::File))
            .unwrap();
        script.pause();
        script.write(id, (index * block + 5, 3 * block));
        // The next group gets it, and its first block comes from there too.
        script
            .life
            .create_near(&format!("dir{index}"), (near, NewNode::Directory))
            .unwrap();
        script.pause();
    }
    script.life.unmount().unwrap();
    let end = script.life.drive.image();
    for group in fresh {
        let free = |image: &Image| split16(&layout.descriptor(image, group), 0x0c, 0x2c);
        let taken = free(&end) != free(&start);
        // A group without a free block keeps its flags.
        assert!(!taken || flags(&end, group) & 2 == 0, "group {group}");
        assert_eq!(flags(&end, group) & 1, 0, "group {group}");
    }

    script.life.trace()
}

/// Leaves at most this many pairs of free blocks, all over the volume. The file
/// `fragmented` has the others, behind a hole of one block.
pub(super) fn fill(image: &mut Image, most_pairs: usize) {
    let blocks = free_blocks(image);
    let pairs = most_pairs.min(blocks.len() / 4);
    let stride = blocks.len() / pairs;
    let keep: Vec<_> = (0..2 * pairs)
        .map(|index| blocks[index / 2 * stride + index % 2])
        .collect();
    plant_filler(image, &keep);
}

/// The calls on a disk without space, and what each finds.
fn full(name: &str) -> Trace {
    let mut image = data_volume(name);
    fill(&mut image, 12);
    let mut script = Script::on(image.flatten(), (Pace::Mixed, 205));
    script.life.allow_writes();
    let block = script.life.layout().block;
    let filler = script.life.planted_root("fragmented");
    let id = script.life.planted_root("empty");
    let free = |script: &Script| script.life.volume.as_ref().unwrap().stats().free_blocks;

    // In front of all extents, so that the key above the leaf changes.
    script.write(filler, (0, 5));

    // Each call takes what is left, down to the reserve.
    let mut offset = 0;
    let refused = loop {
        match script.life.write(id, (offset, 9 * block)) {
            Ok(WriteStep::Written(count)) => offset += count as u64,
            other => break other,
        }
        script.pause();
    };
    assert_eq!(refused, Err(WriteError::NoSpace));
    assert_eq!(free(&script), u64::from(RESERVE));
    // What is there can change, and a file can grow by a hole.
    script.write(id, (100, 2 * block));
    script.life.grow(id, offset + 40 * block as u64).unwrap();
    script.write(filler, (3 * block + 1, block));

    // The service lets some callers use the reserve.
    loop {
        let end = script.life.tree().nodes[&id.number.0].size;
        match script.life.write_to_the_last(id, (end, 3 * block)) {
            Ok(_) => script.pause(),
            Err(error) => {
                assert_eq!(error, WriteError::NoSpace);
                break;
            }
        }
    }
    assert_eq!(free(&script), 0);
    script.write(filler, (block, 5));
    script.life.grow(id, 90 << 20).unwrap();
    script.write(id, (0, 3 * block));

    // A commit releases the bytes of a file, and a checkpoint its nodes.
    for (name, blocks) in [("flat", 4), ("one", 0), ("two", 0), ("dir", 0)] {
        let other = script.life.planted(name);
        if name == "dir" {
            script.life.unlink(name, Usage::Unused).unwrap();
            while script.life.release(other).unwrap() == Progress::More {}
        } else {
            script.life.shorten(other, blocks).unwrap();
            while script.life.go_on(other).unwrap() == Progress::More {}
        }
        let before = free(&script);
        assert!(before > 0);
        let mut end = script.life.tree().nodes[&id.number.0].size;
        while let Ok(step) = script.life.write_to_the_last(id, (end, block)) {
            assert_eq!(step, WriteStep::Written(block));
            end += block as u64;
        }
        // The last one can be too few for a block and a new node.
        assert!(free(&script) <= 1, "{name}: {before}");
        script.life.read_around(id, (end, 1)).unwrap();
        script.pause();
    }
    script.life.unmount().unwrap();

    script.life.trace()
}

impl Script {
    /// Removes a file that this trace made.
    fn unlink_new(&mut self, name: &str, id: InodeId) -> InodeId {
        let at = (self.life.lost_found(), name.as_bytes());
        assert_eq!(self.life.remove(at, Usage::InUse), Ok(Some(id)));
        self.pause();

        id
    }

    fn write(&mut self, id: InodeId, (offset, length): (usize, usize)) {
        self.write_at(id, (offset as u64, length));
    }

    /// Writes all bytes, with a pause after each call, and reads them back
    /// before and after a sync.
    fn write_at(&mut self, id: InodeId, (offset, length): (u64, usize)) {
        let mut done = 0;
        while done < length {
            let rest = (offset + done as u64, length - done);
            if let WriteStep::Written(count) = self.life.write(id, rest).unwrap() {
                done += count;
                self.life.read_around(id, (rest.0, count)).unwrap();
            }
            self.pause();
        }
        self.life.read_around(id, (offset, length)).unwrap();
    }
}

/// A file with the largest size that `e2fsck` accepts.
fn largest(name: &str) -> Trace {
    let mut script = script(name, (Pace::Mixed, 208));
    let id = script.life.planted("empty");
    let end = ((1_u64 << 32) - 1) * script.life.layout().block as u64;
    script.write_at(id, (end - 1500, 1500));
    script.write_at(id, (0, 100));
    script.life.shorten_to(id, 50).unwrap();
    script.pause();
    // The new size waits for the end of the shortening.
    script.life.grow(id, end).unwrap();
    script.pause();
    script.life.read_bytes(id, (end - 3000, 5000)).unwrap();
    script.life.unmount().unwrap();

    script.life.trace()
}

/// The flags of a group whose bitmaps were never written.
const NO_BITMAPS: u16 = 3;

/// The traces for other tools, each on volumes with both forms of orphans.
pub(super) const WRITES: [(&str, Traced, &[&str]); 8] = [
    ("edges", edges, &["list-4k", "file-1k"]),
    ("holes", holes, &["list-1k", "file-4k"]),
    ("data-syncs", data_syncs, &["list-4k"]),
    ("rewriting", rewriting, &["list-4k", "file-1k"]),
    ("first-use", first_use, &["list-4k", "file-1k"]),
    ("full", full, &["list-1k", "file-4k"]),
    ("largest", largest, &["list-1k", "file-4k"]),
    ("hidden", hidden, &["list-4k", "file-1k"]),
];

fn check(trace: &Trace, (depth, plan): (Depth, Plan)) -> Result<Counts, String> {
    audit(trace)?;

    Checker::new(trace, depth).all(plan)
}

/// The traces for the planted mistakes.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Edges,
    Holes,
    DataSyncs,
    Rewriting,
    Full,
    Groups,
    Hidden,
}

/// One trace, and every required cut of it.
pub(super) fn part(part: Part) -> Result<(), String> {
    let trace = match part {
        Part::Edges => edges("list-1k"),
        Part::Holes => holes("file-1k"),
        Part::DataSyncs => data_syncs("list-4k"),
        Part::Rewriting => rewriting("file-4k"),
        Part::Full => full("list-1k"),
        Part::Groups => groups("list-4k"),
        Part::Hidden => hidden("list-1k"),
    };

    check(&trace, (Depth::Flat, Plan::full(20, 211))).map(drop)
}

fn every_cut_is_legal(what: &str, name: &str, traced: impl FnOnce(&str) -> Trace) {
    let trace = traced(name);
    let counts = check(&trace, (Depth::Sample, Plan::full(60, 210)))
        .unwrap_or_else(|error| panic!("{what} on {name}: {error}"));
    let Cost { credits, visits } = trace.cost;
    eprintln!(
        "{what} on {name}: {} states, {} events, {credits} credits, {visits} visits, {counts:?}",
        trace.states.len(),
        trace.events.len()
    );
    assert!(credits <= WRITE_CREDITS && visits <= WRITE_VISITS);
}

fn on_all_volumes(what: &str, traced: fn(&str) -> Trace) {
    thread::scope(|scope| {
        for (name, _) in VOLUMES {
            scope.spawn(move || every_cut_is_legal(what, name, traced));
        }
    });
}

#[test]
fn a_file_grows_from_an_end_inside_a_block() {
    on_all_volumes("edges", edges);
}

#[test]
fn a_block_behind_the_end_becomes_zeros() {
    on_all_volumes("hidden", hidden);
}

#[test]
fn holes_and_unwritten_extents_are_filled() {
    on_all_volumes("holes", holes);
}

#[test]
fn files_are_emptied_and_written_again() {
    on_all_volumes("rewriting", rewriting);
}

#[test]
fn groups_without_bitmaps_are_filled() {
    on_all_volumes("groups", groups);
}

#[test]
fn new_groups_of_mke2fs_are_used() {
    on_all_volumes("first use", first_use);
}

#[test]
fn a_full_disk_is_used_to_its_last_block() {
    on_all_volumes("full", full);
}

#[test]
fn the_largest_file_can_be_cut() {
    on_all_volumes("largest", largest);
}

#[test]
fn a_sync_of_data_is_enough_to_read_the_data() {
    on_all_volumes("data syncs", data_syncs);
}
