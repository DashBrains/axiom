//! Cuts of rare states: the end of the counter, a full log, large
//! transactions, wrong totals, and logs that later operations write.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::volume::SyncScope;
use super::super::{OpenError, WriteError};
use super::audit::audit;
use super::bytes::{be32, le32, put_be, put32};
use super::cuts::Plan;
use super::disk::{Drive, Event, Image, span};
use super::files::{add_files, change_superblock, volume};
use super::journal::{
    self, Number, Writer, commit_block, header, mark_header, open_transaction, parse_header,
    read_log,
};
use super::life::{Life, NOTHING, Trace, open};
use super::recovery::{Checker, Depth};
use super::walk::{Layout, Tree, walk};
use crate::journal::Refusal;
use crate::journal::encode::{Descriptor, Transaction};
use crate::{InodeId, Timestamp};

fn check(trace: &Trace, plan: Plan) -> Result<(), String> {
    audit(trace)?;

    Checker::new(trace, Depth::Deep).all(plan).map(drop)
}

/// A clean volume of ours, and its state just before the unmount.
fn ours(name: &str) -> (Image, Image, Life) {
    let mut life = Life::new(volume(name), 31);
    life.open().unwrap();
    let file = life.files[2];
    life.change(file, NOTHING).unwrap();
    life.sync(SyncScope::All).unwrap();
    let active = life.drive.image();
    life.unmount().unwrap();

    (life.drive.image(), active, life)
}

fn some_calls(life: &mut Life) {
    for _ in 0..2 {
        let file = life.any_file();
        let fields = life.any_fields(file);
        life.change(file, fields).unwrap();
        life.sync(SyncScope::All).unwrap();
        life.volume.as_mut().unwrap().checkpoint().unwrap();
    }
    let file = life.any_file();
    life.change(file, NOTHING).unwrap();
}

/// Gives the header of a volume of ours another counter.
fn set_counter(image: &mut Image, counter: u32) {
    let layout = Layout::read(image);
    let sb = image.bytes(1024, 1024);
    image.edit(
        span(layout.journal[0] * layout.block, layout.block),
        |block| {
            put32(block, 0x3c, counter);
            mark_header(block, &sb);
        },
    );
}

pub(super) fn the_counter_is_renewed_at_any_cut() -> Result<(), String> {
    let (mut clean, _, life) = ours("file-1k");
    let layout = Layout::read(&clean);
    set_counter(&mut clean, (1 << 31) - 3);

    let tree = life.states[life.states.len() - 1].clone();
    let mut life = Life::with_tree(clean, tree, 32);
    life.open().unwrap();
    some_calls(&mut life);
    life.unmount().unwrap();
    let before = header(&life.drive.image(), &layout);
    life.open().unwrap();
    let after = header(&life.drive.image(), &layout);
    if before.counter() != (1 << 31) + 1 || after.counter() != 0 || before.uuid == after.uuid {
        return Err(format!("{before:?} became {after:?}"));
    }
    some_calls(&mut life);
    life.unmount().unwrap();

    check(&life.trace(), Plan::full(60, 33))
}

pub(super) fn the_last_counter_ends_a_mount() -> Result<(), String> {
    let mut life = Life::new(volume("list-1k"), 34);
    life.open().unwrap();
    let file = life.files[3];
    life.change(file, NOTHING).unwrap();
    life.sync(SyncScope::All).unwrap();
    let volume = life.volume.as_mut().unwrap();
    volume.log.set_counter(u32::MAX - 2);
    volume.checkpoint().unwrap();

    let last = life.states.len() - 1;
    let refused = life.change(file, NOTHING);
    if refused != Err(WriteError::RemountNeeded) {
        return Err(format!("a change on a used up log gave {refused:?}"));
    }
    life.sync(SyncScope::All).unwrap();
    life.sync(SyncScope::Data).unwrap();
    life.read(file).unwrap();
    // The refused change is over, so these reads are not noted as its own.
    let volume = life.volume.as_ref().unwrap();
    assert!(!volume.reader.cache.has_read(&(0..u64::MAX)));
    life.unmount().unwrap();
    let layout = Layout::read(&life.drive.image());
    let worn = header(&life.drive.image(), &layout);
    if worn.counter() != u32::MAX {
        return Err(format!("the unmount left {worn:?}"));
    }
    life.open().unwrap();
    life.change(file, NOTHING).unwrap();
    life.unmount().unwrap();
    assert_eq!(life.states.len(), last + 2);
    let new = header(&life.drive.image(), &layout);
    if new.counter() != 1 || new.uuid[..12] == worn.uuid[..12] {
        return Err(format!("the next mount left {new:?}"));
    }

    // The jump of the counter is not a rule of the log, so no audit.
    Checker::new(&life.trace(), Depth::Deep)
        .all(Plan::full(40, 35))
        .map(drop)
}

/// A volume with 900 more files, and one file in each block of its inode tables.
pub(super) fn many_files() -> (Life, Vec<InodeId>) {
    let mut image = volume("list-1k");
    add_files(&mut image, 900);
    let life = Life::new(image.flatten(), 36);
    let layout = Layout::read(&image);
    let mut blocks = BTreeSet::new();
    let files: Vec<_> = life
        .files
        .iter()
        .copied()
        .filter(|id| blocks.insert(layout.record_at(id.number.0) / layout.block))
        .collect();
    assert!(files.len() > 208);

    (life, files)
}

/// The largest transactions, until the log and then the memory is full.
fn large_transactions(rounds: usize) -> (Trace, Vec<usize>) {
    let (mut life, files) = many_files();
    let layout = Layout::read(&life.drive.image());
    life.open().unwrap();

    for round in 0..rounds {
        let first = if round % 4 == 3 { 80 } else { 0 };
        life.change_together(&files[first..first + 48]).unwrap();
        life.change_together(&files[first + 48..first + 80])
            .unwrap();
        life.change_together(&files[first + 80..first + 128])
            .unwrap();
    }
    life.unmount().unwrap();
    let trace = life.trace();
    let sizes = transaction_sizes(&trace, &layout);

    (trace, sizes)
}

/// The number of images under each commit block.
fn transaction_sizes(trace: &Trace, layout: &Layout) -> Vec<usize> {
    let mut images = 0;
    let mut sizes = Vec::new();
    for event in &trace.events {
        let Event::Write { offset, data } = event else {
            continue;
        };
        if layout.log_place(*offset).is_none_or(|place| place == 0) {
            continue;
        }
        let kind = (be32(data, 0) == journal::MAGIC).then(|| be32(data, 4));
        match kind {
            Some(1) => {}
            Some(_) => sizes.push(core::mem::take(&mut images)),
            None => images += 1,
        }
    }

    sizes
}

pub(super) fn a_full_log_is_legal_at_some_cuts() -> Result<(), String> {
    let (trace, sizes) = large_transactions(9);
    if sizes.iter().max() != Some(&128) {
        return Err(format!("the transactions have {sizes:?} images"));
    }
    audit(&trace)?;
    let plan = Plan {
        stride: 61,
        ..Plan::full(12, 37)
    };

    Checker::new(&trace, Depth::Flat).all(plan).map(drop)
}

pub(super) fn wrong_totals_are_corrected_at_any_cut() -> Result<(), String> {
    let (clean, active, life) = ours("list-4k");
    let tree = life.states[life.states.len() - 1].clone();
    for mut image in [clean, active] {
        change_superblock(&mut image, |sb| {
            put32(sb, 0x0c, 77);
            put32(sb, 0x10, 5);
            put32(sb, 0x158, 1);
        });
        let mut life = Life::with_tree(image.flatten(), tree.clone(), 38);
        life.open().unwrap();
        let file = life.any_file();
        life.change(file, NOTHING).unwrap();
        life.unmount().unwrap();
        check(&life.trace(), Plan::full(20, 39))?;
    }

    Ok(())
}

/// Puts a transaction of ours with these images at the end of the log.
pub(super) fn append(image: &mut Image, images: &[(usize, Vec<u8>)]) {
    let layout = Layout::read(image);
    let first = header(image, &layout);
    let log = read_log(image, &layout, first);
    let number = Number {
        seed: first.seed(),
        sequence: first.sequence + u32::try_from(log.done.len()).unwrap(),
    };
    let mut records = open_transaction(number, images);
    records.push(commit_block(layout.block, number, Writer::Axiom));
    for (index, record) in records.iter().enumerate() {
        image.write(layout.journal[log.end + index] * layout.block, record);
    }
}

/// A cut during a checkpoint tore a block of the orphan file. Its right image
/// is in the log.
pub(super) fn a_torn_orphan_block_is_replayed() -> Result<(), String> {
    for name in ["file-1k", "file-4k"] {
        let (_, mut image, life) = ours(name);
        let layout = Layout::read(&image);
        let record = layout.record(&image, layout.orphan_file.unwrap());
        let block = le32(&record, 0x3c) as usize;
        let bytes = image.bytes(block * layout.block, layout.block);
        append(&mut image, &[(block, bytes)]);
        image.edit(span(block * layout.block + 40, 4), |bytes| bytes[0] = 9);

        let tree = life.states[life.states.len() - 1].clone();
        let mut life = Life::with_tree(image, tree.clone(), 40);
        life.open().map_err(|error| format!("{name}: {error:?}"))?;
        life.unmount().unwrap();
        if walk(&life.drive.image())?.tree != tree {
            return Err(format!("{name}: another tree"));
        }
    }

    Ok(())
}

/// A log that changes the place of the journal must not be replayed.
pub(super) fn a_log_never_moves_the_journal() -> Result<(), String> {
    let (_, mut image, _) = ours("list-1k");
    let layout = Layout::read(&image);
    let at = layout.record_at(8);
    let mut bytes = image.bytes(at / layout.block * layout.block, layout.block);
    bytes[at % layout.block + 0x3c] ^= 1;
    append(&mut image, &[(at / layout.block, bytes)]);

    let drive = Drive::new(image);
    let now = Timestamp {
        seconds: 1_900_000_000,
        nanoseconds: 0,
    };
    let opened = open(drive.clone(), now, [1; 12]).map(drop);
    if !matches!(
        opened,
        Err(OpenError::Refused(
            Refusal::Log | Refusal::Corrupted | Refusal::Metadata(_)
        ))
    ) || drive.requests().writes != 0
    {
        return Err(format!("{opened:?}, {:?}", drive.requests()));
    }

    Ok(())
}

/// Loaders own the first bytes of block 0. These look like a journal block, so
/// its image in the log must be escaped.
pub(super) fn a_boot_sector_with_the_magic_survives() -> Result<(), String> {
    let (clean, _, life) = ours("list-4k");
    let first = life.trace().base.bytes(0, 1024);
    if clean.bytes(0, 1024) != first {
        return Err("the first bytes changed".into());
    }
    let layout = Layout::read(&clean);
    let log = life
        .trace()
        .events
        .iter()
        .filter(|event| {
            matches!(event, Event::Write { offset, data }
                if layout.log_place(*offset).is_some_and(|place| place > 0)
                    && data[4..512] == first[4..512])
        })
        .map(|event| match event {
            Event::Write { data, .. } => data[..4].to_vec(),
            Event::Flush | Event::Note(_) | Event::Reset(_) => vec![],
        })
        .collect::<Vec<_>>();
    if log.is_empty() || log.iter().any(|bytes| *bytes != [0; 4]) {
        return Err(format!("the log has {log:?}"));
    }

    Ok(())
}

#[test]
fn the_counter_is_renewed_when_a_volume_is_opened() {
    the_counter_is_renewed_at_any_cut().unwrap();
}

#[test]
fn a_used_up_counter_needs_a_new_mount() {
    the_last_counter_ends_a_mount().unwrap();
}

#[test]
fn transactions_of_128_blocks_fill_the_log() {
    a_full_log_is_legal_at_some_cuts().unwrap();
}

#[test]
fn wrong_totals_are_corrected() {
    wrong_totals_are_corrected_at_any_cut().unwrap();
}

#[test]
fn images_in_the_log_count_before_the_blocks_at_home() {
    a_torn_orphan_block_is_replayed().unwrap();
    a_log_never_moves_the_journal().unwrap();
}

#[test]
fn an_image_with_the_magic_is_escaped() {
    a_boot_sector_with_the_magic_survives().unwrap();
}

#[test]
fn a_header_names_its_log() {
    let (clean, active, _) = ours("file-4k");
    let layout = Layout::read(&clean);
    let [clean, active] = [clean, active].map(|image| parse_header(&layout.log_block(&image, 0)));
    assert_eq!((clean.start, active.start), (0, 1));
    assert_eq!(clean.counter(), active.counter() + 1);
}

#[test]
fn a_recovery_goes_on_two_numbers_later_and_commits_the_totals() {
    let (_, active, _) = ours("list-4k");
    let mut wrong = active.clone();
    change_superblock(&mut wrong, |sb| {
        put32(sb, 0x0c, 77);
        put32(sb, 0x10, 5);
        put32(sb, 0x158, 1);
    });
    let layout = Layout::read(&active);
    let before = header(&active, &layout);
    assert_eq!(read_log(&active, &layout, before).done.len(), 1);
    let right = active.bytes(1024, 1024);

    for (image, transactions) in [(active, 0), (wrong, 1)] {
        let mut life = Life::with_tree(image, Tree::default(), 43);
        life.open().unwrap();
        assert_eq!(life.volume.as_ref().unwrap().waiting().changes, 0);
        let image = life.drive.image();
        let after = header(&image, &layout);
        assert_eq!(after.sequence, before.sequence + 2);
        assert_eq!((after.start, after.counter()), (1, before.counter() + 1));
        let log = read_log(&image, &layout, after);
        assert_eq!(log.done.len(), transactions);
        for transaction in log.done {
            let logged = transaction[0].image(&image, &layout);
            assert_eq!(logged[1024..2048], right);
        }

        // Without a transaction in the log, the next number is one later.
        if transactions == 0 {
            let mut life = Life::with_tree(image, Tree::default(), 44);
            life.open().unwrap();
            let next = header(&life.drive.image(), &layout);
            assert_eq!(next.sequence, after.sequence + 1);
        }
    }
}

#[test]
fn an_image_cannot_bring_orphans_to_a_volume_without_their_file() {
    let (_, active, _) = ours("list-1k");
    let mut sb = active.clone();
    change_superblock(&mut sb, |sb| {
        let flags = le32(sb, 0x64) | 0x10000;
        put32(sb, 0x64, flags);
    });
    for torn in [false, true] {
        let mut image = active.clone();
        append(&mut image, &[(1, sb.bytes(1024, 1024))]);
        if torn {
            image.edit(span(1024 + 0x3fc, 1), |byte| byte[0] ^= 1);
        }
        let drive = Drive::new(image);
        let now = Timestamp {
            seconds: 1_900_000_000,
            nanoseconds: 0,
        };
        let opened = open(drive.clone(), now, [1; 12]).map(drop);
        assert_eq!(opened, Err(OpenError::Refused(Refusal::Corrupted)));
        assert_eq!(drive.requests().writes, 0);
    }
}

#[test]
fn an_unmount_empties_the_log_once() {
    let mut life = Life::new(volume("list-1k"), 45);
    let file = life.files[1];
    let layout = Layout::read(&life.drive.image());
    let free = |life: &Life| {
        let image = life.drive.image();
        layout.journal.len() - read_log(&image, &layout, header(&image, &layout)).end
    };
    life.open().unwrap();
    // The commit of the unmount takes 3 blocks and leaves fewer than 132.
    for _ in 0..(free(&life) - 132) / 3 {
        life.change(file, NOTHING).unwrap();
        life.sync(SyncScope::All).unwrap();
    }
    assert!((132..135).contains(&free(&life)));
    life.change(file, NOTHING).unwrap();
    let counter = header(&life.drive.image(), &layout).counter();
    let before = life.drive.requests();
    let from = life.trace().events.len();
    life.unmount().unwrap();
    assert_eq!(life.drive.requests().flushes - before.flushes, 7);
    assert_eq!(header(&life.drive.image(), &layout).counter(), counter + 1);

    let trace = life.trace();
    audit(&trace).unwrap();
    let plan = Plan {
        from,
        ..Plan::full(0, 46)
    };
    Checker::new(&trace, Depth::Flat).all(plan).unwrap();
}

#[test]
fn a_tag_has_all_bits_of_a_block_number() {
    let mut block = [0; 1024];
    let transaction = Transaction {
        sequence: 3,
        seed: 4,
    };
    let mut descriptor = Descriptor::new(&mut block, transaction).unwrap();
    descriptor.push((9 << 32) | 5, &mut [0; 1024]).unwrap();
    descriptor.finish().unwrap();
    assert_eq!([12, 20].map(|at| be32(&block, at)), [5, 9]);
}

#[test]
fn a_takeover_writes_a_complete_header() {
    let mut image = volume("list-1k");
    let layout = Layout::read(&image);
    let at = span(layout.journal[0] * layout.block, layout.block);
    image.edit(at.clone(), |block| {
        assert_eq!(block[0x24..0x30], [0; 12]);
        // The area of fast commits and the hint for the head.
        put_be(block, 0x54, 9);
        put_be(block, 0x58, 7);
    });
    let mut life = Life::new(image, 45);
    life.open().unwrap();
    let block = life.drive.image().bytes(at.start, layout.block);
    let fields = [0x20, 0x24, 0x28, 0x2c, 0x54, 0x58].map(|field| be32(&block, field));
    assert_eq!(fields, [0, 0, 0x12, 0, 0, 0]);
    assert_eq!(block[0x50], 4);
}

#[test]
fn a_mount_renews_a_counter_from_the_limit_on() {
    let (clean, _, _) = ours("list-1k");
    let layout = Layout::read(&clean);
    let now = Timestamp {
        seconds: 1_900_000_000,
        nanoseconds: 0,
    };
    for (counter, want) in [((1 << 31) - 1, 1 << 31), (1 << 31, 0), (u32::MAX, 0)] {
        let mut image = clean.clone();
        set_counter(&mut image, counter);
        let drive = Drive::new(image);
        open(drive.clone(), now, [8; 12]).map(drop).unwrap();
        let new = header(&drive.image(), &layout);
        assert_eq!(new.counter(), want);
        assert_eq!(new.uuid[..12] == [8; 12], want == 0);
    }
}

#[test]
fn a_commit_empties_the_log_when_a_large_one_no_longer_fits() {
    let mut life = Life::new(volume("list-1k"), 41);
    life.open().unwrap();
    let layout = Layout::read(&life.drive.image());
    let start = header(&life.drive.image(), &layout);
    assert_eq!(layout.journal.len(), 1024);
    // Each of these commits takes three blocks. The log starts at block 1.
    let mut commits = 0;
    while header(&life.drive.image(), &layout) == start {
        life.change(life.files[0], NOTHING).unwrap();
        life.sync(SyncScope::All).unwrap();
        commits += 1;
    }
    // One commit earlier, the next free block was 892, and 132 were left.
    assert_eq!(commits, (892 - 1) / 3 + 1);
    life.unmount().unwrap();
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Last {
    Synced,
    Running,
}

/// Fills the memory with changes. The last one is in the log or not.
fn full_memory(last: Last) -> Life {
    let (mut life, files) = many_files();
    life.open().unwrap();
    let layout = Layout::read(&life.drive.image());
    let start = header(&life.drive.image(), &layout);

    life.change_together(&files[..48]).unwrap();
    life.change_together(&files[48..80]).unwrap();
    // 80 of 128 blocks are used, so the largest operation still fits.
    life.change_together(&files[80..128]).unwrap();
    assert_eq!(life.volume.as_ref().unwrap().waiting().changes, 128);
    life.sync(SyncScope::All).unwrap();
    life.change_together(&files[128..176]).unwrap();
    life.change_together(&files[176..208]).unwrap();
    life.sync(SyncScope::All).unwrap();
    // 208 of 256 blocks are used, so the largest operation still fits.
    life.change_together(&files[208..209]).unwrap();
    let waiting = |life: &Life| {
        life.volume
            .as_ref()
            .unwrap()
            .reader
            .device
            .changed
            .waiting()
    };
    assert_eq!(waiting(&life), 209);
    assert_eq!(header(&life.drive.image(), &layout), start);
    if last == Last::Synced {
        life.sync(SyncScope::All).unwrap();
    }

    life.change_together(&files[..1]).unwrap();
    assert_eq!(waiting(&life), 1);
    let end = header(&life.drive.image(), &layout);
    assert_eq!(end.counter(), start.counter() + 1);

    life
}

#[test]
fn full_memory_empties_the_log() {
    // After a sync there is nothing to commit, and an empty transaction would
    // make the log invalid.
    for last in [Last::Synced, Last::Running] {
        let trace = full_memory(last).trace();
        audit(&trace).unwrap();
        // The changes before it are like those of a full log.
        let plan = Plan {
            from: trace.events.len() - 230,
            stride: 23,
            ..Plan::full(0, 42)
        };
        Checker::new(&trace, Depth::Flat).all(plan).unwrap();
    }
}
