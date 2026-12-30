//! Files that wait to be shortened or removed, cut at every write.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::audit::audit;
use super::bytes::{le32, put_be};
use super::cuts::Plan;
use super::disk::{Image, span};
use super::files::{
    Attributes, Extent, Plant, Shape, free_blocks, number_of, orphan_volume, plant, plant_tree,
    seal_record, settle, wide_volume,
};
use super::journal;
use super::life::{Life, Trace};
use super::recovery::{Checker, Counts, Depth};
use super::std::eprintln;
use super::walk::{Layout, walk};
use crate::InodeId;

/// How often a trace makes its steps durable.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Pace {
    /// After each step, so that every cut finds the work half done.
    EachStep,
    /// At random, with checkpoints, so that steps share transactions.
    Mixed,
}

pub(super) struct Script {
    pub(super) life: Life,
    pace: Pace,
    scribbled: usize,
}

impl Script {
    fn new(name: &str, (pace, stream): (Pace, u64)) -> Self {
        Self::on(orphan_volume(name), (pace, stream))
    }

    pub(super) fn on(image: Image, (pace, stream): (Pace, u64)) -> Self {
        let mut life = Life::new(image, stream);
        life.open().unwrap();

        Self {
            life,
            pace,
            scribbled: 0,
        }
    }

    /// Follows every step. The new bytes in freed blocks show each block that
    /// is used too early.
    pub(super) fn pause(&mut self) {
        self.scribbled += self.life.scribble(2);
        let durable = match self.pace {
            Pace::EachStep => true,
            Pace::Mixed => self.life.random.below(3) == 0,
        };
        if durable {
            self.life.sync(SyncScope::All).unwrap();
        }
        if self.life.random.below(6) == 0 {
            self.life.sync(SyncScope::All).unwrap();
            self.life.volume.as_mut().unwrap().checkpoint().unwrap();
        }
        self.scribbled += self.life.scribble(2);
    }

    pub(super) fn unlink(&mut self, name: &str, usage: Usage) -> InodeId {
        let id = self.life.unlink(name, usage).unwrap();
        self.pause();

        id
    }

    pub(super) fn release(&mut self, id: InodeId) {
        while self.life.release(id).unwrap() == Progress::More {
            self.pause();
        }
        self.pause();
    }

    pub(super) fn remove(&mut self, name: &str) {
        let id = self.unlink(name, Usage::Unused);
        self.release(id);
    }

    fn shorten(&mut self, id: InodeId, blocks: usize) {
        self.life.shorten(id, blocks).unwrap();
        self.pause();
    }

    pub(super) fn shorten_to(&mut self, id: InodeId, size: usize) {
        self.life.shorten_to(id, size as u64).unwrap();
        self.pause();
    }

    /// Shortens to an end inside a block, with this many whole blocks before it.
    fn cut_inside(&mut self, name: &str, blocks: usize) {
        let id = self.life.planted(name);
        let size = blocks * self.life.layout().block + 100;
        self.shorten_to(id, size);
        self.finish(id);
    }

    fn finish(&mut self, id: InodeId) {
        while self.life.go_on(id).unwrap() == Progress::More {
            self.pause();
        }
        self.pause();
    }

    fn cut(&mut self, name: &str, blocks: usize) {
        let id = self.life.planted(name);
        self.shorten(id, blocks);
        self.finish(id);
    }

    pub(super) fn remount(&mut self) {
        self.life.unmount().unwrap();
        self.life.open().unwrap();
    }
}

/// A file with each depth of its tree, one after the other.
fn removals(name: &str) -> Trace {
    let mut script = Script::new(name, (Pace::EachStep, 91));
    for name in ["flat", "one", "two", "three"] {
        script.remove(name);
    }
    script.life.unmount().unwrap();
    assert!(script.scribbled > 20);

    script.life.trace()
}

/// Attribute blocks, and every kind of inode.
fn kinds(name: &str) -> Trace {
    let mut script = Script::new(name, (Pace::EachStep, 99));
    for name in ["alone", "share1", "share2", "share3", "share4", "empty"] {
        script.remove(name);
    }
    for name in ["dir", "link", "inline", "pipe"] {
        script.remove(name);
    }
    script.life.unmount().unwrap();

    script.life.trace()
}

fn shortenings(name: &str) -> Trace {
    let mut script = Script::new(name, (Pace::EachStep, 92));
    // Behind an extent, into the hole before one, and to nothing.
    for (name, blocks) in [("cut0", 6), ("cut1", 4), ("cut2", 3), ("cut3", 0)] {
        script.cut(name, blocks);
    }
    // Into an unwritten extent behind the border of its groups, again in front
    // of that border, and into a written one.
    for blocks in [7, 6, 1] {
        script.cut_inside("long0", blocks);
    }
    for blocks in [6, 2] {
        script.cut_inside("long1", blocks);
    }
    // Into the last extent, then below 4 GiB into the hole.
    let block = script.life.layout().block;
    for blocks in [(5 << 30) / block + 1, (1 << 30) / block] {
        script.cut_inside("big", blocks);
    }
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Files that wait for both reasons, in both orders, and several at one time.
fn both(name: &str) -> Trace {
    let mut script = Script::new(name, (Pace::Mixed, 93));
    for (name, blocks) in [("both0", 1), ("both1", 2), ("both2", 5), ("both3", 1)] {
        let id = script.life.planted(name);
        script.shorten(id, blocks);
        assert_eq!(script.unlink(name, Usage::InUse), id);
        script.finish(id);
        script.release(id);
    }
    for (name, blocks) in [("long0", 7), ("long1", 2)] {
        script.cut_inside(name, blocks);
        let id = script.life.planted(name);
        script.shorten_to(id, script.life.layout().block + 1);
        assert_eq!(script.unlink(name, Usage::InUse), id);
        script.finish(id);
        script.release(id);
    }
    let names = ["two", "cut3", "twice", "tail"];
    let ids = names.map(|name| script.unlink(name, Usage::InUse));
    for (id, blocks) in ids.into_iter().zip([20, 0, 1, 0]) {
        script.shorten(id, blocks);
    }
    let cut = script.life.planted("cut2");
    script.shorten(cut, 1);
    // The middle, the end, and the start of the list.
    for index in [1, 0, 3] {
        script.release(ids[index]);
    }
    script.finish(cut);
    script.release(ids[2]);

    script.life.trace()
}

/// Unmounts and mounts while files wait.
fn unmounts(name: &str) -> Trace {
    let mut script = Script::new(name, (Pace::Mixed, 94));
    let id = script.life.planted("cut3");
    script.shorten(id, 0);
    assert_eq!(script.life.go_on(id), Ok(Progress::More));
    script.remount();
    let id = script.unlink("two", Usage::InUse);
    assert_eq!(script.life.release(id), Ok(Progress::More));
    script.unlink("share1", Usage::InUse);
    script.unlink("dir", Usage::Unused);
    script.remount();
    let id = script.life.planted("cut2");
    script.shorten(id, 0);
    script.life.unmount().unwrap();

    script.life.trace()
}

/// A few files with several steps each, for the planted mistakes.
pub(super) fn short_orphans(name: &str) -> Result<(), String> {
    let mut script = Script::new(name, (Pace::EachStep, 97));
    // The change of the size and the first new bytes share a transaction.
    let id = script.life.planted("cut1");
    script.life.shorten(id, 1).unwrap();
    assert_eq!(script.life.go_on(id), Ok(Progress::Done));
    script.life.scribble(4);
    script.pause();
    script.cut("cut2", 0);
    for blocks in [7, 1] {
        script.cut_inside("long0", blocks);
    }
    for name in ["share1", "dir", "both1"] {
        let id = script.life.planted(name);
        if name == "both1" {
            script.shorten(id, 2);
        }
        script.unlink(name, Usage::InUse);
        script.release(id);
    }
    let id = script.life.planted("cut3");
    script.shorten(id, 0);
    script
        .life
        .unmount()
        .map_err(|error| format!("{error:?}"))?;
    script
        .life
        .open()
        .map_err(|error| format!("a mount after orphans: {error:?}"))?;
    script
        .life
        .unmount()
        .map_err(|error| format!("{error:?}"))?;
    let trace = script.life.trace();
    audit(&trace)?;

    Checker::new(&trace, Depth::Flat)
        .all(Plan::full(20, 98))
        .map(drop)
}

/// One mount that finishes many files, then an unmount.
fn cleanup(name: &str) -> Trace {
    let mut life = Life::new(orphan_volume(name), 95);
    life.open().unwrap();
    waiting_files(&mut life);
    life.sync(SyncScope::All).unwrap();

    finish(&life)
}

/// The same when the header says with start 0 that there is nothing to replay.
pub(super) fn cleanup_at_start_zero(name: &str) -> Trace {
    let mut life = Life::new(orphan_volume(name), 95);
    life.open().unwrap();
    waiting_files(&mut life);
    life.unmount().unwrap();
    let layout = Layout::read(&life.drive.image());
    life.drive.edit(|image| {
        assert_eq!(journal::header(image, &layout).start, 1);
        let superblock = image.bytes(1024, 1024);
        let header = span(layout.journal[0] * layout.block, layout.block);
        image.edit(header, |block| {
            put_be(block, 0x1c, 0);
            journal::mark_header(block, &superblock);
        });
    });

    finish(&life)
}

/// Mounts the disk of another life.
fn finish(life: &Life) -> Trace {
    let tree = life.tree().clone();
    let area = life.area.clone();
    let mut life = Life::with_tree(life.drive.image().flatten(), tree, 96);
    life.area = area;
    life.open().unwrap();
    life.unmount().unwrap();

    life.trace()
}

/// One step takes blocks from 16 groups at most. The first extent of this file
/// lies over a border, and the step ends in the middle of it.
fn wide(name: &str) -> Trace {
    let mut image = wide_volume(name, 20);
    plant(
        &mut image,
        &[Plant {
            name: "wide",
            mode: 0o100_644,
            depth: 0,
            leaves: &[],
            attributes: Attributes::None,
        }],
    );
    let layout = Layout::read(&image);
    let free = free_blocks(&image);
    let border = layout.first + 18 * layout.per_group;
    let mut runs = vec![Extent {
        logical: 0,
        physical: border - 6,
        length: 10,
        unwritten: true,
    }];
    // The groups of the first extent come last.
    let groups = (0..layout.groups).filter(|group| ![17, 18].contains(group));
    let places: Vec<usize> = groups
        .filter_map(|group| {
            let start = layout.first + group * layout.per_group;
            let mut own = free.iter().copied();
            own.find(|block| (start..start + layout.per_group).contains(block))
        })
        .collect();
    runs.extend(
        (12..)
            .zip(&places[..14])
            .map(|(logical, &physical)| Extent {
                logical,
                physical,
                length: 1,
                unwritten: false,
            }),
    );
    let number = number_of(&image, "lost+found/wide");
    let shape = Shape {
        runs: &runs,
        runs_per_leaf: runs.len(),
        fanout: 1,
        depth: 1,
        free: &[border - 10],
    };
    plant_tree(&mut image, number, &shape);
    settle(&mut image);

    let mut script = Script::on(image.flatten(), (Pace::EachStep, 102));
    let id = script.life.planted("wide");
    script.shorten_to(id, 3 * layout.block + 1);
    let before = script.life.volume.as_ref().unwrap().stats().free_blocks;
    assert_eq!(script.life.go_on(id), Ok(Progress::More));
    let after = script.life.volume.as_ref().unwrap().stats().free_blocks;
    // 14 single blocks, and those of the extent behind the border.
    assert_eq!(after - before, 14 + 4);
    script.pause();
    script.finish(id);
    script.life.unmount().unwrap();

    script.life.trace()
}

/// Leaves one file of each kind waiting.
pub(super) fn waiting_files(life: &mut Life) {
    for (name, blocks) in [("cut1", 1), ("cut2", 0), ("both0", 0)] {
        let id = life.planted(name);
        life.shorten(id, blocks).unwrap();
    }
    let block = life.layout().block as u64;
    for (name, blocks) in [("long0", 7), ("long1", 1)] {
        life.shorten_to(life.planted(name), blocks * block + 100)
            .unwrap();
    }
    for name in ["both0", "three", "alone", "share1", "dir", "link", "pipe"] {
        life.unlink(name, Usage::Unused).unwrap();
    }
}

pub(super) type Traced = fn(&str) -> Trace;

/// Each trace on volumes with both forms of orphans, and both block sizes for
/// each form. The form does not matter for the last one.
pub(super) const TRACES: [(&str, Traced, &[&str]); 8] = [
    ("removals", removals, &["list-1k", "file-4k"]),
    ("shortenings", shortenings, &["list-4k", "file-1k"]),
    ("both", both, &["list-1k", "file-4k"]),
    ("unmounts", unmounts, &["list-4k", "file-1k"]),
    ("cleanup", cleanup, &["list-1k", "file-4k"]),
    ("kinds", kinds, &["list-1k", "file-4k"]),
    (
        "cleanup-at-start-zero",
        cleanup_at_start_zero,
        &["list-4k", "file-1k"],
    ),
    ("wide", wide, &["list-4k"]),
];

pub(super) fn legal(trace: &Trace, plan: Plan) -> Result<Counts, String> {
    audit(trace)?;

    Checker::new(trace, Depth::Sample).all(plan)
}

/// Checks the trace with this number on one of its volumes.
fn every_cut_is_legal(index: usize, volume: usize) {
    let (kind, traced, names) = TRACES[index];
    let name = names[volume];
    let trace = traced(name);
    let counts = legal(&trace, Plan::full(60, index as u64)).unwrap_or_else(|error| {
        panic!("{kind} on {name}: {error}");
    });
    eprintln!(
        "{kind} on {name}: {} states, {} events, {counts:?}",
        trace.states.len(),
        trace.events.len()
    );
}

#[test]
fn removals_end_after_every_cut_with_a_list() {
    every_cut_is_legal(0, 0);
}

#[test]
fn removals_end_after_every_cut_with_an_orphan_file() {
    every_cut_is_legal(0, 1);
}

#[test]
fn shortenings_end_after_every_cut_with_a_list() {
    every_cut_is_legal(1, 0);
}

#[test]
fn shortenings_end_after_every_cut_with_an_orphan_file() {
    every_cut_is_legal(1, 1);
}

#[test]
fn files_with_both_reasons_end_after_every_cut_with_a_list() {
    every_cut_is_legal(2, 0);
}

#[test]
fn files_with_both_reasons_end_after_every_cut_with_an_orphan_file() {
    every_cut_is_legal(2, 1);
}

#[test]
fn unmounts_leave_orphans_that_every_cut_finishes_with_a_list() {
    every_cut_is_legal(3, 0);
}

#[test]
fn unmounts_leave_orphans_that_every_cut_finishes_with_an_orphan_file() {
    every_cut_is_legal(3, 1);
}

#[test]
fn a_mount_that_finishes_orphans_can_be_cut_with_a_list() {
    every_cut_is_legal(4, 0);
}

#[test]
fn a_mount_that_finishes_orphans_can_be_cut_with_an_orphan_file() {
    every_cut_is_legal(4, 1);
}

#[test]
fn every_kind_of_inode_ends_after_every_cut_with_a_list() {
    every_cut_is_legal(5, 0);
}

#[test]
fn every_kind_of_inode_ends_after_every_cut_with_an_orphan_file() {
    every_cut_is_legal(5, 1);
}

#[test]
fn a_mount_finishes_orphans_with_an_empty_journal_and_a_list() {
    every_cut_is_legal(6, 0);
}

#[test]
fn a_mount_finishes_orphans_with_an_empty_journal_and_an_orphan_file() {
    every_cut_is_legal(6, 1);
}

#[test]
fn a_step_that_ends_inside_an_extent_can_be_cut() {
    every_cut_is_legal(7, 0);
}

/// Bytes of a file wait for a commit. Blocks that can have an image in the log
/// wait for a checkpoint: nodes, attributes, and blocks of a directory.
#[test]
fn a_freed_block_waits_as_long_as_its_contents_need() {
    for (name, data, metadata) in [
        ("one", 8, 3),
        ("link", 1, 0),
        ("dir", 0, 1),
        ("alone", 0, 1),
    ] {
        let image = orphan_volume("list-1k");
        let walked = walk(&image).unwrap();
        let mut script = Script::new("list-1k", (Pace::Mixed, 100));
        let number = script.life.planted(name).number.0;
        let blocks: Vec<_> = (0_u64..)
            .zip(&walked.owners)
            .filter(|(_, owner)| **owner == Some(number))
            .map(|(block, _)| block)
            .collect();
        assert_eq!(blocks.len(), data + metadata, "{name}");
        let count = |life: &Life| {
            let space = &life.volume.as_ref().unwrap().space;
            let waits = |block: &&u64| space.waits(&(**block..**block + 1)).is_some();
            blocks.iter().filter(waits).count()
        };

        let id = script.life.unlink(name, Usage::Unused).unwrap();
        assert_eq!(count(&script.life), 0);
        while script.life.release(id).unwrap() == Progress::More {}
        assert_eq!(count(&script.life), data + metadata, "{name}");
        script.life.sync(SyncScope::All).unwrap();
        assert_eq!(count(&script.life), metadata, "{name}");
        script.life.volume.as_mut().unwrap().checkpoint().unwrap();
        assert_eq!(count(&script.life), 0, "{name}");
        // The counts are right before any mount or unmount adds them up.
        let after = script.life.drive.image();
        assert!(walk(&after).unwrap().in_use);
        // The generation, the extra size, and the checksum stay.
        let layout = script.life.layout();
        let old = layout.record(&image, number);
        let new = layout.record(&after, number);
        let mut want = vec![0; new.len()];
        for field in [0x64..0x68, 0x80..0x82] {
            want[field.clone()].copy_from_slice(&old[field]);
        }
        seal_record(layout, number, &mut want);
        assert!(new == want && le32(&new, 0x64) != 0, "{name}");
    }
}
