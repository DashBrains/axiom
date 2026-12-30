//! What each call accepts, and what it leaves behind when it refuses.

use alloc::vec::Vec;

use super::super::device::{Io, Persistence};
use super::super::metadata::SetMetadata;
use super::super::opening::{OpenStep, Opening};
use super::super::volume::{Scope, Sync};
use super::super::{Cause, OpenError, WriteError};
use super::bytes::{crc, le16, le32, put16, put32};
use super::directed::{append, many_files};
use super::disk::{Drive, Fault, Image, span};
use super::files::{
    Shape, change_record, change_superblock, free_blocks, number_of, plant_tree, volume,
};
use super::journal::{header, read_log};
use super::life::{Fields, Life, NOTHING, open};
use super::walk::{Layout, walk};
use crate::journal::{Planner, Planning, Refusal};
use crate::{BlockRead, Corruption, DeviceError, InodeId, InodeNumber, SuperblockField, Timestamp};

const NOW: Timestamp = Timestamp {
    seconds: 1_900_000_000,
    nanoseconds: 0,
};

const MODE: Fields = Fields {
    mode: Some(0o4711),
    ..NOTHING
};

fn opened(name: &str) -> Life {
    let mut life = Life::new(volume(name), 71);
    life.open().unwrap();

    life
}

fn id(image: &Image, name: &str) -> InodeId {
    let number = number_of(image, name);
    let record = Layout::read(image).record(image, number);

    InodeId {
        number: InodeNumber(number),
        generation: le32(&record, 0x64),
    }
}

/// A refused change leaves no trace, and the volume goes on.
fn refuses(life: &mut Life, change: (InodeId, Fields), want: WriteError) {
    let (file, fields) = change;
    let states = life.states.len();
    let waiting = life.volume.as_ref().unwrap().waiting();
    assert_eq!(life.change(file, fields), Err(want));
    assert_eq!(life.states.len(), states);
    assert_eq!(life.volume.as_ref().unwrap().waiting(), waiting);
    assert_eq!(waiting.frozen, None);
}

#[test]
fn protected_files_keep_their_metadata() {
    let mut life = opened("list-1k");
    let image = life.drive.image();
    for name in ["fixed", "append"] {
        refuses(
            &mut life,
            (id(&image, name), NOTHING),
            WriteError::Protected,
        );
    }
}

#[test]
fn an_access_list_fixes_the_mode_but_not_the_owner() {
    let mut life = opened("file-4k");
    let listed = id(&life.drive.image(), "listed");
    refuses(&mut life, (listed, MODE), WriteError::AccessList);
    let owner = Fields {
        uid: Some(70_000),
        ..NOTHING
    };
    life.change(listed, owner).unwrap();
}

#[test]
fn a_mode_has_only_permission_and_special_bits() {
    let mut life = opened("list-1k");
    let file = life.files[1];
    let fields = Fields {
        mode: Some(0o10000),
        ..NOTHING
    };
    refuses(&mut life, (file, fields), WriteError::InvalidMode);
    let all = Fields {
        mode: Some(0o7777),
        ..NOTHING
    };
    life.change(file, all).unwrap();
}

#[test]
fn times_must_fit_the_inode() {
    let mut life = opened("list-1k");
    let file = life.files[1];
    let handle = life.handle(file);
    for (seconds, nanoseconds) in [
        (-(1 << 31) - 1, 0),
        ((1 << 34) - (1 << 31), 0),
        (0, 1_000_000_000),
    ] {
        let time = Timestamp {
            seconds,
            nanoseconds,
        };
        for fields in [
            Fields {
                accessed: Some(time),
                ..NOTHING
            },
            Fields {
                modified: Some(time),
                ..NOTHING
            },
        ] {
            refuses(&mut life, (file, fields), WriteError::InvalidTime);
        }
        let mounted = life.volume.as_mut().unwrap();
        let change = SetMetadata {
            file: handle,
            mode: None,
            uid: None,
            gid: None,
            accessed: None,
            modified: None,
            now: time,
        };
        assert_eq!(mounted.set_metadata(change), Err(WriteError::InvalidTime));
        let sync = Sync {
            scope: Scope::All,
            now: time,
        };
        assert_eq!(mounted.sync(sync), Err(WriteError::InvalidTime));
        assert_eq!(mounted.waiting().frozen, None);

        let drive = Drive::new(volume("list-1k"));
        let error = open(drive.clone(), time, [0; 12]).map(drop);
        assert_eq!(error, Err(OpenError::InvalidTime));
        assert_eq!(drive.total(), 0);
    }

    life.change(file, NOTHING).unwrap();
    let requests = life.drive.requests();
    let late = Timestamp {
        nanoseconds: 1_000_000_000,
        ..NOW
    };
    let failed = life.volume.take().unwrap().unmount(late).err().unwrap();
    assert_eq!(failed.error, WriteError::InvalidTime);
    assert_eq!(life.drive.requests(), requests);
    // The device comes back, and the next mount recovers the volume.
    assert!(open(failed.device, NOW, [6; 12]).is_ok());
}

#[test]
fn an_inode_without_room_for_complete_times_is_refused() {
    let mut image = volume("list-1k");
    let small = id(&image, "empty");
    change_record(&mut image, small.number.0, |record| put16(record, 0x80, 20));
    let mut life = Life::new(image, 72);
    life.open().unwrap();
    refuses(&mut life, (small, NOTHING), WriteError::SmallInode);

    let mut image = volume("list-1k");
    change_record(&mut image, small.number.0, |record| put16(record, 0x80, 24));
    let mut life = Life::new(image, 72);
    life.open().unwrap();
    life.change(small, NOTHING).unwrap();
}

#[test]
fn a_handle_names_one_file_of_one_mount() {
    let mut life = opened("list-1k");
    let file = life.files[1];
    let old = life.handle(file);
    let other = InodeId {
        generation: file.generation + 1,
        ..file
    };
    refuses(&mut life, (other, NOTHING), WriteError::Stale);
    assert_eq!(life.read(other), Err(WriteError::Stale));
    let root = life.volume.as_ref().unwrap().root();
    assert_eq!(root.id.number, InodeNumber(2));
    life.read(root.id).unwrap();

    life.unmount().unwrap();
    life.open().unwrap();
    let mounted = life.volume.as_mut().unwrap();
    assert_eq!(mounted.inode(old), Err(WriteError::WrongVolume));
    let change = SetMetadata {
        file: old,
        mode: None,
        uid: None,
        gid: None,
        accessed: None,
        modified: None,
        now: NOW,
    };
    assert_eq!(mounted.set_metadata(change), Err(WriteError::WrongVolume));
}

#[test]
fn only_a_device_that_keeps_its_writes_is_opened() {
    for (persistence, want) in [
        (Persistence::Unknown, Some(OpenError::NoFlush)),
        (Persistence::ReadOnly, Some(OpenError::ReadOnlyDevice)),
        (Persistence::WriteThrough, None),
        (Persistence::Flush, None),
    ] {
        let drive = Drive::new(volume("list-1k"));
        drive.set_persistence(persistence);
        assert_eq!(open(drive.clone(), NOW, [1; 12]).err(), want);
        assert_eq!(drive.total() == 0, want.is_some());
    }
}

#[test]
fn a_mount_makes_durable_what_it_then_reads() {
    let drive = Drive::new(volume("list-1k"));
    drive.plan(0, Fault::Fails);
    let error = open(drive.clone(), NOW, [7; 12]).map(drop);
    assert_eq!(error, Err(OpenError::Refused(Refusal::Device)));
    let requests = drive.requests();
    assert_eq!((requests.flushes, requests.reads), (1, 0));
}

#[test]
fn stats_count_what_is_free() {
    for name in ["list-1k", "file-4k"] {
        let life = opened(name);
        let stats = life.volume.as_ref().unwrap().stats();
        let image = life.drive.image();
        let walked = walk(&volume(name)).unwrap();
        let sb = image.bytes(1024, 1024);
        let free = walked.owners.iter().filter(|owner| owner.is_none()).count();
        assert_eq!(stats.free_blocks, free as u64);
        assert_eq!(stats.blocks, u64::from(le32(&sb, 4)));
        assert_eq!(stats.block_size, 1024 << le32(&sb, 0x18));
        assert_eq!(stats.inodes, le32(&sb, 0));
        assert_eq!(stats.free_inodes, le32(&sb, 0x10));
    }
}

#[test]
fn waiting_counts_each_changed_block_once() {
    let mut life = opened("list-1k");
    let waiting = |life: &Life| life.volume.as_ref().unwrap().waiting().changes;
    let file = life.files[0];
    assert_eq!(waiting(&life), 0);
    life.change(file, NOTHING).unwrap();
    life.change(file, NOTHING).unwrap();
    assert_eq!(waiting(&life), 1);
    // Times alone can stay behind.
    life.sync(Scope::Data).unwrap();
    assert_eq!(waiting(&life), 1);
    life.change(file, MODE).unwrap();
    life.sync(Scope::Data).unwrap();
    assert_eq!(waiting(&life), 0);
    // The commit covered the mode, so later times can stay behind again.
    life.change(file, NOTHING).unwrap();
    life.sync(Scope::Data).unwrap();
    assert_eq!(waiting(&life), 1);
    life.sync(Scope::All).unwrap();
    // Nothing is left to do, so nothing is asked of the device.
    let requests = life.drive.requests();
    life.sync(Scope::All).unwrap();
    assert_eq!(life.drive.requests(), requests);
}

#[test]
fn one_operation_can_change_a_block_twice() {
    let mut life = opened("list-1k");
    let image = life.drive.image();
    let layout = Layout::read(&image);
    let files = [id(&image, "tree/message"), id(&image, "empty")];
    let [first, second] = files.map(|file| layout.record_at(file.number.0) / layout.block);
    assert_eq!(first, second);
    // The last change must find the second one.
    life.change_together(&[files[0], files[1], files[0]])
        .unwrap();
    assert_eq!(life.volume.as_ref().unwrap().waiting().changes, 1);
    for file in files {
        life.read(file).unwrap();
    }
}

#[test]
fn an_operation_sees_its_own_changes_until_it_is_dropped() {
    let mut life = opened("list-1k");
    let file = life.files[1];
    let handle = life.handle(file);
    let change = SetMetadata {
        file: handle,
        mode: Some(0o4711),
        uid: None,
        gid: None,
        accessed: None,
        modified: None,
        now: NOW,
    };
    let volume = life.volume.as_mut().unwrap();
    let old = volume.inode(handle).unwrap();
    let new = volume.change_inode(&change).unwrap();
    assert_eq!(new.metadata.mode, 0o4711);
    assert_eq!(volume.inode(handle), Ok(new));
    let dropped = volume.finish_operation::<()>(Err(WriteError::TooLarge), NOW);
    assert_eq!(dropped, Err(WriteError::TooLarge));
    assert_eq!(volume.inode(handle), Ok(old));
    assert_eq!(volume.waiting().changes, 0);
}

#[test]
fn a_frozen_device_gets_no_request() {
    let drive = Drive::new(volume("list-1k"));
    let mut io = Io::new(drive.clone());
    io.set_block_size(1024);
    drive.plan(0, Fault::Fails);
    let frozen = Err(Cause::Device);
    assert_eq!(io.write_block(9, &[1; 1024]), frozen);
    assert_eq!(drive.total(), 1);
    assert_eq!(io.write_block(9, &[1; 1024]), frozen);
    assert_eq!(io.flush(), frozen);
    assert_eq!(drive.total(), 1);
    // The first cause stays.
    io.freeze(Cause::Corrupted(Corruption::Inode(2)));
    assert_eq!(io.frozen(), Some(Cause::Device));
}

#[test]
fn only_a_write_needs_a_flush() {
    let drive = Drive::new(volume("list-1k"));
    let mut io = Io::new(drive.clone());
    io.set_block_size(1024);
    // An earlier user may have written something.
    io.flush().unwrap();
    io.flush().unwrap();
    assert_eq!(drive.requests().flushes, 1);
    io.write_block(9, &[1; 1024]).unwrap();
    io.flush().unwrap();
    io.flush().unwrap();
    assert_eq!(drive.requests().flushes, 2);
}

#[test]
fn a_read_that_loses_writes_freezes_the_volume() {
    let drive = Drive::new(volume("list-1k"));
    let mut io = Io::new(drive.clone());
    io.set_block_size(1024);
    io.write_block(9, &[1; 1024]).unwrap();
    drive.plan(drive.total(), Fault::SucceedsAndLoses);
    let mut block = [0; 1024];
    assert!(io.read(9 * 1024, &mut block).is_err());
    assert_eq!(io.frozen(), Some(Cause::Device));
    // Later reads go on.
    assert!(io.read(9 * 1024, &mut block).is_ok());
}

#[test]
fn an_operation_that_is_too_large_changes_nothing() {
    let (mut life, files) = many_files();
    life.open().unwrap();
    life.change_together(&files[..3]).unwrap();
    assert_eq!(
        life.change_together(&files[3..52]),
        Err(WriteError::TooLarge)
    );
    let waiting = life.volume.as_ref().unwrap().waiting();
    assert_eq!((waiting.changes, waiting.frozen), (3, None));
    for &file in &files[..52] {
        life.read(file).unwrap();
    }
    life.unmount().unwrap();
    let last = &life.states[life.states.len() - 1];
    assert_eq!(walk(&life.drive.image()).unwrap().tree, *last);
}

/// Damages an inode that the volume has not read yet, and changes it.
fn hit_damage(life: &mut Life) -> Result<(), WriteError> {
    let image = life.drive.image();
    let layout = Layout::read(&image);
    // The root directory and this file share no block.
    let file = id(&image, "listed");
    let at = layout.record_at(file.number.0);
    life.drive
        .edit(|image| image.edit(span(at + 4, 1), |byte| byte[0] ^= 1));

    life.change(file, NOTHING)
}

#[test]
fn damage_is_recorded_with_the_changes_before_it() {
    let mut life = opened("list-4k");
    let first = life.files[0];
    life.change(first, MODE).unwrap();
    let error = hit_damage(&mut life).unwrap_err();
    let WriteError::Corrupted(corruption) = error else {
        panic!("{error:?}");
    };
    assert!(matches!(corruption, Corruption::Inode(_)));
    let frozen = Cause::Corrupted(corruption);
    assert_eq!(life.volume.as_ref().unwrap().waiting().frozen, Some(frozen));
    assert_eq!(life.sync(Scope::All), Err(WriteError::ReadOnly(frozen)));
    assert_eq!(
        life.change(first, NOTHING),
        Err(WriteError::ReadOnly(frozen))
    );
    life.read(first).unwrap();
    let requests = life.drive.requests();
    assert_eq!(life.unmount(), Err(WriteError::ReadOnly(frozen)));
    assert_eq!(life.drive.requests(), requests);

    // The log holds the earlier change and the mark for damage.
    let image = life.drive.image();
    let layout = Layout::read(&image);
    let log = read_log(&image, &layout, header(&image, &layout));
    let last = log.done.last().unwrap();
    assert_eq!(last.len(), 2);
    let sb = last[0].image(&image, &layout);
    assert_eq!(le16(&sb[1024..], 0x3a), 3);
    let table = last[1].image(&image, &layout);
    let at = layout.record_at(first.number.0) % layout.block;
    assert_eq!(le16(&table, at) & 0o7777, 0o4711);

    let error = open(Drive::new(image), NOW, [2; 12]).map(drop);
    assert_eq!(error, Err(OpenError::Refused(Refusal::HasErrors)));
}

/// The requests of a change that meets damage, while another change waits.
/// Reads the damaged inode with the first ones.
fn damage_with_a_fault(fault: Option<(usize, Fault)>) -> (Life, WriteError, usize) {
    let mut life = opened("list-4k");
    let first = life.files[0];
    life.change(first, MODE).unwrap();
    let before = life.drive.total();
    if let Some((request, fault)) = fault {
        life.drive.plan(before + request, fault);
    }
    let error = hit_damage(&mut life).unwrap_err();
    let requests = life.drive.total() - before;

    (life, error, requests)
}

#[test]
fn damage_on_a_failing_device_is_a_device_error() {
    let (_, error, requests) = damage_with_a_fault(None);
    let WriteError::Corrupted(corruption) = error else {
        panic!("{error:?}");
    };
    let mut after_damage = 0;
    for request in 0..requests {
        for fault in [Fault::Fails, Fault::FailsAndLoses] {
            let (life, error, _) = damage_with_a_fault(Some((request, fault)));
            assert_eq!(error, WriteError::Device, "{fault:?} at {request}");
            let frozen = life.volume.as_ref().unwrap().waiting().frozen;
            match frozen {
                // The volume did not see the damage yet.
                None => assert_eq!(after_damage, 0),
                Some(Cause::Device) => {}
                // The superblock could not be read, so nothing was written.
                Some(cause) => assert_eq!(cause, Cause::Corrupted(corruption)),
            }
            after_damage += usize::from(frozen.is_some());
        }
    }
    // One read, four writes, and two flushes, each with two faults.
    assert_eq!(after_damage, 14);
}

#[test]
fn a_damaged_superblock_stops_an_unmount() {
    let mut life = opened("list-1k");
    life.drive
        .edit(|image| image.edit(span(1024 + 0x78, 1), |byte| byte[0] ^= 1));
    let writes = life.drive.requests().writes;
    assert_eq!(
        life.unmount(),
        Err(WriteError::Corrupted(Corruption::Superblock(
            SuperblockField::Checksum
        )))
    );
    // The log is empty, and the flags are still set.
    assert_eq!(life.drive.requests().writes, writes + 1);
}

/// The disk of a volume that is in use.
fn in_use(name: &str) -> Image {
    let mut life = opened(name);
    let file = life.files[0];
    life.change(file, NOTHING).unwrap();
    life.sync(Scope::All).unwrap();

    life.drive.image()
}

#[test]
fn orphans_are_not_supported_yet() {
    let mut listed = in_use("list-1k");
    change_superblock(&mut listed, |sb| put32(sb, 0xe8, 14));

    let mut filed = in_use("file-1k");
    let layout = Layout::read(&filed);
    let number = layout.orphan_file.unwrap();
    let record = layout.record(&filed, number);
    let block = le32(&record, 0x3c) as usize;
    let seed = layout.inode_seed(number, &record);
    filed.edit(span(block * layout.block, layout.block), |bytes| {
        put32(bytes, 8, 15);
        let start = crc(seed, &(block as u64).to_le_bytes());
        let end = bytes.len() - 8;
        let sum = crc(start, &bytes[..end]);
        put32(bytes, end + 4, sum);
    });

    for image in [listed, filed] {
        let drive = Drive::new(image);
        let error = open(drive.clone(), NOW, [3; 12]).map(drop);
        assert_eq!(error, Err(OpenError::Orphans));
        assert_eq!(drive.requests().writes, 0);
    }
}

#[test]
fn a_damaged_root_directory_leaves_the_header_alone() {
    let mut image = volume("list-1k");
    change_record(&mut image, 2, |record| put16(record, 0, 0o100_755));
    let drive = Drive::new(image);
    let error = open(drive.clone(), NOW, [4; 12]).map(drop);
    assert!(matches!(
        error,
        Err(OpenError::Refused(Refusal::Metadata(_)))
    ));
    assert_eq!(drive.requests().writes, 0);

    let mut image = volume("list-1k");
    let at = Layout::read(&image).record_at(2);
    image.edit(span(at + 4, 1), |byte| byte[0] ^= 1);
    let drive = Drive::new(image);
    let error = open(drive.clone(), NOW, [4; 12]).map(drop);
    assert_eq!(
        error,
        Err(OpenError::Refused(Refusal::Metadata(Corruption::Inode(2))))
    );
    assert_eq!(drive.requests().writes, 0);
}

/// Damages the root directory of this disk.
fn damage_root(image: &mut Image) {
    let at = Layout::read(image).record_at(2);
    image.edit(span(at + 4, 1), |byte| byte[0] ^= 1);
}

#[test]
fn a_damaged_root_directory_is_refused_before_a_replay() {
    let refused = Err(OpenError::Refused(Refusal::Metadata(Corruption::Inode(2))));
    let mut life = opened("list-1k");
    // The root directory and this file share no block.
    let file = id(&life.drive.image(), "listed");
    life.change(file, NOTHING).unwrap();
    life.sync(Scope::All).unwrap();
    let good = life.drive.image();
    let mut bad = good.clone();
    damage_root(&mut bad);

    let drive = Drive::new(bad.clone());
    assert_eq!(open(drive.clone(), NOW, [4; 12]).map(drop), refused);
    assert_eq!(drive.requests().writes, 0);

    // The image in the log counts, not the block at home.
    let layout = Layout::read(&good);
    let block = layout.record_at(2) / layout.block;
    let [good_block, bad_block] =
        [&good, &bad].map(|image| image.bytes(block * layout.block, layout.block));
    let mut logged = good;
    append(&mut logged, &[(block, bad_block)]);
    let drive = Drive::new(logged);
    assert_eq!(open(drive.clone(), NOW, [4; 12]).map(drop), refused);
    assert_eq!(drive.requests().writes, 0);

    append(&mut bad, &[(block, good_block)]);
    open(Drive::new(bad), NOW, [4; 12]).unwrap();
}

/// The reads and writes of each step of a mount.
fn steps(image: Image) -> Vec<(usize, usize)> {
    let drive = Drive::new(image);
    let mut opening = Opening::new(drive.clone(), NOW, [5; 12]).unwrap();
    let mut steps = Vec::new();
    loop {
        let before = drive.requests();
        let next = opening.step().unwrap();
        let after = drive.requests();
        steps.push((after.reads - before.reads, after.writes - before.writes));
        match next {
            OpenStep::More(next) => opening = next,
            OpenStep::Ready(_) => break,
        }
    }
    assert!(
        steps
            .iter()
            .all(|&(reads, writes)| reads <= 64 && writes <= 64),
        "{steps:?}"
    );

    steps
}

#[test]
fn a_mount_has_steps_of_bounded_work() {
    let (mut life, files) = many_files();
    life.open().unwrap();
    for part in [&files[..48], &files[48..80], &files[80..128]] {
        life.change_together(part).unwrap();
    }
    life.sync(Scope::All).unwrap();

    let steps = steps(life.drive.image().flatten());
    // 128 images go home in two steps.
    assert_eq!(steps.iter().filter(|&&(_, writes)| writes == 64).count(), 2);
}

/// Gives the volume an orphan file of 512 blocks, each with its own extent, and
/// four of them in a leaf. The entries go to these blocks of the file.
fn large_orphan_file(image: &mut Image, entries: &[usize]) {
    let layout = Layout::read(image);
    let number = layout.orphan_file.unwrap();
    let seed = layout.inode_seed(number, &layout.record(image, number));
    let free = free_blocks(image);
    let (data, tree) = free.split_at(512);
    for (logical, &block) in data.iter().enumerate() {
        let mut bytes = alloc::vec![0; layout.block];
        if entries.contains(&logical) {
            put32(&mut bytes, 16, 15);
        }
        let end = layout.block - 8;
        let sum = crc(crc(seed, &(block as u64).to_le_bytes()), &bytes[..end]);
        put32(&mut bytes, end, 0x0b10_ca04);
        put32(&mut bytes, end + 4, sum);
        image.write(block * layout.block, &bytes);
    }
    let runs: Vec<_> = data
        .iter()
        .enumerate()
        .map(|(logical, &block)| (logical, block, 1))
        .collect();
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: 4,
        free: tree,
    };
    assert_eq!(plant_tree(image, number, &shape), 130);
}

#[test]
fn a_step_reads_at_most_64_blocks_of_the_orphan_file() {
    let mut image = volume("file-1k");
    large_orphan_file(&mut image, &[]);
    let steps = steps(image);
    // 130 blocks of the tree, then 512 of the file.
    assert_eq!(steps.iter().filter(|&&(reads, _)| reads == 64).count(), 10);
}

#[test]
fn every_block_of_the_orphan_file_counts() {
    for entry in [0, 63, 64, 511] {
        // Clear flags say that no file waits.
        let mut clean = volume("file-1k");
        large_orphan_file(&mut clean, &[entry]);
        let corrupted = OpenError::Refused(Refusal::Corrupted);
        let mut active = in_use("file-1k");
        large_orphan_file(&mut active, &[entry]);
        for (image, error) in [(clean, corrupted), (active, OpenError::Orphans)] {
            let drive = Drive::new(image);
            assert_eq!(open(drive.clone(), NOW, [3; 12]).map(drop), Err(error));
            assert_eq!(drive.requests().writes, 0);
        }
    }
}

/// Splits the journal into 64 runs.
fn journal_runs(layout: &Layout) -> Vec<(usize, usize, usize)> {
    let blocks = layout.journal.len();
    let length = blocks / 64;

    (0..64)
        .map(|run| {
            let first = run * length;
            let end = if run == 63 { blocks } else { first + length };
            (first, layout.journal[first], end - first)
        })
        .collect()
}

/// Opens a volume after a change of the journal's inode, which the superblock
/// repeats.
fn open_with_journal(image: &Image) -> (Result<(), OpenError>, Drive) {
    let mut image = image.clone();
    let root = Layout::read(&image).record(&image, 8)[0x28..0x64].to_vec();
    change_superblock(&mut image, |sb| sb[0x10c..0x148].copy_from_slice(&root));
    let drive = Drive::new(image);

    (open(drive.clone(), NOW, [3; 12]).map(drop), drive)
}

#[test]
fn the_tree_of_the_journal_has_at_most_60_blocks() {
    let original = volume("list-1k");
    let runs = journal_runs(&Layout::read(&original));
    for (runs_per_leaf, blocks) in [(4, 17), (1, 65)] {
        let mut image = original.clone();
        let shape = Shape {
            runs: &runs,
            runs_per_leaf,
            free: &free_blocks(&original),
        };
        assert_eq!(plant_tree(&mut image, 8, &shape), blocks);
        let (opened, drive) = open_with_journal(&image);
        if blocks > 60 {
            assert_eq!(opened, Err(OpenError::Refused(Refusal::Unsupported)));
            let requests = drive.requests();
            assert_eq!((requests.reads, requests.writes), (63, 0));
        } else {
            assert_eq!(opened, Ok(()));
        }
    }
}

#[test]
fn a_tree_must_have_right_keys_and_lie_outside_its_file() {
    let original = volume("list-1k");
    let layout = Layout::read(&original);
    let runs = journal_runs(&layout);
    let free = free_blocks(&original);
    let mut shape = Shape {
        runs: &runs,
        runs_per_leaf: 4,
        free: &free,
    };
    let mut wrong_key = original.clone();
    plant_tree(&mut wrong_key, 8, &shape);
    change_record(&mut wrong_key, 8, |record| put32(record, 0x34, 1));

    // The second leaf lies in a block of the first run.
    let mut inside = free.clone();
    inside[1] = layout.journal[2];
    shape.free = &inside;
    let mut own_block = original.clone();
    plant_tree(&mut own_block, 8, &shape);

    for image in [wrong_key, own_block] {
        let (opened, drive) = open_with_journal(&image);
        let refusal = Refusal::Metadata(Corruption::Inode(8));
        assert_eq!(opened, Err(OpenError::Refused(refusal)));
        assert_eq!(drive.requests().writes, 0);
    }
}

/// A volume that looks larger than its image.
struct Grown {
    image: Image,
    size: u64,
    reads: usize,
}

impl BlockRead for Grown {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        self.reads += 1;
        self.image.read(usize::try_from(offset).unwrap(), buffer);

        Ok(())
    }
}

/// Adds empty groups in the blocks that the volume reserves for it.
fn grow(mut image: Image, groups: u32) -> Grown {
    let layout = Layout::read(&image);
    let old = u32::try_from(layout.groups).unwrap();
    let per_group = u32::try_from(layout.per_group).unwrap();
    let per_block = u32::try_from(layout.block / 64).unwrap();
    for group in old..groups {
        // Behind the blocks that a copy of the superblock can take.
        let free = 1 + group * per_group + 300;
        let mut raw = [0; 64];
        for (at, block) in [(0, free), (4, free + 1), (8, free + 2)] {
            put32(&mut raw, at, block);
        }
        put16(&mut raw, 0x0c, u16::try_from(group % 1000).unwrap());
        let start = crc(layout.seed, &group.to_le_bytes());
        let sum = crc(start, &raw).to_le_bytes();
        raw[0x1e..0x20].copy_from_slice(&sum[..2]);
        image.edit(span(layout.descriptor_at(group as usize), 64), |bytes| {
            bytes.copy_from_slice(&raw);
        });
    }
    let blocks = 1 + groups * per_group;
    change_superblock(&mut image, |sb| {
        let used = groups.div_ceil(per_block) - old.div_ceil(per_block);
        let reserved = le16(sb, 0xce) - u16::try_from(used).unwrap();
        put16(sb, 0xce, reserved);
        put32(sb, 0, groups * layout.inodes_per_group);
        put32(sb, 4, blocks);
    });

    Grown {
        image,
        size: u64::from(blocks) * layout.block as u64,
        reads: 0,
    }
}

#[test]
fn a_step_reads_at_most_64_blocks_of_descriptors() {
    let mut device = grow(volume("file-1k"), 1280);
    let mut planner = Planner::new(&mut device).unwrap();
    let mut steps = Vec::new();
    let plan = loop {
        let before = device.reads;
        let next = planner.step(&mut device).unwrap();
        steps.push(device.reads - before);
        match next {
            Planning::More(next) => planner = next,
            Planning::Done(plan) => break plan,
        }
    };
    // 1,280 descriptors fill 80 blocks.
    assert_eq!(steps[steps.len() - 2..], [64, 16]);
    assert_eq!(plan.groups.len(), 1280);
    for (group, numbers) in plan.groups.iter().enumerate().skip(8) {
        assert_eq!(numbers.free_blocks as usize, group % 1000);
    }
}
