//! Random calls of every kind, with few names, few directories, and few sizes, so
//! that they meet each other. The model says which ones must be refused, and why.
//! Some of the volumes are almost full.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::WriteError;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::write::{Reserve, WriteStep};
use super::audit::audit;
use super::cuts::{Kind, Plan};
use super::directories::{check_costs, long_name};
use super::files::{VOLUMES, volume};
use super::life::{Life, NOTHING, Trace};
use super::names::{At, NewFile, is_below};
use super::orphans::{Pace, Script};
use super::recovery::{Checker, Counts as Checked, Depth};
use super::std::{eprintln, thread};
use super::writes::{RESERVE, WRITE_CREDITS, data_volume, fill};
use crate::InodeId;

/// Sequences for each of the four volumes.
const ROUNDS: u64 = 10;
const CALLS: usize = 60;
/// Every fifth sequence starts with this many pairs of free blocks.
const FREE_PAIRS: usize = 4;
/// More blocks than any call of these tests asks for at once: three for bytes,
/// and new nodes for each level of a tree.
const MOST_NEW: u64 = 12;

/// Sequences that other tools see as well: a volume, and one of its rounds. Two
/// of them start almost full.
pub(super) const SHOWN: [(usize, u64); 4] = [(0, 0), (1, 4), (2, 1), (3, 9)];

/// What happened, by the name of the call and its result.
type Counts = BTreeMap<String, usize>;

struct Random {
    script: Script,
    names: Vec<Vec<u8>>,
    /// Files that somebody uses, also after their last name is gone.
    open: Vec<InodeId>,
    /// All files that the calls made. Their bytes change too.
    made: Vec<InodeId>,
    /// The disk starts almost full.
    full: bool,
    /// The free blocks before a call that takes some.
    free: u64,
    counts: Counts,
}

impl Random {
    fn new(name: &str, (stream, full): (u64, bool)) -> Self {
        let names = [&b"a"[..], b"b", b"c", b"long name.txt"];
        let mut names: Vec<_> = names.map(<[u8]>::to_vec).into();
        names.extend([long_name(1), long_name(2)]);
        let image = if full {
            let mut image = data_volume(name);
            fill(&mut image, FREE_PAIRS);
            image.flatten()
        } else {
            volume(name)
        };
        let mut script = Script::on(image, (Pace::Mixed, stream));
        script.life.allow_writes();

        Self {
            script,
            names,
            open: Vec::new(),
            made: Vec::new(),
            full,
            free: 0,
            counts: Counts::new(),
        }
    }

    fn life(&mut self) -> &mut Life {
        &mut self.script.life
    }

    fn below(&mut self, limit: usize) -> usize {
        self.life().random.below(limit)
    }

    /// The root, or a directory in it.
    fn any_directory(&mut self) -> InodeId {
        let life = &self.script.life;
        let mut directories: Vec<_> = life
            .files
            .iter()
            .copied()
            .filter(|&id| life.is_directory(id) && life.tree().nodes[&id.number.0].links != 0)
            .collect();
        directories.retain(|&id| id != life.lost_found());
        let index = self.below(directories.len());

        directories[index]
    }

    /// Any of the names, or, more often, one that is there.
    fn any_name(&mut self) -> (InodeId, Vec<u8>) {
        let directory = self.any_directory();
        let mut there = self.life().names_in(directory);
        // This file has all other blocks of a full disk.
        there.retain(|name| !self.full || name != b"fragmented");
        let pool = if there.is_empty() || self.below(3) == 0 {
            self.names.clone()
        } else {
            there
        };
        let index = self.below(pool.len());

        (directory, pool[index].clone())
    }

    fn free_blocks(&self) -> u64 {
        self.script
            .life
            .volume
            .as_ref()
            .unwrap()
            .stats()
            .free_blocks
    }

    /// Compares what a call gave with what the model wants. Only a full disk can
    /// be another reason to refuse it, and only if the call can take blocks. That
    /// is one with a `reserve`. Returns `None` for a call that was refused.
    fn judge<T>(
        &mut self,
        (what, reserve): (&str, Option<Reserve>),
        (done, want): (Result<T, WriteError>, Result<(), WriteError>),
    ) -> Option<T> {
        let free = self.free_blocks();
        let kept = u64::from(RESERVE);
        let enough = reserve.map(|reserve| match reserve {
            Reserve::Keep => kept + MOST_NEW,
            Reserve::Use => MOST_NEW,
        });
        let space = Err(WriteError::NoSpace);
        let got = done.as_ref().map(drop).map_err(|&error| error);
        if got == space && want == Ok(()) && enough.is_some_and(|enough| free < enough) {
            self.count(what, space);
            return None;
        }
        assert_eq!(got, want, "{what}");
        self.count(what, want);
        if got.is_ok() && reserve == Some(Reserve::Use) && free < kept.min(self.free) {
            self.count("a call that took from the reserve", want);
        }

        done.ok()
    }

    /// Whether the next call can take the last blocks.
    fn reserve(&mut self) -> Reserve {
        self.free = self.free_blocks();
        if self.below(3) == 0 {
            Reserve::Use
        } else {
            Reserve::Keep
        }
    }

    fn count(&mut self, what: &str, result: Result<(), WriteError>) {
        let result = result.map_or_else(|error| format!("{error:?}"), |()| "done".into());
        *self.counts.entry(format!("{what}: {result}")).or_default() += 1;
    }

    /// A removed file that nobody uses goes at once, and any other one later.
    fn lost(&mut self, gone: Option<InodeId>) {
        let Some(id) = gone else {
            return;
        };
        if self.open.contains(&id) {
            return;
        }
        while self.life().release(id).unwrap() == Progress::More {
            self.script.pause();
        }
    }

    fn usage(&self, at: Option<InodeId>) -> Usage {
        if at.is_some_and(|id| self.open.contains(&id)) {
            Usage::InUse
        } else {
            Usage::Unused
        }
    }

    fn create(&mut self) {
        let (directory, name) = self.any_name();
        let targets = [&b"a"[..], &[b'z'; 59], &[b'y'; 60], &[b'x'; 900]];
        let node = match self.below(6) {
            0 | 1 => NewNode::File,
            2 | 3 => NewNode::Directory,
            _ => NewNode::Symlink(targets[self.below(targets.len())]),
        };
        let at = (directory, &name[..]);
        let want = match self.life().at(at) {
            Some(_) => Err(WriteError::Exists),
            None => Ok(()),
        };
        let reserve = self.reserve();
        let new = NewFile {
            reserve,
            ..NewFile::from(node)
        };
        let done = self.life().create(at, new);
        let made = self.judge(("create", Some(reserve)), (done, want));
        if let Some(id) = made.filter(|_| node == NewNode::File) {
            self.made.push(id);
            if self.below(3) != 0 {
                self.open.push(id);
            }
        }
    }

    fn link(&mut self) {
        let (directory, name) = self.any_name();
        let files = self.life().files.clone();
        let mut id = files[self.below(files.len())];
        if !self.open.is_empty() && self.below(3) == 0 {
            let index = self.below(self.open.len());
            id = self.open[index];
        }
        let at = (directory, &name[..]);
        let want = if self.life().at(at).is_some() {
            Err(WriteError::Exists)
        } else if !self.life().tree().nodes.contains_key(&id.number.0) {
            Err(WriteError::NotFound)
        } else if self.life().is_directory(id) {
            Err(WriteError::IsDirectory)
        } else {
            Ok(())
        };
        let done = self.life().link(at, id);
        self.judge(("link", Some(Reserve::Keep)), (done, want));
    }

    fn remove(&mut self) {
        let (directory, name) = self.any_name();
        let at = (directory, &name[..]);
        let id = self.life().at(at);
        let want = match id {
            None => Err(WriteError::NotFound),
            Some(id) if !self.life().names_in(id).is_empty() => Err(WriteError::NotEmpty),
            Some(id) if keeps(self.life(), id) => Err(WriteError::Protected),
            Some(_) => Ok(()),
        };
        let usage = self.usage(id);
        let done = self.life().remove(at, usage);
        let gone = self.judge(("remove", None), (done, want));
        self.lost(gone.flatten());
    }

    fn rename(&mut self) {
        let (from, old) = self.any_name();
        let (to, new) = self.any_name();
        let names: [At<'_>; 2] = [(from, &old), (to, &new)];
        let [id, gone] = names.map(|at| self.life().at(at));
        let want = self.rename_result(names);
        let usage = self.usage(gone);
        let done = self.life().rename(names, usage);
        let what = match (gone.is_some(), from == to) {
            (false, false) => "rename to another parent",
            (false, true) => "rename",
            (true, false) => "rename over a file of another parent",
            (true, true) => "rename over a file",
        };
        let is_directory = id.is_some_and(|id| self.life().is_directory(id));
        let kind = if is_directory { " of a directory" } else { "" };
        let gone = self.judge(
            (&format!("{what}{kind}"), Some(Reserve::Keep)),
            (done, want),
        );
        self.lost(gone.flatten());
    }

    fn rename_result(&mut self, [from, to]: [At<'_>; 2]) -> Result<(), WriteError> {
        let life = &mut self.script.life;
        let old = life.at(from).ok_or(WriteError::NotFound)?;
        let new = life.at(to);
        if new == Some(old) {
            return Ok(());
        }
        let is_directory = life.is_directory(old);
        if let Some(new) = new {
            match (is_directory, life.is_directory(new)) {
                (true, false) => return Err(WriteError::NotDirectory),
                (false, true) => return Err(WriteError::IsDirectory),
                _ => {}
            }
        }
        let numbers = (old.number.0, to.0.number.0);
        if is_directory && from.0 != to.0 && is_below(life.tree(), numbers) {
            return Err(WriteError::BelowItself);
        }
        if keeps(life, old) {
            return Err(WriteError::Protected);
        }
        if let Some(new) = new {
            if !life.names_in(new).is_empty() {
                return Err(WriteError::NotEmpty);
            }
            if keeps(life, new) {
                return Err(WriteError::Protected);
            }
        }

        Ok(())
    }

    /// A file that the calls made. It has a name, or somebody uses it.
    fn any_made(&mut self) -> Option<InodeId> {
        let life = &self.script.life;
        let open = &self.open;
        self.made
            .retain(|id| life.files.contains(id) || open.contains(id));
        if self.made.is_empty() {
            return None;
        }
        let index = self.below(self.made.len());

        Some(self.made[index])
    }

    /// The size of a file with a name.
    fn size_of(&mut self, id: InodeId) -> Option<usize> {
        let node = self.life().tree().nodes.get(&id.number.0)?;

        Some(usize::try_from(node.size).unwrap())
    }

    fn write(&mut self) {
        let Some(id) = self.any_made() else {
            return;
        };
        let block = self.life().layout().block;
        let size = self.size_of(id).unwrap_or(2 * block);
        let offset = [0, 300, block, 2 * block + 9, 7 * block, size][self.below(6)];
        let length = [1, 700, block, 3 * block][self.below(4)];
        let span = (offset as u64, length);
        let reserve = self.reserve();
        let done = match reserve {
            Reserve::Keep => self.life().write(id, span),
            Reserve::Use => self.life().write_to_the_last(id, span),
        };
        let what = if self.size_of(id).is_some() {
            "write"
        } else {
            "write without a name"
        };
        let step = self.judge((what, Some(reserve)), (done, Ok(())));
        if step == Some(WriteStep::More) {
            self.count("write before the end of a shortening", Ok(()));
        }
        if let Some(WriteStep::Written(count)) = step
            && self.size_of(id).is_some()
        {
            self.life().read_around(id, (span.0, count)).unwrap();
        }
    }

    /// Makes a file longer or shorter, or goes on with an earlier shortening.
    fn resize(&mut self) {
        let Some(id) = self.any_made() else {
            return;
        };
        let block = self.life().layout().block;
        let old = self.size_of(id);
        let size = [0, 100, block, 2 * block + 9, 8 * block][self.below(5)];
        match old {
            Some(old) if size > old => {
                self.life().grow(id, size as u64).unwrap();
                let around = (old as u64, size - old);
                self.life().read_around(id, around).unwrap();
                self.count("grow", Ok(()));
            }
            Some(old) if size < old => {
                self.life().shorten_to(id, size as u64).unwrap();
                self.count("shorten", Ok(()));
                if self.below(2) == 0 {
                    self.life().go_on(id).unwrap();
                }
            }
            _ => {
                self.life().go_on(id).unwrap();
                self.count("go on", Ok(()));
            }
        }
    }

    /// New owners, a new mode, or new times for anything with a name.
    fn change(&mut self) {
        let (directory, name) = self.any_name();
        let Some(id) = self.life().at((directory, &name)) else {
            return;
        };
        let fields = self.life().any_fields(id);
        let want = if keeps(self.life(), id) {
            Err(WriteError::Protected)
        } else {
            Ok(())
        };
        let done = self.life().change(id, fields);
        self.judge(("change", None), (done, want));
    }

    /// Closes a file that somebody uses. Without a name, it goes.
    fn close(&mut self) {
        if self.open.is_empty() {
            return;
        }
        let index = self.below(self.open.len());
        let id = self.open.remove(index);
        if self.life().tree().nodes.contains_key(&id.number.0) {
            return;
        }
        self.lost(Some(id));
        self.count("release", Ok(()));
    }

    fn look_around(&mut self) {
        let directory = self.any_directory();
        self.life().list(directory).unwrap();
        self.life().drop_index(directory).unwrap();
        self.life().change(directory, NOTHING).unwrap();
    }

    fn call(&mut self) {
        match self.below(32) {
            0..6 => self.create(),
            6..8 => self.link(),
            8..11 => self.remove(),
            11..16 => self.rename(),
            16..22 => self.write(),
            22..25 => self.resize(),
            25 | 26 => self.change(),
            27 | 28 => self.close(),
            29 => self.look_around(),
            30 => {
                let scope = [SyncScope::Data, SyncScope::All][self.below(2)];
                self.life().sync(scope).unwrap();
                self.count(&format!("sync of {scope:?}"), Ok(()));
            }
            _ if self.below(2) == 0 => {
                // Unlike a file with a name, a removed one ends with the mount.
                self.open.clear();
                self.script.remount();
                self.count("mount", Ok(()));
            }
            _ => self.script.pause(),
        }
        if self.below(3) == 0 {
            self.script.pause();
        }
    }
}

/// True for a file that takes no change. Its flags say so.
fn keeps(life: &Life, id: InodeId) -> bool {
    life.tree().nodes[&id.number.0].flags & 0x30 != 0
}

fn stream(volume: usize, round: u64) -> u64 {
    9000 + 100 * volume as u64 + round
}

/// One sequence of calls, up to a clean unmount.
fn play(volume: usize, round: u64) -> Random {
    let (name, _) = VOLUMES[volume];
    let mut random = Random::new(name, (stream(volume, round), round % 5 == 4));
    for _ in 0..CALLS {
        random.call();
    }
    random.script.life.unmount().unwrap();

    random
}

pub(super) fn sequence((volume, round): (usize, u64)) -> Trace {
    play(volume, round).script.life.trace()
}

fn every_cut_is_legal(volume: usize) -> (Counts, Checked) {
    let (name, _) = VOLUMES[volume];
    let mut counts = Counts::new();
    let mut cuts = Checked::default();
    for round in 0..ROUNDS {
        let random = play(volume, round);
        for (what, count) in random.counts {
            *counts.entry(what).or_default() += count;
        }

        let trace = random.script.life.trace();
        check_costs(&trace);
        assert!(trace.cost.credits <= WRITE_CREDITS);
        audit(&trace).unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        let checked = Checker::new(&trace, Depth::Sample)
            .all(Plan::full(10, stream(volume, round)))
            .unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        cuts.add(&checked);
    }
    eprintln!("random calls on {name}: {cuts:?}");

    (counts, cuts)
}

#[test]
fn random_calls_survive_every_cut() {
    let mut counts = Counts::new();
    let mut cuts = Checked::default();
    thread::scope(|scope| {
        let threads: Vec<_> = (0..VOLUMES.len())
            .map(|volume| scope.spawn(move || every_cut_is_legal(volume)))
            .collect();
        for thread in threads {
            let (more, checked) = thread.join().unwrap();
            for (what, count) in more {
                *counts.entry(what).or_default() += count;
            }
            cuts.add(&checked);
        }
    });
    eprintln!("random calls: {counts:?}, {cuts:?}");
    assert!(cuts.recoveries > 100 && cuts.old_records > 100);
    for kind in Kind::ALL {
        assert!(cuts.kinds.contains_key(&kind), "no cut with {kind:?}");
    }
    for (what, result) in [
        ("create", "done"),
        ("create", "Exists"),
        ("create", "NoSpace"),
        ("link", "done"),
        ("link", "IsDirectory"),
        ("remove", "done"),
        ("remove", "NotEmpty"),
        ("release", "done"),
        ("write", "done"),
        ("write", "NoSpace"),
        ("write without a name", "done"),
        ("a call that took from the reserve", "done"),
        ("write before the end of a shortening", "done"),
        ("grow", "done"),
        ("shorten", "done"),
        ("go on", "done"),
        ("change", "done"),
        ("sync of Data", "done"),
        ("sync of All", "done"),
        ("mount", "done"),
        ("rename", "done"),
        ("rename to another parent", "done"),
        ("rename of a directory", "done"),
        ("rename to another parent of a directory", "done"),
        ("rename to another parent of a directory", "BelowItself"),
        ("rename over a file", "done"),
        ("rename over a file of another parent", "done"),
        ("rename over a file of a directory", "done"),
        (
            "rename over a file of another parent of a directory",
            "done",
        ),
    ] {
        let key = format!("{what}: {result}");
        assert!(counts.contains_key(&key), "no {key}");
    }
}
