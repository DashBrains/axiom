//! Opens a volume after a power cut and checks what it finds.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::volume::SyncScope;
use super::audit::audit;
use super::cuts::{self, Cut, Kind, Plan};
use super::disk::{Event, Image, SECTOR};
use super::history::Found;
use super::journal::{self, Header, Number, Writer};
use super::life::{Life, Trace, is_scribble};
use super::walk::{Layout, Tree, walk};

/// Recovers the cuts of one trace.
pub(super) struct Checker<'a> {
    trace: &'a Trace,
    layout: Layout,
    /// The headers that emptied the log, each with its event.
    logs: Vec<(usize, Header)>,
    depth: Depth,
    known: BTreeMap<u64, Rc<Found>>,
    trees: BTreeMap<u64, Rc<Found>>,
    pub(super) counts: Counts,
}

/// What follows a recovery that is right.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Depth {
    /// Every tenth recovery is cut again, with the first commit after it. So is
    /// each one that starts with a torn superblock or that must renew the UUID. Old records go to the next
    /// place in the log of every fifth disk.
    Deep,
    /// The same for every eightieth recovery, some with a torn superblock, and
    /// every fortieth disk.
    Sample,
    Flat,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Counts {
    /// All cuts, and those that gave another disk than an earlier one.
    pub(super) cuts: usize,
    pub(super) disks: usize,
    /// The recoveries that were cut again, and the disks that this gave.
    pub(super) recoveries: usize,
    pub(super) again: usize,
    pub(super) old_records: usize,
    pub(super) kinds: BTreeMap<Kind, usize>,
}

impl Counts {
    pub(super) fn add(&mut self, other: &Self) {
        self.cuts += other.cuts;
        self.disks += other.disks;
        self.recoveries += other.recoveries;
        self.again += other.again;
        self.old_records += other.old_records;
        for (&kind, count) in &other.kinds {
            *self.kinds.entry(kind).or_default() += count;
        }
    }
}

impl<'a> Checker<'a> {
    pub(super) fn new(trace: &'a Trace, depth: Depth) -> Self {
        let layout = Layout::read(&trace.base);
        Self {
            trace,
            logs: logs(trace, &layout),
            layout,
            depth,
            known: BTreeMap::new(),
            trees: BTreeMap::new(),
            counts: Counts::default(),
        }
    }

    pub(super) fn all(mut self, plan: Plan) -> Result<Counts, String> {
        cuts::each(self.trace, plan, &mut |cut| self.check(cut))?;

        Ok(self.counts)
    }

    fn check(&mut self, cut: &Cut<'_>) -> Result<(), String> {
        self.counts.cuts += 1;
        *self.counts.kinds.entry(cut.kind).or_default() += 1;
        let key = cut.image.fingerprint(|_| true);
        let tree = if let Some(tree) = self.known.get(&key) {
            tree.clone()
        } else {
            self.counts.disks += 1;
            let tree = self
                .recover(cut)
                .map_err(|error| format!("{}: {error}", describe(cut)))?;
            self.known.insert(key, tree.clone());
            tree
        };

        let states = &self.trace.states;
        if !self.trace.history.allows((states, cut), &tree) {
            let found = states.iter().position(|state| *state == tree.tree);
            return Err(format!("{}: found state {found:?}", describe(cut)));
        }

        Ok(())
    }

    fn recover(&mut self, cut: &Cut<'_>) -> Result<Rc<Found>, String> {
        let image = cut.image;
        let mut life = open(image)?;
        life.unmount()
            .map_err(|error| format!("unmount: {error:?}"))?;
        let after = life.drive.image();
        self.unchanged_elsewhere(image, &after)?;
        let layout = &self.layout;
        let key = after.fingerprint(|offset| layout.log_place(offset).is_none());
        let tree = if let Some(tree) = self.trees.get(&key) {
            tree.clone()
        } else {
            let walked = walk(&after)?;
            if walked.in_use {
                return Err("the volume is not clean".into());
            }
            let tree = Rc::new(self.trace.history.found(&after, walked));
            self.trees.insert(key, tree.clone());
            tree
        };
        let (cuts, torn, records) = match self.depth {
            Depth::Deep => (10, 1, 5),
            Depth::Sample => (80, 16, 40),
            Depth::Flat => return Ok(tree),
        };
        let renews = journal::header(image, &self.layout).counter() >= 1 << 31;
        let disks = self.counts.disks;
        if (cut.torn && disks.is_multiple_of(torn)) || renews || disks % cuts == 1 {
            self.again(image, &tree.tree)?;
        }
        if disks % records == 2 {
            self.old_records(cut, &tree.tree)?;
        }

        Ok(tree)
    }

    /// Cuts the recovery and the first commit after it.
    fn again(&mut self, image: &Image, tree: &Tree) -> Result<(), String> {
        let mut life = Life::with_tree(image.flatten(), tree.clone(), 11);
        life.area = self.trace.area.clone();
        life.open().map_err(|error| format!("again: {error:?}"))?;
        life.find_files();
        let file = life.any_file();
        let fields = life.any_fields(file);
        life.change(file, fields)
            .and_then(|()| life.sync(SyncScope::All))
            .and_then(|()| life.unmount())
            .map_err(|error| format!("second life: {error:?}"))?;

        let trace = life.trace();
        audit(&trace).map_err(|error| format!("recovery: {error}"))?;
        let counts = Checker::new(&trace, Depth::Flat)
            .all(Plan::full(4, 12))
            .map_err(|error| format!("second cut, {error}"))?;
        self.counts.recoveries += 1;
        self.counts.again += counts.disks;

        Ok(())
    }

    /// Puts records of the last two logs with the right number where the next
    /// transaction would go, or a commit block after an open transaction. No
    /// recovery may take them.
    fn old_records(&mut self, cut: &Cut<'_>, tree: &Tree) -> Result<(), String> {
        let layout = &self.layout;
        let image = cut.image;
        let header = journal::header(image, layout);
        let log = journal::read_log(image, layout, header);
        if header.start == 0 || log.end + 3 >= layout.journal.len() {
            return Ok(());
        }
        let done = u32::try_from(log.done.len()).unwrap();
        let current = self
            .logs
            .iter()
            .rposition(|(event, other)| {
                *event <= cut.event
                    && (other.uuid, other.sequence) == (header.uuid, header.sequence)
            })
            .unwrap();
        for (_, older) in self.logs[..current].iter().rev().take(2) {
            let number = Number {
                seed: older.seed(),
                sequence: header.sequence.wrapping_add(done),
            };
            let target = layout.inode_tables[0];
            let mut whole =
                journal::open_transaction(number, &[(target, vec![0xa5; layout.block])]);
            let commit = journal::commit_block(layout.block, number, Writer::Axiom);
            whole.push(commit.clone());
            let alone = (log.open.unwrap_or(log.end + 2), vec![commit]);
            for (place, records) in [(log.end, whole), alone] {
                let mut image = image.clone();
                for (index, record) in records.iter().enumerate() {
                    image.write(layout.journal[place + index] * layout.block, record);
                }
                let mut life = open(&image)?;
                life.unmount()
                    .map_err(|error| format!("unmount: {error:?}"))?;
                if walk(&life.drive.image())?.tree != *tree {
                    return Err(format!("a record of {older:?} came back"));
                }
                self.counts.old_records += 1;
            }
        }

        Ok(())
    }

    /// Only the journal and the metadata of files can differ from the start, and
    /// a recovery keeps what is written in freed blocks.
    fn unchanged_elsewhere(&self, before: &Image, after: &Image) -> Result<(), String> {
        let layout = &self.layout;
        let area = &self.trace.area;
        for (offset, bytes) in after.changes() {
            let free = is_scribble(&before.bytes(offset, SECTOR));
            if free && before.bytes(offset, SECTOR) != bytes {
                return Err(format!("the recovery wrote to the freed bytes at {offset}"));
            }
            let descriptors = layout.descriptor_at(0)..layout.descriptor_at(layout.groups);
            if free
                || layout.log_place(offset).is_some()
                || (1024..2048).contains(&offset)
                || descriptors.contains(&offset)
                || area.metadata.contains(&(offset / layout.block))
                || (area.writes && area.files.contains(&(offset / layout.block)))
            {
                continue;
            }
            let old = self.trace.base.bytes(offset, SECTOR);
            for index in 0..SECTOR / 256 {
                let at = index * 256;
                let used = layout
                    .in_inode_table(offset + at)
                    .is_some_and(|number| area.inodes.contains(&number));
                if !used && old[at..at + 256] != bytes[at..at + 256] {
                    return Err(format!("the bytes at {} changed", offset + at));
                }
            }
        }

        Ok(())
    }
}

fn logs(trace: &Trace, layout: &Layout) -> Vec<(usize, Header)> {
    let mut logs = vec![(0, journal::header(&trace.base, layout))];
    for (index, event) in trace.events.iter().enumerate() {
        let Event::Write { offset, data } = event else {
            continue;
        };
        if layout.log_place(*offset) == Some(0) {
            let new = journal::parse_header(data);
            let old = logs[logs.len() - 1].1;
            // The last step of a mount starts the same log.
            if new != (Header { start: 1, ..old }) || old.start == 1 {
                logs.push((index + 1, new));
            }
        }
    }

    logs
}

fn open(image: &Image) -> Result<Life, String> {
    let mut life = Life::with_tree(image.clone(), Tree::default(), 10);
    life.open().map_err(|error| format!("open: {error:?}"))?;

    Ok(life)
}

fn describe(cut: &Cut<'_>) -> String {
    let torn = if cut.torn { ", torn superblock" } else { "" };

    format!(
        "cut after event {} with {:?}{torn}, states {} to {}",
        cut.event, cut.kind, cut.low, cut.high
    )
}
