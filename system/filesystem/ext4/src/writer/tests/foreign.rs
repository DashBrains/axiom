//! Another system that uses the volume between two lives of ours, and leaves
//! what it leaves after a crash.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::OpenError;
use super::super::volume::SyncScope;
use super::bytes::{be32, crc, le16, le32, put_be, put16, put32};
use super::cuts::{Kind, Plan, each};
use super::disk::{Drive, Image, span};
use super::files::{change_superblock, volume};
use super::journal::{self, Number, Writer, header, read_log, seal_header};
use super::life::{Life, NOTHING, open};
use super::walk::{Layout, walk};
use crate::Timestamp;
use crate::journal::Refusal;

const NOW: Timestamp = Timestamp {
    seconds: 1_900_000_000,
    nanoseconds: 1,
};

fn try_open(image: &Image) -> Result<(), OpenError> {
    open(Drive::new(image.clone()), NOW, [9; 12]).map(drop)
}

/// The volume must be refused without a single write.
fn refused(image: &Image, want: Refusal) -> Result<(), String> {
    let drive = Drive::new(image.clone());
    let error = open(drive.clone(), NOW, [9; 12]).map(drop);
    if error != Err(OpenError::Refused(want)) {
        return Err(alloc::format!("{error:?} instead of {want:?}"));
    }
    if drive.requests().writes != 0 {
        return Err("a refused volume was written".into());
    }

    Ok(())
}

/// What a mount does to the superblock: times, a count, and the flags.
fn mount_superblock(image: &mut Image) {
    change_superblock(image, |sb| {
        put32(sb, 0x2c, 1_720_000_000);
        put32(sb, 0x30, 1_720_000_000);
        let count = le16(sb, 0x34) + 1;
        put16(sb, 0x34, count);
        set_flags(sb);
    });
}

fn set_flags(sb: &mut [u8]) {
    let flags = le32(sb, 0x60) | 4;
    put32(sb, 0x60, flags);
    if le32(sb, 0x5c) & 0x1000 != 0 {
        let flags = le32(sb, 0x64) | 0x10000;
        put32(sb, 0x64, flags);
    }
}

fn clear_flags(sb: &mut [u8]) {
    let flags = le32(sb, 0x60) & !4;
    put32(sb, 0x60, flags);
    let flags = le32(sb, 0x64) & !0x10000;
    put32(sb, 0x64, flags);
}

/// Changes the header like a system that does not know our mark.
fn change_header(image: &mut Image, layout: &Layout, change: impl FnOnce(&mut [u8])) {
    image.edit(
        span(layout.journal[0] * layout.block, layout.block),
        |block| {
            change(block);
            seal_header(block);
        },
    );
}

/// Appends one transaction to whatever is in the log.
fn append(image: &mut Image, layout: &Layout, commit: Option<Writer>) {
    let header = header(image, layout);
    let log = read_log(image, layout, header);
    let done = u32::try_from(log.done.len()).unwrap();
    let number = Number {
        seed: header.seed(),
        sequence: header.sequence.wrapping_add(done),
    };
    let target = layout.record_at(2) / layout.block;
    let mut bytes = image.bytes(target * layout.block, layout.block);
    bytes[layout.record_at(2) % layout.block + 1] ^= 1;
    let mut records = journal::open_transaction(number, &[(target, bytes)]);
    if let Some(writer) = commit {
        records.push(journal::commit_block(layout.block, number, writer));
    }
    for (index, record) in records.iter().enumerate() {
        image.write(layout.journal[log.end + index] * layout.block, record);
    }
}

/// A clean volume of ours, and one that was cut while it was in use.
fn ours(name: &str) -> [Image; 2] {
    let mut life = Life::new(volume(name), 21);
    life.open().unwrap();
    let file = life.files[1];
    life.change(file, NOTHING).unwrap();
    life.sync(SyncScope::All).unwrap();
    let active = life.drive.image();
    life.unmount().unwrap();

    [life.drive.image(), active]
}

/// Every disk that another system leaves behind and that only it can recover.
fn dirty_disks(name: &str) -> Vec<(&'static str, Image)> {
    let [clean, active] = ours(name);
    let layout = Layout::read(&clean);
    let mut disks = Vec::new();

    // A crash right after a mount. The header is as we left it.
    let mut disk = clean.clone();
    mount_superblock(&mut disk);
    disks.push(("flags after a clean unmount", disk));

    // It used the volume and crashed. Its first transaction is open, then done.
    for (name, commit) in [
        ("an open transaction", None),
        ("a finished transaction", Some(Writer::Other)),
    ] {
        let mut disk = clean.clone();
        mount_superblock(&mut disk);
        change_header(&mut disk, &layout, |header| put_be(header, 0x1c, 1));
        append(&mut disk, &layout, commit);
        disks.push((name, disk));
    }
    // A tool replays that log by the rules of the format alone.
    let open = &disks[1].1;
    assert!(
        read_log(open, &layout, header(open, &layout))
            .done
            .is_empty(),
        "our flag transaction completes the open one"
    );

    // A tool added a transaction to our log. Start and sequence stay equal.
    let mut disk = active.clone();
    append(&mut disk, &layout, Some(Writer::Other));
    disks.push(("a transaction in our log", disk.clone()));
    mount_superblock(&mut disk);
    disks.push(("a transaction in our log and a new superblock", disk));

    // A recovery that was allowed to write nothing but the header.
    let mut disk = active.clone();
    change_header(&mut disk, &layout, |header| {
        put_be(header, 0x1c, 0);
        let next = be32(header, 0x18) + 5;
        put_be(header, 0x18, next);
    });
    disks.push(("an emptied log with our flags", disk));

    // State bit 0x4, on a clean volume and on one that needs recovery.
    for (name, image) in [("orphans, clean", clean), ("orphans, in use", active)] {
        let mut disk = image;
        change_superblock(&mut disk, |sb| {
            let state = le16(sb, 0x3a) | 4;
            put16(sb, 0x3a, state);
        });
        disks.push((name, disk));
    }

    disks
}

pub(super) fn dirty_disks_are_refused(name: &str) -> Result<(), String> {
    for (what, disk) in dirty_disks(name) {
        refused(&disk, Refusal::NeedsRecovery)
            .map_err(|error| alloc::format!("{what}: {error}"))?;
    }

    Ok(())
}

#[test]
fn a_volume_that_another_system_left_dirty_is_refused() {
    for name in ["list-1k", "file-1k", "list-4k", "file-4k"] {
        dirty_disks_are_refused(name).unwrap();
    }
}

/// What the other system wrote as free counts.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Totals {
    Right,
    /// After a crash that it recovered.
    Wrong,
}

/// Another system mounts, changes the volume through its own log, and unmounts.
fn clean_life_of_another(image: &mut Image, totals: Totals) {
    let layout = Layout::read(image);
    mount_superblock(image);
    // Its log goes round, and its numbers go on from ours.
    let mut sequence = header(image, &layout).sequence;
    let seed = header(image, &layout).seed();
    let size = layout.block;
    for place in (1..layout.journal.len() - 3).step_by(3) {
        let number = Number { seed, sequence };
        let mut records = journal::open_transaction(number, &[(1, vec![0x11; size])]);
        records.push(journal::commit_block(size, number, Writer::Other));
        for (index, record) in records.iter().enumerate() {
            image.write(layout.journal[place + index] * size, record);
        }
        sequence = sequence.wrapping_add(1);
    }
    change_header(image, &layout, |header| {
        put_be(header, 0x18, sequence);
        put_be(header, 0x1c, 0);
        // Its hint for the next head.
        put_be(header, 0x58, 7);
    });
    change_superblock(image, |sb| {
        clear_flags(sb);
        if totals == Totals::Wrong {
            put32(sb, 0x0c, 1);
            put32(sb, 0x10, 1);
        }
    });
}

/// Our life, one of another system, and ours again, cut at every write.
pub(super) fn takeover(name: &str, totals: Totals) -> Life {
    let [mut image, _] = ours(name);
    let tree = walk(&image).unwrap().tree;
    clean_life_of_another(&mut image, totals);
    let mut life = Life::with_tree(image, tree, 22);
    life.open().unwrap();
    let file = life.any_file();
    life.change(file, NOTHING).unwrap();
    life.sync(SyncScope::All).unwrap();
    life.unmount().unwrap();

    life
}

pub(super) fn every_cut_of_a_takeover_is_legal(name: &str) -> Result<(), String> {
    use super::audit::audit;
    use super::recovery::{Checker, Depth};

    let trace = takeover(name, Totals::Wrong).trace();
    audit(&trace)?;

    Checker::new(&trace, Depth::Deep)
        .all(Plan::full(40, 23))
        .map(drop)
}

#[test]
fn a_volume_that_another_system_used_is_taken_over_at_any_cut() {
    for name in ["list-1k", "file-4k"] {
        every_cut_of_a_takeover_is_legal(name).unwrap();
    }
}

#[test]
fn no_cut_of_ours_can_be_opened_after_another_system_mounted_it() {
    let mut life = Life::new(volume("file-1k"), 24);
    life.open().unwrap();
    let file = life.files[1];
    life.change(file, NOTHING).unwrap();
    life.sync(SyncScope::All).unwrap();
    life.unmount().unwrap();
    let trace = life.trace();
    let mut checked = 0;
    each(&trace, Plan::full(0, 0), &mut |cut| {
        // It refuses a torn superblock, and it takes over a clean volume.
        if cut.torn || !matches!(cut.kind, Kind::None | Kind::All) {
            return Ok(());
        }
        let mut image = cut.image.clone();
        mount_superblock(&mut image);
        checked += 1;

        refused(&image, Refusal::NeedsRecovery)
    })
    .unwrap();
    assert!(checked > 20);
}

#[test]
fn a_volume_with_errors_is_refused_before_all_else() {
    for mut image in ours("file-1k") {
        mount_superblock(&mut image);
        change_superblock(&mut image, |sb| {
            let state = le16(sb, 0x3a) | 2;
            put16(sb, 0x3a, state);
        });
        assert_eq!(refused(&image, Refusal::HasErrors), Ok(()));
    }
}

#[test]
fn the_checks_of_these_tests_accept_our_own_disks() {
    for image in ours("list-4k") {
        assert_eq!(try_open(&image), Ok(()));
        let sb = image.bytes(1024, 1024);
        assert_eq!(crc(u32::MAX, &sb[..0x3fc]), le32(&sb, 0x3fc));
    }
}
