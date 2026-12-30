//! Random calls with few names in few directories, so that they meet each
//! other. The model says which ones must be refused, and why.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::WriteError;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::audit::audit;
use super::cuts::Plan;
use super::directories::{check_costs, long_name};
use super::files::{VOLUMES, volume};
use super::life::{Life, NOTHING};
use super::names::{At, is_below};
use super::orphans::{Pace, Script};
use super::recovery::{Checker, Depth};
use super::std::{eprintln, thread};
use crate::InodeId;

const ROUNDS: u64 = 8;
const CALLS: usize = 60;

/// What happened, by the name of the call and its result.
type Counts = BTreeMap<String, usize>;

struct Random {
    script: Script,
    names: Vec<Vec<u8>>,
    /// Files that somebody uses, also after their last name is gone.
    open: Vec<InodeId>,
    counts: Counts,
}

impl Random {
    fn new(name: &str, stream: u64) -> Self {
        let names = [&b"a"[..], b"b", b"c", b"long name.txt"];
        let mut names: Vec<_> = names.map(<[u8]>::to_vec).into();
        names.extend([long_name(1), long_name(2)]);
        let mut script = Script::on(volume(name), (Pace::Mixed, stream));
        script.life.allow_writes();

        Self {
            script,
            names,
            open: Vec::new(),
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
        let there = self.life().names_in(directory);
        let pool = if there.is_empty() || self.below(3) == 0 {
            self.names.clone()
        } else {
            there
        };
        let index = self.below(pool.len());

        (directory, pool[index].clone())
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
        let done = self.life().create(at, node);
        assert_eq!(done.map(drop), want);
        self.count("create", want);
        if let Ok(id) = done
            && node == NewNode::File
        {
            self.open.push(id);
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
        assert_eq!(self.life().link(at, id), want);
        self.count("link", want);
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
        assert_eq!(done.map(drop), want);
        self.count("remove", want);
        self.lost(done.unwrap_or(None));
    }

    fn rename(&mut self) {
        let (from, old) = self.any_name();
        let (to, new) = self.any_name();
        let names: [At<'_>; 2] = [(from, &old), (to, &new)];
        let [id, gone] = names.map(|at| self.life().at(at));
        let want = self.rename_result(names);
        let usage = self.usage(gone);
        let done = self.life().rename(names, usage);
        assert_eq!(done.map(drop), want, "{old:?} of {id:?} to {new:?}");
        let what = match (gone.is_some(), from == to) {
            (false, false) => "rename to another parent",
            (false, true) => "rename",
            (true, false) => "rename over a file of another parent",
            (true, true) => "rename over a file",
        };
        let is_directory = id.is_some_and(|id| self.life().is_directory(id));
        let kind = if is_directory { " of a directory" } else { "" };
        self.count(&format!("{what}{kind}"), want);
        self.lost(done.unwrap_or(None));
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

    /// Writes and closes files that somebody uses.
    fn use_open(&mut self) {
        if self.open.is_empty() {
            return;
        }
        let index = self.below(self.open.len());
        let id = self.open[index];
        if self.below(3) != 0 {
            let offset = self.below(9000) as u64;
            self.life().write_all(id, (offset, 700)).unwrap();
            return;
        }
        self.open.remove(index);
        if self.life().tree().nodes.contains_key(&id.number.0) {
            return;
        }
        self.lost(Some(id));
        self.count("release", Ok(()));
    }

    fn call(&mut self) {
        match self.below(24) {
            0..7 => self.create(),
            7..9 => self.link(),
            9..13 => self.remove(),
            13..20 => self.rename(),
            20..22 => self.use_open(),
            22 => {
                let directory = self.any_directory();
                self.life().list(directory).unwrap();
                self.life().change(directory, NOTHING).unwrap();
            }
            _ if self.below(3) == 0 => {
                self.open.clear();
                self.script.remount();
            }
            _ => self.life().sync(SyncScope::Data).unwrap(),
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

fn every_cut_is_legal(name: &str, stream: u64) -> Counts {
    let mut counts = Counts::new();
    let mut disks = 0;
    for round in 0..ROUNDS {
        let mut random = Random::new(name, stream + round);
        for _ in 0..CALLS {
            random.call();
        }
        random.script.life.unmount().unwrap();
        for (what, count) in random.counts {
            *counts.entry(what).or_default() += count;
        }

        let trace = random.script.life.trace();
        check_costs(&trace);
        audit(&trace).unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        let checked = Checker::new(&trace, Depth::Flat)
            .all(Plan::full(10, stream + round))
            .unwrap_or_else(|error| panic!("round {round} on {name}: {error}"));
        disks += checked.disks;
    }
    eprintln!("random names on {name}: {disks} disks");

    counts
}

#[test]
fn random_names_survive_every_cut() {
    let mut counts = Counts::new();
    thread::scope(|scope| {
        let threads: Vec<_> = VOLUMES
            .into_iter()
            .enumerate()
            .map(|(index, (name, _))| {
                scope.spawn(move || every_cut_is_legal(name, 9000 + 100 * index as u64))
            })
            .collect();
        for thread in threads {
            for (what, count) in thread.join().unwrap() {
                *counts.entry(what).or_default() += count;
            }
        }
    });
    eprintln!("random names: {counts:?}");
    for (what, result) in [
        ("create", "done"),
        ("create", "Exists"),
        ("link", "done"),
        ("link", "IsDirectory"),
        ("remove", "done"),
        ("remove", "NotEmpty"),
        ("release", "done"),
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
