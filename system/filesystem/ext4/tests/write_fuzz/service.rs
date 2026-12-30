//! Uses a volume as a service would: it scans before each change of a name,
//! repeats calls that have more to do, and releases removed files. After each
//! call it compares what the volume says with what the call promised.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ext4::{
    Answer, Cause, Create, DirStep, Handle, Inode, InodeNumber, Kind, Link, Lookup, NewNode,
    OpenError, OpenStep, Opening, Progress, Question, ReadFrom, Remove, Rename, Reserve, ScanId,
    SetMetadata, SetSize, SyncScope, Timestamp, Unmounted, Usage, WritableVolume, WriteAt,
    WriteError, WriteStep,
};

use super::ground::{Entry, Layout, State};
use super::guard::{Device, Guard, Requests, Target};
use crate::rng::Rng;

/// The most steps of one task. The largest volume needs far fewer.
const STEPS: usize = 4096;
/// Of a commit with a checkpoint: 132 and 257 writes, and 2 flushes each. A call
/// can need both to make room, for freed blocks, and to record damage.
const COMMITS: Requests = Requests {
    // The superblock, for its counts and its flags.
    reads: 4,
    writes: 3 * (132 + 257),
    flushes: 3 * 4,
};
/// The visits of a change, the superblock, and the blocks of a file at both ends
/// of a write.
const CHANGE: Requests = Requests {
    reads: 192 + 4,
    writes: COMMITS.writes + 64,
    ..COMMITS
};
const DROP_INDEX: Requests = Requests {
    reads: 335 + 4,
    ..COMMITS
};
/// A call that changes nothing. A read has 64 visits and 64 blocks of a file.
const QUESTION: Requests = Requests {
    reads: 128,
    writes: 0,
    flushes: 0,
};
/// The volume, the journal's place, and 64 blocks of one step.
const OPENING: Requests = Requests {
    reads: 192 + 64,
    ..COMMITS
};

/// How often each call had each result.
pub(crate) type Counts = BTreeMap<(&'static str, String), usize>;

/// What the calls of a run cost at most.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Most {
    pub(crate) requests: Requests,
    pub(crate) time: Duration,
}

/// Whether the volume was damaged. A whole one has no reason to refuse most
/// calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Condition {
    Whole,
    Damaged,
}

pub(crate) struct Service {
    pub(crate) guard: Rc<RefCell<Guard>>,
    layout: Arc<Layout>,
    volume: Option<WritableVolume<Device>>,
    condition: Condition,
    rng: Rng,
    /// The names that the volume had at its last mount, and later ones.
    entries: Vec<Entry>,
    /// Inodes near the damage.
    hurt: Vec<u32>,
    /// Removed files that somebody uses.
    open: Vec<Handle>,
    /// What the last calls changed.
    touched: BTreeSet<u32>,
    now: i64,
    pub(crate) counts: Counts,
    /// Print each result.
    pub(crate) talks: bool,
    pub(crate) most: Most,
    /// Changes that were made, and calls that were refused.
    pub(crate) made: usize,
    pub(crate) refused: usize,
    pub(crate) frozen: Option<Cause>,
}

pub(crate) struct Start {
    pub(crate) layout: Arc<Layout>,
    pub(crate) state: State,
    pub(crate) condition: Condition,
    pub(crate) entries: Vec<Entry>,
    pub(crate) hurt: Vec<u32>,
    pub(crate) rng: Rng,
}

/// An error without its numbers.
fn name_of(error: impl Debug) -> String {
    format!("{error:?}")
        .chars()
        .filter(|letter| !letter.is_ascii_digit())
        .collect()
}

/// What an operation did, for the checks that follow it.
type Done = Result<(), WriteError>;

impl Service {
    pub(crate) fn new(start: Start) -> Self {
        let Start {
            layout,
            state,
            condition,
            entries,
            hurt,
            rng,
        } = start;

        Self {
            guard: Rc::new(RefCell::new(Guard::new(layout.clone(), state))),
            layout,
            volume: None,
            condition,
            rng,
            entries,
            hurt,
            open: Vec::new(),
            touched: BTreeSet::new(),
            now: 1_900_000_000,
            counts: Counts::new(),
            talks: false,
            most: Most::default(),
            made: 0,
            refused: 0,
            frozen: None,
        }
    }

    fn now(&mut self) -> Timestamp {
        self.now += 1;

        Timestamp {
            seconds: self.now,
            nanoseconds: 5,
        }
    }

    fn volume(&mut self) -> &mut WritableVolume<Device> {
        self.volume.as_mut().unwrap()
    }

    fn below(&mut self, limit: usize) -> usize {
        self.rng.below(limit)
    }

    fn count(&mut self, what: &'static str, result: String) {
        if self.talks {
            eprintln!("{what}: {result}");
        }
        *self.counts.entry((what, result)).or_default() += 1;
    }

    /// Gives a call its limits, and says what it cost.
    fn measure<T>(&mut self, limit: Requests, call: impl FnOnce(&mut Self) -> T) -> T {
        {
            let mut guard = self.guard.borrow_mut();
            guard.requests = Requests::default();
            guard.limit = limit;
        }
        let start = Instant::now();
        let result = call(self);
        self.most.time = self.most.time.max(start.elapsed());
        let used = self.guard.borrow().requests;
        let most = &mut self.most.requests;
        most.reads = most.reads.max(used.reads);
        most.writes = most.writes.max(used.writes);
        most.flushes = most.flushes.max(used.flushes);

        result
    }

    /// Opens the volume. A refused one has no change, unless a file that waits
    /// is damaged.
    pub(crate) fn open(&mut self) -> Result<(), OpenError> {
        self.guard.borrow_mut().restart();
        self.open.clear();
        let waited = !self.layout.orphans(&self.guard.borrow().state).is_empty();
        let now = self.now();
        let opened = self.steps(now);
        self.guard.borrow_mut().opened();

        let wrote = self.guard.borrow().has_written();
        match opened {
            Ok(volume) => {
                assert_eq!(volume.waiting().frozen, None);
                assert_eq!(volume.waiting().orphans, 0);
                self.count("open", "done".into());
                self.volume = Some(volume);
                self.frozen = None;
                self.entries = self.layout.entries(&self.guard.borrow().state);

                Ok(())
            }
            Err(error) => {
                assert_eq!(self.condition, Condition::Damaged, "{error:?}");
                assert_ne!(error, OpenError::Refused(ext4::Refusal::Device));
                assert!(
                    !wrote || waited && self.has_mark(),
                    "a refused volume changed: {error:?}"
                );
                self.count("open", name_of(error));

                Err(error)
            }
        }
    }

    fn steps(&mut self, now: Timestamp) -> Result<WritableVolume<Device>, OpenError> {
        let device = Device(self.guard.clone());
        let random = std::array::from_fn(|_| self.below(256).to_le_bytes()[0]);
        let mut opening = Opening::new(device, now, random)?;
        for _ in 0..STEPS {
            match self.measure(OPENING, |_| opening.step())? {
                OpenStep::More(next) => opening = next,
                OpenStep::Ready(volume) => return Ok(volume),
            }
        }
        panic!("the mount does not end");
    }

    /// True if the superblock says that the volume is damaged.
    pub(crate) fn has_mark(&self) -> bool {
        self.layout.superblock(&self.guard.borrow().state)[0x3a] & 2 != 0
    }

    /// A call that changes nothing.
    fn ask<T>(
        &mut self,
        what: &'static str,
        call: impl FnOnce(&mut WritableVolume<Device>) -> Result<T, WriteError>,
    ) -> Result<T, WriteError> {
        let before = (self.volume().stats(), self.volume().waiting());
        let result = self.measure(QUESTION, |this| call(this.volume()));
        assert_eq!(before, (self.volume().stats(), self.volume().waiting()));
        if let Err(error) = &result {
            self.check_error(*error);
            assert!(!matches!(error, WriteError::ReadOnly(_)));
            self.count(what, name_of(error));
        }

        result
    }

    /// No request fails here, and a whole volume has no damage.
    fn check_error(&self, error: WriteError) {
        assert_ne!(error, WriteError::Device);
        assert_ne!(error, WriteError::TooLarge);
        if self.condition == Condition::Whole {
            assert!(!matches!(error, WriteError::Corrupted(_)), "{error:?}");
        }
    }

    /// A call that changes the volume. If it is refused, nothing changes. If it
    /// found damage, or an earlier one did, every later change is refused.
    fn change<T>(
        &mut self,
        (what, target): (&'static str, Target),
        call: impl FnOnce(&mut WritableVolume<Device>, Timestamp) -> Result<T, WriteError>,
    ) -> Result<T, WriteError> {
        let now = self.now();
        let limit = if what == "drop index" {
            DROP_INDEX
        } else {
            CHANGE
        };
        let before = (self.volume().stats(), self.volume().waiting());
        let writes = {
            let mut guard = self.guard.borrow_mut();
            guard.target = target;
            (guard.data_writes, guard.commits)
        };
        let result = self.measure(limit, |this| call(this.volume(), now));
        self.guard.borrow_mut().target = Target::Nobody;
        let after = (self.volume().stats(), self.volume().waiting());
        let guard = self.guard.borrow();
        let commits = guard.commits - writes.1;
        let requests = guard.requests;
        let wrote_data = guard.data_writes != writes.0;
        drop(guard);

        // One operation changes at most 48 blocks.
        let first = if commits == 0 { before.1.changes } else { 0 };
        assert!(
            after.1.changes <= first + 48,
            "{what}: {before:?} {after:?}"
        );
        match &result {
            Ok(_) => {
                assert_eq!(before.1.frozen, None);
                assert_eq!(after.1.frozen, None);
                self.count(what, "done".into());
            }
            Err(error) => {
                self.check_error(*error);
                self.count(what, name_of(error));
                assert_eq!(before.0, after.0, "{what}: {error:?}");
                assert_eq!(before.1.orphans, after.1.orphans, "{what}: {error:?}");
                assert!(!wrote_data, "{what} wrote bytes before {error:?}");
                match (before.1.frozen, *error) {
                    (Some(cause), WriteError::ReadOnly(first)) => {
                        assert_eq!(cause, first);
                        assert_eq!((requests.writes, requests.flushes), (0, 0));
                    }
                    (None, WriteError::Corrupted(corruption)) => {
                        let cause = Cause::Corrupted(corruption);
                        assert_eq!(after.1.frozen, Some(cause));
                        assert!(self.has_mark(), "{what}: {error:?} left no mark");
                        self.frozen = Some(cause);
                    }
                    (None, WriteError::ReadOnly(_)) => panic!("{what}: {error:?}"),
                    (None, _) => assert_eq!(after.1.frozen, None),
                    (Some(_), _) => panic!("{what} on a frozen volume: {error:?}"),
                }
            }
        }

        result
    }

    /// Remembers what an operation that succeeded changed.
    fn name(&mut self, inodes: &[u32]) {
        self.guard.borrow_mut().name(inodes.iter().copied());
        self.touched.extend(inodes);
    }

    fn handle(&mut self, number: u32) -> Result<Handle, WriteError> {
        self.ask("handle", |volume| volume.handle(InodeNumber(number)))
    }

    fn inode(&mut self, file: Handle) -> Result<Inode, WriteError> {
        self.ask("inode", |volume| volume.inode(file))
    }

    /// An inode near the damage, or one with a name.
    fn any_number(&mut self) -> u32 {
        if !self.hurt.is_empty() && self.below(2) == 0 {
            return self.hurt[self.rng.below(self.hurt.len())];
        }
        if self.entries.is_empty() {
            return 2;
        }

        self.entries[self.rng.below(self.entries.len())].inode
    }

    /// A file that is open, or any inode.
    fn any_file(&mut self) -> Result<Handle, WriteError> {
        if !self.open.is_empty() && self.below(4) == 0 {
            return Ok(self.open[self.rng.below(self.open.len())]);
        }
        // Directories are common, and most calls want a file.
        for _ in 0..4 {
            let number = self.any_number();
            let file = self.handle(number)?;
            if self.inode(file)?.metadata().kind == Kind::File {
                return Ok(file);
            }
        }
        let number = self.any_number();

        self.handle(number)
    }

    fn any_entry(&mut self) -> Option<Entry> {
        let near: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| {
                self.hurt.contains(&entry.inode) || self.hurt.contains(&entry.directory)
            })
            .cloned()
            .collect();
        let pool = if near.is_empty() || self.below(2) == 0 {
            &self.entries
        } else {
            &near
        };
        if pool.is_empty() {
            return None;
        }

        Some(pool[self.rng.below(pool.len())].clone())
    }

    fn any_directory(&mut self) -> Result<Handle, WriteError> {
        for _ in 0..4 {
            let number = match self.below(3) {
                0 => 2,
                _ if self.entries.is_empty() => 2,
                1 => self.any_number(),
                _ => self.entries[self.rng.below(self.entries.len())].directory,
            };
            let file = self.handle(number)?;
            if self.inode(file)?.metadata().kind == Kind::Directory {
                return Ok(file);
            }
        }

        Ok(self.volume().root())
    }

    /// One of a few names, so that they meet each other.
    fn any_name(&mut self) -> Vec<u8> {
        let number = self.below(6);
        match self.below(4) {
            0 => format!("{number:->200}").into_bytes(),
            _ => format!("n{number}").into_bytes(),
        }
    }

    fn scan(
        &mut self,
        what: &'static str,
        question: Question<'_>,
    ) -> Result<(ScanId, Answer), WriteError> {
        let scan = self.ask(what, |volume| volume.scan(question))?;
        for _ in 0..STEPS {
            match self.ask(what, |volume| volume.continue_scan(scan)) {
                Ok(Answer::More) => {}
                Ok(answer) => return Ok((scan, answer)),
                Err(error) => {
                    self.end([Some(scan)]);
                    return Err(error);
                }
            }
        }
        panic!("a scan does not end");
    }

    fn end<const N: usize>(&mut self, scans: [Option<ScanId>; N]) {
        for scan in scans.into_iter().flatten() {
            self.volume().end_scan(scan).unwrap();
        }
    }

    fn look(
        &mut self,
        directory: Handle,
        name: &[u8],
    ) -> Result<Option<(InodeNumber, Kind)>, WriteError> {
        let mut from = self.inode(directory)?.dir_position(0);
        for _ in 0..STEPS {
            match self.ask("lookup", |volume| volume.lookup((directory, name), from))? {
                Lookup::Found(entry) => return Ok(Some((entry.inode, entry.kind))),
                Lookup::More(next) => from = next,
                Lookup::NotFound => return Ok(None),
            }
        }
        panic!("a lookup does not end");
    }

    fn create(&mut self) -> Done {
        let directory = self.any_directory()?;
        let name = match self.any_entry() {
            Some(entry) if self.rng.below(8) == 0 => entry.name,
            _ => self.any_name(),
        };
        let find = Question::Find {
            directory,
            name: &name,
        };
        let (scan, answer) = self.scan("find", find)?;
        if answer == Answer::MissingInIndex && self.below(4) != 0 {
            self.end([Some(scan)]);
            return self.drop_index(directory);
        }
        let long = [b'l'; 900];
        let node = match self.below(8) {
            0..4 => NewNode::File,
            4 | 5 => NewNode::Directory,
            6 => NewNode::Symlink(b"short"),
            _ => NewNode::Symlink(&long),
        };
        let target = match node {
            NewNode::Symlink(_) => Target::NewLink,
            NewNode::File | NewNode::Directory => Target::Nobody,
        };
        let reserve = self.reserve();
        let done = self.change(("create", target), |volume, now| {
            volume.create(Create {
                scan,
                node,
                mode: 0o640,
                uid: 1000,
                gid: 70_000,
                reserve,
                now,
            })
        });
        self.end([Some(scan)]);
        let file = done?;
        let number = file.id().number.0;
        self.name(&[directory.id().number.0, number]);
        self.entries.push(Entry {
            directory: directory.id().number.0,
            name: name.clone(),
            inode: number,
        });

        let kind = match node {
            NewNode::File => Kind::File,
            NewNode::Directory => Kind::Directory,
            NewNode::Symlink(target) => {
                let mut bytes = [0; 4096];
                let count = self.ask("read link", |volume| volume.read_link(file, &mut bytes))?;
                assert_eq!(&bytes[..count], target);
                Kind::Symlink
            }
        };
        let inode = self.inode(file)?;
        let metadata = inode.metadata();
        assert_eq!((metadata.kind, metadata.mode), (kind, 0o640));
        assert_eq!((metadata.uid, metadata.gid), (1000, 70_000));
        let found = self.look(directory, &name)?;
        assert_eq!(found, Some((file.id().number, kind)));

        Ok(())
    }

    fn reserve(&mut self) -> Reserve {
        [Reserve::Keep, Reserve::Use][self.below(2)]
    }

    fn link(&mut self) -> Done {
        let file = self.any_file()?;
        let directory = self.any_directory()?;
        let name = self.any_name();
        let find = Question::Find {
            directory,
            name: &name,
        };
        let (scan, _) = self.scan("find", find)?;
        let links = self.inode(file)?.metadata().links;
        let reserve = self.reserve();
        let done = self.change(("link", Target::Nobody), |volume, now| {
            volume.link(Link {
                scan,
                file,
                reserve,
                now,
            })
        });
        self.end([Some(scan)]);
        done?;
        self.name(&[directory.id().number.0, file.id().number.0]);
        self.entries.push(Entry {
            directory: directory.id().number.0,
            name: name.clone(),
            inode: file.id().number.0,
        });

        assert_eq!(
            self.inode(file)?.metadata().links,
            links.map(|links| links + 1)
        );
        let found = self.look(directory, &name)?;
        assert_eq!(found.map(|(inode, _)| inode), Some(file.id().number));

        Ok(())
    }

    /// For a directory that goes, the scan that finds it empty.
    fn emptiness(&mut self, answer: Answer) -> Result<Option<ScanId>, WriteError> {
        let Answer::Found {
            file: directory,
            kind: Kind::Directory,
        } = answer
        else {
            return Ok(None);
        };

        self.scan("empty", Question::Empty { directory })
            .map(|(scan, _)| Some(scan))
    }

    fn usage(&mut self) -> Usage {
        [Usage::InUse, Usage::Unused][self.below(2)]
    }

    fn remove(&mut self) -> Done {
        let Some(entry) = self.any_entry() else {
            return self.create();
        };
        let directory = self.handle(entry.directory)?;
        let find = Question::Find {
            directory,
            name: &entry.name,
        };
        let (scan, answer) = self.scan("find", find)?;
        let empty = match self.emptiness(answer) {
            Ok(empty) => empty,
            Err(error) => {
                self.end([Some(scan)]);
                return Err(error);
            }
        };
        let usage = self.usage();
        let done = self.change(("remove", Target::Nobody), |volume, now| {
            volume.remove(Remove {
                scan,
                empty,
                usage,
                now,
            })
        });
        self.end([Some(scan), empty]);
        let gone = done?;
        let Answer::Found { file, .. } = answer else {
            panic!("a name went that no scan found");
        };
        self.name(&[directory.id().number.0, file.id().number.0]);
        self.forget(&entry);

        assert!(gone.is_none_or(|gone| gone == file));
        self.gone(&entry, directory)?;
        self.let_go(gone, usage)
    }

    fn forget(&mut self, entry: &Entry) {
        let same = |other: &Entry| other.directory == entry.directory && other.name == entry.name;
        self.entries.retain(|other| !same(other));
    }

    /// A name that went is not found any more, unless a damaged directory had it
    /// twice.
    fn gone(&mut self, entry: &Entry, directory: Handle) -> Done {
        let found = self.look(directory, &entry.name)?;
        assert!(
            found.is_none() || self.condition == Condition::Damaged,
            "{entry:?} is still there"
        );

        Ok(())
    }

    /// Frees a file without a name now, or later.
    fn let_go(&mut self, gone: Option<Handle>, usage: Usage) -> Done {
        let Some(file) = gone else {
            return Ok(());
        };
        if usage == Usage::InUse {
            self.open.push(file);
            return Ok(());
        }

        self.release(file)
    }

    fn release(&mut self, file: Handle) -> Done {
        for _ in 0..STEPS {
            let done = self.change(("release", Target::Nobody), |volume, now| {
                volume.release(file, now)
            })?;
            self.name(&[file.id().number.0]);
            if done == Progress::Done {
                let after = self.volume().inode(file);
                assert!(after.is_err(), "{file:?} is still there");
                return Ok(());
            }
        }
        panic!("a release does not end");
    }

    fn rename(&mut self) -> Done {
        let Some(entry) = self.any_entry() else {
            return self.create();
        };
        let from = self.handle(entry.directory)?;
        let (to, name) = match self.any_entry() {
            Some(other) if self.below(3) == 0 => (self.handle(other.directory)?, other.name),
            _ => (self.any_directory()?, self.any_name()),
        };
        let find = Question::Find {
            directory: from,
            name: &entry.name,
        };
        let (old, answer) = self.scan("find", find)?;
        let find = Question::Find {
            directory: to,
            name: &name,
        };
        let mut scans = [Some(old), None, None, None];
        let ready = self.scan("find", find).and_then(|(new, replaced)| {
            scans[1] = Some(new);
            scans[2] = self.emptiness(replaced)?;
            if let Answer::Found {
                file,
                kind: Kind::Directory,
            } = answer
                && from != to
            {
                let way = Question::Ancestry {
                    moved: file,
                    target: to,
                };
                scans[3] = Some(self.scan("ancestry", way)?.0);
            }

            Ok((new, replaced))
        });
        let (new, replaced) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                self.end(scans);
                return Err(error);
            }
        };
        let usage = self.usage();
        let reserve = self.reserve();
        let done = self.change(("rename", Target::Nobody), |volume, now| {
            volume.rename(Rename {
                from: old,
                to: new,
                empty: scans[2],
                ancestry: scans[3],
                usage,
                reserve,
                now,
            })
        });
        self.end(scans);
        let gone = done?;
        let Answer::Found { file, .. } = answer else {
            panic!("a name went that no scan found");
        };
        let number = file.id().number.0;
        self.name(&[from.id().number.0, to.id().number.0, number]);
        if let Answer::Found { file: other, .. } = replaced {
            self.name(&[other.id().number.0]);
            if other == file {
                return Ok(());
            }
        }
        self.forget(&entry);
        let moved = Entry {
            directory: to.id().number.0,
            name,
            inode: number,
        };
        self.forget(&moved);
        let found = self.look(to, &moved.name)?;
        assert_eq!(found.map(|(inode, _)| inode), Some(file.id().number));
        if (from, &entry.name) != (to, &moved.name) {
            self.gone(&entry, from)?;
        }
        self.entries.push(moved);

        self.let_go(gone, usage)
    }

    fn drop_index(&mut self, directory: Handle) -> Done {
        self.change(("drop index", Target::Nobody), |volume, now| {
            volume.drop_index(directory, now)
        })?;
        self.name(&[directory.id().number.0]);

        Ok(())
    }

    fn write(&mut self) -> Done {
        let file = self.any_file()?;
        let number = file.id().number.0;
        let block = self.layout.block;
        let size = usize::try_from(self.inode(file)?.metadata().size).unwrap();
        let offset = match self.below(6) {
            0 => size,
            1 => size + self.below(20 * block),
            2 => size.saturating_sub(self.rng.below(3 * block)),
            3 => 0,
            _ => self.rng.below(size.clamp(1, 1 << 40)),
        };
        let most = [40, block, 5 * block, 66 * block][self.below(4)];
        let length = 1 + self.below(most);
        let byte = u8::try_from(1 + self.below(255)).unwrap();
        let data = vec![byte; length];
        let reserve = self.reserve();
        let offset = offset as u64;
        for _ in 0..STEPS {
            let step = self.change(("write", Target::File(number)), |volume, now| {
                volume.write(WriteAt {
                    file,
                    offset,
                    data: &data,
                    reserve,
                    now,
                })
            })?;
            self.name(&[number]);
            let WriteStep::Written(count) = step else {
                continue;
            };
            assert!((1..=length).contains(&count) && count <= 64 * block);
            let mut found = vec![0; count];
            let mut done = 0;
            while done < count {
                let at = ReadFrom {
                    file,
                    offset: offset + done as u64,
                };
                let read = self.ask("read", |volume| volume.read(at, &mut found[done..]))?;
                assert_ne!(read, 0, "the file ends in the bytes of a write");
                done += read;
            }
            if let Some(at) = found.iter().position(|&found| found != byte) {
                panic!(
                    "byte {at} of {count} at {offset} in inode {number} is {} and not {byte}",
                    found[at]
                );
            }
            return Ok(());
        }
        panic!("a write does not end");
    }

    fn set_size(&mut self) -> Done {
        let file = self.any_file()?;
        let number = file.id().number.0;
        let old = self.inode(file)?.metadata().size;
        let far = usize::try_from(old).unwrap() + 9 * self.layout.block;
        let size = match self.below(5) {
            0 => 0,
            1 => old,
            2 => old.saturating_sub(self.rng.below(5000) as u64),
            _ => self.rng.below(far) as u64,
        };
        for _ in 0..STEPS {
            let done = self.change(("set size", Target::File(number)), |volume, now| {
                volume.set_size(SetSize { file, size, now })
            })?;
            self.name(&[number]);
            // The size is the new one from the first step on, unless the file
            // still has to finish another change.
            if done == Progress::Done {
                assert_eq!(self.inode(file)?.metadata().size, size);
                return Ok(());
            }
            // Some shortenings go on later.
            if self.below(12) == 0 {
                return Ok(());
            }
        }
        panic!("a shortening does not end");
    }

    fn set_metadata(&mut self) -> Done {
        let number = self.any_number();
        let file = self.handle(number)?;
        let mode = [None, Some(0o600), Some(0o4755)][self.below(3)];
        let uid = [None, Some(77_777)][self.below(2)];
        let inode = self.change(("set metadata", Target::Nobody), |volume, now| {
            volume.set_metadata(SetMetadata {
                file,
                mode,
                uid,
                gid: None,
                accessed: Some(now),
                modified: None,
                now,
            })
        })?;
        self.name(&[number]);
        assert!(mode.is_none_or(|mode| inode.metadata().mode == mode));
        assert!(uid.is_none_or(|uid| inode.metadata().uid == uid));

        Ok(())
    }

    /// Reads near the damage. That never freezes the volume.
    fn look_around(&mut self) -> Done {
        let number = self.any_number();
        let file = self.handle(number)?;
        let inode = self.inode(file)?;
        let mut bytes = [0; 4096];
        self.ask("attribute", |volume| {
            volume.attribute((file, inode.attributes()), &mut bytes)
        })?;
        match inode.metadata().kind {
            Kind::File => {
                let offset = inode.metadata().size / 2;
                self.ask("read", |volume| {
                    volume.read(ReadFrom { file, offset }, &mut bytes)
                })?;
            }
            Kind::Directory => {
                let mut from = inode.dir_position(0);
                for _ in 0..4 {
                    match self.ask("list", |volume| volume.read_dir(file, from))? {
                        DirStep::Entry { next, .. } | DirStep::More(next) => from = next,
                        DirStep::End => break,
                    }
                }
            }
            Kind::Symlink => {
                self.ask("read link", |volume| volume.read_link(file, &mut bytes))?;
            }
            Kind::CharacterDevice | Kind::BlockDevice | Kind::Fifo | Kind::Socket => {}
        }

        Ok(())
    }

    pub(crate) fn sync(&mut self, scope: SyncScope) -> Done {
        self.change(("sync", Target::Nobody), |volume, now| {
            volume.sync(scope, now)
        })
    }

    /// One change, with everything that belongs to it.
    pub(crate) fn step(&mut self) {
        let done = match self.below(16) {
            0..3 => self.create(),
            3 => self.link(),
            4 | 5 => self.remove(),
            6 | 7 => self.rename(),
            8..11 => self.write(),
            11 | 12 => self.set_size(),
            13 => self.set_metadata(),
            _ if self.open.is_empty() => self.write(),
            _ => {
                let index = self.rng.below(self.open.len());
                let file = self.open.swap_remove(index);
                self.release(file)
            }
        };
        match done {
            Ok(()) => self.made += 1,
            Err(_) => self.refused += 1,
        }

        if self.below(4) == 0 {
            // The reason is counted, and nothing follows from it.
            let _seen = self.look_around();
        }
        match self.below(16) {
            0 | 1 => {
                let _synced = self.sync(SyncScope::Data);
            }
            2 => {
                let _synced = self.sync(SyncScope::All);
            }
            _ => {}
        }
    }

    /// What a mount must find again: the metadata of what changed, as long as it
    /// has a name.
    fn view(&mut self) -> Vec<(u32, Inode)> {
        let touched: Vec<_> = self.touched.iter().copied().collect();

        touched
            .into_iter()
            .filter_map(|number| {
                let file = self.handle(number).ok()?;
                self.inode(file).ok().map(|inode| (number, inode))
            })
            .collect()
    }

    /// Ends the mount with an unmount, or with a power cut after a sync, and
    /// opens the volume again. All that succeeded must be there.
    pub(crate) fn mount_again(&mut self) -> Result<(), OpenError> {
        if let Some(cause) = self.frozen {
            // The damage was recorded, so no later mount for writing succeeds.
            let failed = self.unmount().unwrap_err();
            assert_eq!(failed, WriteError::ReadOnly(cause));
            let refused = self.open().unwrap_err();
            assert_eq!(refused, OpenError::Refused(ext4::Refusal::HasErrors));
            return Err(refused);
        }

        let waits = self.volume().waiting().orphans > 0;
        let before = self.view();
        if self.below(2) == 0 {
            self.sync(SyncScope::All).unwrap();
            self.volume = None;
        } else {
            self.unmount().unwrap();
        }
        match self.open() {
            Ok(()) => {}
            // Only a file that waits can still show new damage.
            Err(error) => {
                assert!(waits, "{error:?} after a clean end");
                return Err(error);
            }
        }
        let after: BTreeMap<_, _> = self.view().into_iter().collect();
        for (number, before) in &before {
            let same = after.get(number).is_some_and(|after| {
                before.id() == after.id() && (waits || before.metadata() == after.metadata())
            });
            assert!(
                same,
                "inode {number}: {:?} is {:?} after a mount",
                before.metadata(),
                after.get(number).map(Inode::metadata)
            );
        }
        self.touched.clear();

        Ok(())
    }

    fn unmount(&mut self) -> Result<(), WriteError> {
        let now = self.now();
        let volume = self.volume.take().unwrap();
        let waits = volume.waiting().orphans;
        match self.measure(COMMITS, |_| volume.unmount(now)) {
            Ok(Unmounted::Clean(_)) => assert_eq!(waits, 0),
            Ok(Unmounted::OrphansLeft { orphans, .. }) => assert_eq!(waits, orphans),
            Err(failed) => return Err(failed.error),
        }

        Ok(())
    }

    /// Leaves a clean volume for another run.
    pub(crate) fn end_clean(&mut self) {
        self.unmount().unwrap();
    }

    pub(crate) fn is_open(&self) -> bool {
        self.volume.is_some()
    }

    /// The volume as a power cut leaves it now.
    pub(crate) fn state(&self) -> State {
        self.guard.borrow().state.clone()
    }
}
