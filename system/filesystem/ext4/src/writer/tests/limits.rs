//! What one write can cost at most, and what stops it before it changes
//! anything.

use alloc::vec::Vec;

use super::super::insert::joins;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Handle, Progress, SyncScope, VolumeStats, Waiting};
use super::super::write::{ReadFrom, Reserve, SetSize, WriteAt, WriteStep};
use super::super::{Cause, WriteError};
use super::bytes::{Rng, put16, put32};
use super::disk::{Fault, Image, Requests};
use super::files::{
    Extent, HOLE, Shape, change_record, free_blocks, number_of, plant_filler, plant_full_path,
    plant_tree, settle, wide_volume,
};
use super::life::{Cost, Life, NOTHING};
use super::std::eprintln;
use super::walk::{Layout, walk};
use super::writes::{WRITE_CREDITS, WRITE_VISITS, data_volume};
use crate::extent::ExtentRun;
use crate::{Corruption, InodeId, Timestamp};

/// A piece in the leaf at the end of the full path.
const WRITTEN: Extent = Extent {
    logical: 0,
    physical: 0,
    length: 1,
    unwritten: false,
};
const UNWRITTEN: Extent = Extent {
    length: 3,
    unwritten: true,
    ..WRITTEN
};

/// The file `empty` on a volume with 64 groups, with a full node on each level.
/// Only one block is free in each of a few groups that lie far apart.
fn full_path(depth: u16, piece: Extent) -> (Image, usize) {
    let mut image = wide_volume("file-1k", 64);
    let number = number_of(&image, "empty");
    let leaf = plant_full_path(&mut image, number, (depth, piece));
    settle(&mut image);
    let layout = Layout::read(&image);
    // The descriptors of the first six lie in four blocks.
    let groups = [9, 11, 20, 37, 39, 50, 52, 60];
    let free = free_blocks(&image);
    let keep: Vec<_> = groups
        .iter()
        .map(|group| {
            let start = layout.first + group * layout.per_group;
            let mut own = free.iter().copied();
            own.rfind(|block| (start..start + layout.per_group).contains(block))
                .unwrap()
        })
        .collect();
    plant_filler(&mut image, &keep);

    (image.flatten(), leaf)
}

/// Writes one block into the middle of the full leaf.
fn dearest_write(depth: u16, piece: Extent) -> (Life, Result<WriteStep, WriteError>) {
    let (image, leaf) = full_path(depth, piece);
    let mut life = Life::new(image, 301);
    life.open().unwrap();
    let block = life.layout().block;
    // The hole behind the tenth piece, or the middle of that piece.
    let hole = usize::from(!piece.unwritten);
    let at = leaf + 9 * (piece.length + HOLE) + piece.length / 2 + hole;
    let id = life.planted_root("empty");
    let done = life.write_to_the_last(id, ((at * block) as u64, block / 2));

    (life, done)
}

#[test]
fn the_dearest_writes_stay_within_their_credits_and_visits() {
    let mut most = Cost::default();
    for depth in 0..=4 {
        for piece in [WRITTEN, UNWRITTEN] {
            let (mut life, done) = dearest_write(depth, piece);
            assert_eq!(done, Ok(WriteStep::Written(life.layout().block / 2)));
            let cost = life.cost;
            eprintln!("depth {depth}, unwritten {}: {cost:?}", piece.unwritten);
            most.credits = most.credits.max(cost.credits);
            most.visits = most.visits.max(cost.visits);
            life.unmount().unwrap();
            let walked = walk(&life.drive.image()).unwrap();
            assert!(walked.tree == *life.tree());
        }
    }
    // Five old nodes with the root, five new ones, the bitmaps of six groups,
    // four blocks of descriptors, the inode's block, and the superblock.
    assert!(most.credits >= 21, "{most:?}");
    assert!(most.credits <= WRITE_CREDITS && most.visits <= WRITE_VISITS);
}

/// All that a refused call must leave as it was, but for its reads.
pub(super) fn state(life: &Life) -> (Waiting, VolumeStats, Requests) {
    let volume = life.volume.as_ref().unwrap();
    let requests = Requests {
        reads: 0,
        ..life.drive.requests()
    };

    (volume.waiting(), volume.stats(), requests)
}

/// Asks for a write and a new size, and compares what each says.
fn refused(
    life: &mut Life,
    (file, offset): (Handle, u64),
    (now, expected): (Timestamp, WriteError),
) {
    let before = state(life);
    let volume = life.volume.as_mut().unwrap();
    let at = WriteAt {
        file,
        offset,
        data: b"new",
        reserve: Reserve::Use,
        now,
    };
    let change = SetSize {
        file,
        size: offset.saturating_add(3),
        now,
    };
    assert_eq!(volume.write(at), Err(expected));
    assert_eq!(volume.set_size(change), Err(expected));
    assert_eq!(state(life), before, "{expected:?}");
}

#[test]
fn a_refused_call_changes_nothing() {
    let mut image = data_volume("list-1k");
    let protected = number_of(&image, "lost+found/flat");
    change_record(&mut image, protected, |record| record[0x20] |= 0x10);
    let mut life = Life::new(image, 302);
    life.open().unwrap();
    let now = life.now();
    // Something waits in the transaction already.
    life.change(life.planted("two"), NOTHING).unwrap();

    for name in ["dir", "link", "inline", "pipe"] {
        let file = life.handle(life.planted(name));
        refused(&mut life, (file, 0), (now, WriteError::NotFile));
        let read = life
            .volume
            .as_mut()
            .unwrap()
            .read(ReadFrom { file, offset: 0 }, &mut [0; 3]);
        assert_eq!(read, Err(WriteError::NotFile));
    }
    let file = life.handle(life.planted("flat"));
    refused(&mut life, (file, 0), (now, WriteError::Protected));

    let file = life.handle(life.planted("one"));
    let largest = (1 << 42) - 1024;
    for offset in [largest, u64::MAX - 1] {
        refused(&mut life, (file, offset), (now, WriteError::FileTooLarge));
    }
    let late = Timestamp {
        seconds: 1 << 40,
        nanoseconds: 0,
    };
    refused(&mut life, (file, 0), (late, WriteError::InvalidTime));
    let other = Handle {
        mount: file.mount + 1,
        ..file
    };
    refused(&mut life, (other, 0), (now, WriteError::WrongVolume));

    let before = state(&life);
    let volume = life.volume.as_mut().unwrap();
    let nothing = WriteAt {
        file,
        offset: u64::MAX,
        data: &[],
        reserve: Reserve::Keep,
        now,
    };
    assert_eq!(volume.write(nothing), Ok(WriteStep::Written(0)));
    let size = volume.inode(file).unwrap().metadata.size;
    let same = SetSize { file, size, now };
    assert_eq!(volume.set_size(same), Ok(Progress::Done));
    assert_eq!(state(&life), before);

    let id = life.unlink("one", Usage::Unused).unwrap();
    while life.release(id).unwrap() == Progress::More {}
    refused(&mut life, (file, 0), (now, WriteError::Stale));

    let volume = life.volume.as_mut().unwrap();
    volume.reader.device.io.freeze(Cause::Device);
    let file = life.handle(life.planted("two"));
    let frozen = WriteError::ReadOnly(Cause::Device);
    refused(&mut life, (file, 0), (now, frozen));
}

#[test]
fn the_last_block_of_the_largest_file_can_be_written() {
    let mut life = Life::new(data_volume("list-1k"), 303);
    life.open().unwrap();
    let id = life.planted("empty");
    let largest = (1_u64 << 42) - 1024;
    // The rest of the bytes does not fit.
    let step = life.write(id, (largest - 1500, 3000));
    assert_eq!(step, Ok(WriteStep::Written(1500)));
    assert_eq!(life.tree().nodes[&id.number.0].size, largest);
    life.read_bytes(id, (largest - 3000, 5000)).unwrap();
    life.shorten_to(id, 0).unwrap();
    while life.go_on(id).unwrap() == Progress::More {}
    life.grow(id, largest).unwrap();
    life.read_bytes(id, (largest - 3000, 5000)).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// The tree has its largest depth and four full nodes on each way down, so
/// there is no place for an entry. Other parts of the file still take data.
#[test]
fn a_tree_without_room_refuses_an_extent() {
    for piece in [WRITTEN, UNWRITTEN] {
        let (mut life, done) = dearest_write(5, piece);
        assert_eq!(done, Err(WriteError::NoSpace));
        let (waiting, _, requests) = state(&life);
        assert_eq!((waiting.changes, waiting.frozen), (0, None));
        let mut mounted = life.again();
        mounted.open().unwrap();
        assert_eq!(state(&mounted).2, requests);
        let id = life.planted_root("empty");
        life.write_all(id, (0, 5)).unwrap();
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }
}

/// A single failed read costs nothing: no write came before it.
#[test]
fn a_failed_read_leaves_the_file_as_it_was() {
    type Call = fn(&mut Life) -> Result<(), WriteError>;
    let calls: [Call; 6] = [
        // Both ends of what is there lie inside a block.
        |life| {
            let id = life.planted("long0");
            life.write(id, (100, 2 * life.layout().block)).map(drop)
        },
        // Into the unwritten extent, whose blocks were never read.
        |life| {
            let id = life.planted("long0");
            let start = 7 * life.layout().block + 10;
            life.write(id, (start as u64, 100)).map(drop)
        },
        // Behind the end, which lies inside a block.
        |life| {
            let id = life.planted("long1");
            let start = 40 * life.layout().block + 10;
            life.write(id, (start as u64, 100)).map(drop)
        },
        |life| {
            let id = life.planted("long1");
            life.grow(id, 1 << 20)
        },
        // From inside a block to behind the end, which lies in the next one.
        |life| {
            let id = life.planted("long1");
            let block = life.layout().block;
            let start = 10 * block + 100;
            life.write(id, (start as u64, block + 600)).map(drop)
        },
        |life| {
            let id = life.planted("two");
            life.write(id, (life.layout().block as u64, 100)).map(drop)
        },
    ];
    let mut failed = 0;
    for call in calls {
        for request in 0.. {
            let mut life = Life::new(data_volume("list-1k"), 304);
            life.open().unwrap();
            let end = (11 * life.layout().block + 300) as u64;
            life.shorten_to(life.planted("long1"), end).unwrap();
            while life.go_on(life.planted("long1")).unwrap() == Progress::More {}
            life.sync(SyncScope::All).unwrap();
            let before = state(&life);
            life.drive.plan(life.drive.total() + request, Fault::Fails);
            let done = call(&mut life);
            if !life.drive.faulted() {
                done.unwrap();
                break;
            }
            assert_eq!(done, Err(WriteError::Device));
            if life.volume.as_ref().unwrap().waiting().frozen.is_some() {
                // A write failed, and none of the reads.
                assert!(state(&life).2.writes > before.2.writes);
                continue;
            }
            failed += 1;
            assert_eq!(state(&life), before, "request {request}");
            for name in ["long0", "long1", "two"] {
                let id = life.planted(name);
                life.read_bytes(id, (0, 45 * life.layout().block)).unwrap();
            }
            call(&mut life).unwrap();
            life.unmount().unwrap();
            assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
        }
    }
    assert!(failed >= 15, "{failed}");
}

/// A write on a full disk empties the log to get the blocks of a removed tree.
/// That can use up the log.
#[test]
fn a_log_that_wears_out_in_a_write_stops_it() {
    let mut image = data_volume("list-1k");
    plant_filler(&mut image, &[]);
    let mut life = Life::new(image.flatten(), 305);
    life.open().unwrap();
    let volume = life.volume.as_mut().unwrap();
    volume.log.set_counter(u32::MAX - 3);
    volume.checkpoint().unwrap();

    let id = life.planted("two");
    life.shorten_to(id, 0).unwrap();
    while life.go_on(id).unwrap() == Progress::More {}
    let block = life.layout().block;
    let mut end = 0;
    let error = loop {
        match life.write_to_the_last(id, (end, block)) {
            Ok(_) => end += block as u64,
            Err(error) => break error,
        }
    };
    assert_eq!(error, WriteError::RemountNeeded);
    assert!(end > 0);
    let volume = life.volume.as_ref().unwrap();
    let waiting = volume.waiting();
    assert_eq!((waiting.changes, waiting.frozen), (0, None));
    life.unmount().unwrap();
    life.open().unwrap();
    life.write_to_the_last(id, (end, block)).unwrap();
    life.read_bytes(id, (0, 40 * block)).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

#[test]
fn the_reserve_is_in_the_numbers_of_the_volume() {
    let mut life = Life::new(data_volume("list-1k"), 306);
    life.open().unwrap();
    let stats = |life: &Life| life.volume.as_ref().unwrap().stats();
    let before = stats(&life);
    assert_eq!(before.reserved_blocks, 5);
    let block = life.layout().block;
    life.write_all(life.planted("empty"), (0, 3 * block))
        .unwrap();
    let after = stats(&life);
    let expected = VolumeStats {
        free_blocks: before.free_blocks - 3,
        ..before
    };
    assert_eq!(after, expected);
    // The free blocks of the numbers are those of the bitmaps.
    life.unmount().unwrap();
    let free: Vec<_> = free_blocks(&life.drive.image());
    assert_eq!(after.free_blocks, free.len() as u64);
}

/// Fills the leaf and the root of `lost+found/empty`, so that an extent needs two
/// new nodes, and leaves this many free blocks and two behind a commit.
fn two_nodes(free: usize, piece: Extent) -> (Life, u64) {
    let mut image = data_volume("list-1k");
    let number = number_of(&image, "empty");
    let leaf = plant_full_path(&mut image, number, (1, piece));
    settle(&mut image);
    let all = free_blocks(&image);
    // All in a row, so that one call could take them.
    let run = all
        .windows(free.max(1))
        .find(|run| run[run.len() - 1] == run[0] + run.len() - 1)
        .unwrap();
    plant_filler(&mut image, &run[..free]);
    let mut life = Life::new(image.flatten(), 307);
    life.open().unwrap();
    assert_eq!(
        life.volume.as_ref().unwrap().stats().free_blocks,
        free as u64
    );
    let block = life.layout().block;

    (
        life,
        ((leaf + 9 * (piece.length + HOLE) + 1) * block) as u64,
    )
}

/// The new nodes count too, and a call takes fewer blocks to leave the reserve.
#[test]
fn new_nodes_leave_the_reserve() {
    const RESERVE: usize = 5;
    for free in [2, RESERVE, RESERVE + 1, RESERVE + 2, RESERVE + 3] {
        let (mut life, hole) = two_nodes(free, WRITTEN);
        let id = life.planted_root("empty");
        let before = state(&life);
        let done = life.write(id, (hole, 100));
        if free == RESERVE + 3 {
            assert_eq!(done, Ok(WriteStep::Written(100)));
            let stats = life.volume.as_ref().unwrap().stats();
            assert_eq!(stats.free_blocks, RESERVE as u64);
        } else {
            assert_eq!(done, Err(WriteError::NoSpace), "{free}");
            assert_eq!(state(&life), before);
            life.write_all(id, (0, 5)).unwrap();
        }
        life.unmount().unwrap();
        assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
    }

    // Two of the three blocks of the hole.
    let (mut life, hole) = two_nodes(RESERVE + 4, WRITTEN);
    let id = life.planted_root("empty");
    let block = life.layout().block;
    let done = life.write(id, (hole, 3 * block));
    assert_eq!(done, Ok(WriteStep::Written(2 * block)));
    let left = life.volume.as_ref().unwrap().stats().free_blocks;
    assert_eq!(left, RESERVE as u64);

    // Behind the last extent, where the leaf has room and the hole has no end.
    let (mut life, _) = two_nodes(RESERVE + 6, WRITTEN);
    let id = life.planted_root("empty");
    let end = life.tree().nodes[&id.number.0].size;
    let block = life.layout().block;
    let done = life.write(id, (end + block as u64, 40 * block));
    assert_eq!(done, Ok(WriteStep::Written(6 * block)));
    let left = life.volume.as_ref().unwrap().stats().free_blocks;
    assert_eq!(left, RESERVE as u64);
}

/// A write behind the end splits the leaf with the old last block. The old bytes
/// in that block still become zeros.
#[test]
fn a_split_finds_the_old_last_block() {
    let (mut life, _) = two_nodes(20, WRITTEN);
    let id = life.planted_root("empty");
    let block = life.layout().block;
    // The last piece of the full leaf, behind the leaf with one piece.
    let node = life.tree().nodes[&id.number.0].clone();
    let last = node.content[(block - 16) / 12].0;
    life.shorten_to(id, (last * block + 700) as u64).unwrap();
    while life.go_on(id).unwrap() == Progress::More {}

    life.write_all(id, (((last + 3) * block) as u64, 100))
        .unwrap();
    life.read_bytes(id, ((last * block) as u64, 2 * block))
        .unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// The block of a freed leaf becomes a leaf of the same file again. The reader
/// must not see the old one, which it still has in memory.
#[test]
fn a_leaf_in_the_block_of_an_old_leaf_is_new() {
    let mut image = data_volume("list-1k");
    let number = number_of(&image, "empty");
    let block = Layout::read(&image).block;
    let room = (block - 16) / 12;
    let mut free = free_blocks(&image);
    // The lowest ones, so that the next node gets the first of them.
    let nodes = [free[1], free[0]];
    free.drain(..2);
    let long = free
        .windows(5)
        .position(|run| run[4] == run[0] + 4)
        .unwrap();
    let long: Vec<_> = free.drain(long..long + 5).collect();
    let mut runs: Vec<_> = (0..room + 1)
        .map(|index| Extent {
            logical: 2 * index,
            physical: free[2 * index],
            ..WRITTEN
        })
        .collect();
    runs[room - 1] = Extent {
        logical: 2 * (room - 1),
        physical: long[0],
        length: 5,
        unwritten: true,
    };
    runs[room].logical = 2 * room + 9;
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: room,
        fanout: 2,
        depth: 1,
        free: &nodes,
    };
    plant_tree(&mut image, number, &shape);
    settle(&mut image);

    let mut life = Life::new(image.flatten(), 314);
    life.open().unwrap();
    let id = life.planted_root("empty");
    let middle = (2 * (room - 1) + 2) * block;
    shorten_whole(&mut life, id, middle + 3 * block);
    life.sync(SyncScope::All).unwrap();
    life.volume.as_mut().unwrap().checkpoint().unwrap();
    life.write_all(id, (middle as u64, block)).unwrap();
    life.read_bytes(id, (0, middle + 3 * block)).unwrap();
    life.unmount().unwrap();
    let image = life.drive.image();
    let walked = walk(&image).unwrap();
    assert!(walked.tree == *life.tree());
    assert!(walked.metadata.contains(&nodes[1]));
}

/// A part of an unwritten extent becomes up to three extents. The root has room
/// for one more, so a node must come from the blocks that wait.
#[test]
fn a_split_extent_counts_two_new_entries() {
    let mut image = data_volume("list-1k");
    let number = number_of(&image, "empty");
    let free = free_blocks(&image);
    let long = free.windows(3).find(|run| run[2] == run[0] + 2).unwrap();
    let single: Vec<_> = free.iter().filter(|block| !long.contains(block)).collect();
    let runs = [
        Extent {
            physical: *single[0],
            ..WRITTEN
        },
        Extent {
            logical: 2,
            physical: long[0],
            ..UNWRITTEN
        },
        Extent {
            logical: 6,
            physical: *single[1],
            ..WRITTEN
        },
    ];
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 4,
        fanout: 1,
        depth: 0,
        free: &[],
    };
    plant_tree(&mut image, number, &shape);
    settle(&mut image);
    plant_filler(&mut image, &[]);

    let mut life = Life::new(image.flatten(), 315);
    life.open().unwrap();
    let block = life.layout().block as u64;
    let other = life.planted("flat");
    shorten_whole(&mut life, other, 0);
    let id = life.planted_root("empty");
    let done = life.write(id, (3 * block, 100));
    assert_eq!(done, Ok(WriteStep::Written(100)));
    life.read_bytes(id, (0, 7 * life.layout().block)).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// Random calls around the end of a file whose last leaf starts full, as do the
/// nodes above it. The test compares all bytes there after each call.
#[test]
fn random_calls_in_full_nodes_give_the_right_bytes() {
    const ROUNDS: u64 = 12;
    const CALLS: usize = 25;
    let mut splits = 0;
    for (depth, piece) in [(1, WRITTEN), (1, UNWRITTEN), (2, WRITTEN), (2, UNWRITTEN)] {
        let mut image = data_volume("list-1k");
        let number = number_of(&image, "empty");
        let leaf = plant_full_path(&mut image, number, (depth, piece));
        settle(&mut image);
        let image = image.flatten();
        for round in 0..ROUNDS {
            let mut random = Rng::new(0x5eed + round);
            let mut life = Life::new(image.clone(), 310 + round);
            life.open().unwrap();
            let id = life.planted_root("empty");
            let block = life.layout().block;
            let entries = (block - 16) / 12;
            let end = (leaf + entries * (piece.length + HOLE)) * block;
            let first = end - 12 * block;

            shorten_whole(&mut life, id, first + random.below(12 * block));
            for _ in 0..CALLS {
                let size = usize::try_from(life.tree().nodes[&id.number.0].size).unwrap();
                let nodes = tree_blocks(&mut life, id);
                match random.below(8) {
                    0 if size > first + 1 => {
                        shorten_whole(&mut life, id, first + random.below(size - first));
                    }
                    1 => life
                        .grow(id, (size + 1 + random.below(3 * block)) as u64)
                        .unwrap(),
                    _ => {
                        let offset = first + random.below(size + 4 * block - first);
                        let length = 1 + random.below(3 * block);
                        life.write_all(id, (offset as u64, length)).unwrap();
                    }
                }
                splits += usize::from(tree_blocks(&mut life, id) > nodes);
                let start = first - 4 * block;
                let size = usize::try_from(life.tree().nodes[&id.number.0].size).unwrap();
                life.read_bytes(id, (start as u64, size + block - start))
                    .unwrap();
            }
            life.unmount().unwrap();
            assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
        }
    }
    eprintln!("random calls in full nodes: {splits} splits");
    assert!(splits >= 40);
}

fn shorten_whole(life: &mut Life, id: InodeId, size: usize) {
    life.shorten_to(id, size as u64).unwrap();
    while life.go_on(id).unwrap() == Progress::More {}
}

/// The blocks of a file that hold no bytes of it.
fn tree_blocks(life: &mut Life, id: InodeId) -> u64 {
    let file = life.handle(id);
    let inode = life.volume.as_mut().unwrap().inode(file).unwrap();
    let block = life.layout().block as u64;
    let data = life.tree().nodes[&id.number.0].content.len() as u64;

    inode.blocks * 512 / block - data
}

/// An unwritten extent has its blocks, but the new nodes wait for a commit.
#[test]
fn nodes_for_an_unwritten_extent_wait_for_a_commit() {
    let (mut life, _) = two_nodes(0, UNWRITTEN);
    let id = life.planted_root("empty");
    let block = life.layout().block as u64;
    // The middle of an extent in the full leaf.
    let node = life.tree().nodes[&id.number.0].clone();
    let at = node
        .content
        .windows(3)
        .filter(|run| run[2].0 == run[0].0 + 2 && run.iter().all(|(_, sum)| sum.is_none()))
        .nth(9)
        .unwrap()[1]
        .0 as u64;
    let write = |life: &mut Life| life.write(id, (at * block, 100));
    assert_eq!(write(&mut life), Err(WriteError::NoSpace));

    let other = life.planted("flat");
    life.shorten_to(other, 0).unwrap();
    while life.go_on(other).unwrap() == Progress::More {}
    let flushes = life.drive.requests().flushes;
    assert_eq!(write(&mut life), Ok(WriteStep::Written(100)));
    assert!(life.drive.requests().flushes > flushes);
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// The record has 48 bits for the number of blocks.
#[test]
fn a_number_of_blocks_without_room_for_more_is_refused() {
    let mut image = data_volume("list-1k");
    let walked = walk(&image).unwrap();
    let number = number_of(&image, "lost+found/flat");
    change_record(&mut image, number, |record| {
        put32(record, 0x1c, u32::MAX - 1);
        put16(record, 0x74, u16::MAX);
    });
    let mut life = Life::damaged(&image, &walked, 308);
    life.open().unwrap();
    let id = life.planted("flat");
    let before = state(&life);
    let far = 20 * life.layout().block as u64;
    assert_eq!(life.write(id, (far, 9)), Err(WriteError::FileTooLarge));
    assert_eq!(state(&life), before);
    // The blocks that it has can change.
    life.write_all(id, (0, 9)).unwrap();
}

/// No volume of the tests has room for such an extent.
#[test]
fn an_extent_ends_at_its_largest_length() {
    const LARGEST: u64 = 32768;
    let run = |logical: core::ops::Range<u64>, unwritten| ExtentRun {
        physical: logical.start + 9000..logical.end + 9000,
        logical,
        unwritten,
    };
    let more = run(LARGEST - 1..LARGEST, false);
    assert!(joins(&run(0..LARGEST - 1, false), &more));
    assert!(!joins(
        &run(0..LARGEST, false),
        &run(LARGEST..LARGEST + 1, false)
    ));
    assert!(!joins(&run(0..LARGEST - 1, true), &more));
    assert!(!joins(&run(0..LARGEST - 2, false), &more));
    let elsewhere = ExtentRun {
        physical: 5..6,
        ..more
    };
    assert!(!joins(&run(0..LARGEST - 1, false), &elsewhere));
}

/// Each round commits once, inside the call that grows the file.
#[test]
fn a_log_that_wears_out_in_front_of_a_growing_file_stops_it() {
    let mut life = Life::new(data_volume("list-1k"), 310);
    life.open().unwrap();
    let volume = life.volume.as_mut().unwrap();
    volume.log.set_counter(u32::MAX - 3);
    volume.checkpoint().unwrap();
    let id = life.planted("flat");
    let mut rounds = 0;
    let error = loop {
        life.shorten_to(id, 100).unwrap();
        while life.go_on(id).unwrap() == Progress::More {}
        if let Err(error) = life.grow(id, 5000) {
            break error;
        }
        rounds += 1;
    };
    assert_eq!(error, WriteError::RemountNeeded);
    assert!(rounds > 10);
    let waiting = life.volume.as_ref().unwrap().waiting();
    assert_eq!((waiting.changes, waiting.frozen), (0, None));
    life.unmount().unwrap();
    life.open().unwrap();
    life.grow(id, 5000).unwrap();
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// Damage froze the volume, so its reads go on. Then the device loses what was
/// not flushed.
#[test]
fn a_read_that_loses_writes_gives_no_bytes() {
    let mut life = Life::new(data_volume("list-1k"), 311);
    life.open().unwrap();
    let id = life.planted("flat");
    life.write_all(id, (0, 100)).unwrap();
    let target = [b't'; 100];
    let link = life
        .create((life.root(), b"link"), NewNode::Symlink(&target))
        .unwrap();
    life.read_link(link, &target).unwrap();
    let volume = life.volume.as_mut().unwrap();
    let damage = Cause::Corrupted(Corruption::Inode(id.number.0));
    volume.reader.device.io.freeze(damage);
    life.read_bytes(id, (0, 100)).unwrap();
    life.drive.plan(life.drive.total(), Fault::SucceedsAndLoses);
    assert_eq!(life.read_bytes(id, (0, 100)), Err(WriteError::Device));
    assert_eq!(life.read_link(link, &target), Err(WriteError::Device));
    assert!(life.drive.lost());
}
