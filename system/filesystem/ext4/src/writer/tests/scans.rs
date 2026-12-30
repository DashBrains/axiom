//! When a scan ends, and what a listing finds while its directory changes.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::super::WriteError;
use super::super::names::{Create, Link, NewNode, Remove, Rename};
use super::super::orphans::Usage;
use super::super::scan::{Answer, Question, ScanId};
use super::super::volume::{Progress, SyncScope};
use super::super::write::Reserve;
use super::directories::{index_volume, long_name};
use super::files::volume;
use super::life::{Life, NOTHING};
use super::limits::state;
use super::walk::walk;
use crate::{DirStep, InodeId};

/// `/a/one`, `/a/sub`, and `/b`, and what each scan asks about them.
struct Tree {
    life: Life,
    a: InodeId,
    sub: InodeId,
    b: InodeId,
    file: InodeId,
}

impl Tree {
    fn new(name: &str) -> Self {
        let mut life = Life::new(volume(name), 601);
        life.open().unwrap();
        let root = life.root();
        let a = life.create((root, b"a"), NewNode::Directory).unwrap();
        let b = life.create((root, b"b"), NewNode::Directory).unwrap();
        let sub = life.create((a, b"sub"), NewNode::Directory).unwrap();
        let file = life.create((a, b"one"), NewNode::File).unwrap();

        Self {
            life,
            a,
            sub,
            b,
            file,
        }
    }

    /// A complete scan of each kind: a name of `a`, a free name there, whether
    /// `sub` is empty, and whether `a` lies below `sub`.
    fn scans(&mut self) -> [ScanId; 4] {
        [
            self.life.find((self.a, b"one")).unwrap(),
            self.life.find((self.a, b"free")).unwrap(),
            self.life.find_empty(self.sub).unwrap(),
            self.life.find_apart(self.sub, self.b).unwrap(),
        ]
    }

    /// Which of these scans still have their answer.
    fn alive(&mut self, scans: [ScanId; 4]) -> [bool; 4] {
        let volume = self.life.volume.as_mut().unwrap();
        scans.map(|scan| match volume.continue_scan(scan) {
            Ok(_) => true,
            Err(error) => {
                assert_eq!(error, WriteError::Stale);
                false
            }
        })
    }
}

/// Each change, with the scans of [`Tree::scans`] that must stay.
fn check_changes(name: &str) -> Result<(), &'static str> {
    type Change = fn(&mut Tree);
    let changes: [(&str, Change, [bool; 4]); 18] = [
        // Nothing here changes an entry of `a` or `sub`, or the way to the root.
        (
            "a write",
            |tree| tree.life.write_all(tree.file, (0, 5000)).unwrap(),
            [true; 4],
        ),
        (
            "metadata of the directory",
            |tree| tree.life.change(tree.a, NOTHING).unwrap(),
            [true; 4],
        ),
        (
            "a sync and a checkpoint",
            |tree| {
                tree.life.sync(SyncScope::All).unwrap();
                let volume = tree.life.volume.as_mut().unwrap();
                volume.checkpoint().unwrap();
            },
            [true; 4],
        ),
        (
            "a name in another directory",
            |tree| {
                tree.life
                    .create((tree.b, b"x"), NewNode::Directory)
                    .unwrap();
                tree.life.link((tree.b, b"y"), tree.file).unwrap();
                let names = [(tree.b, &b"y"[..]), (tree.b, &b"z"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
                tree.life.remove((tree.b, b"x"), Usage::InUse).unwrap();
            },
            [true; 4],
        ),
        (
            "a refused change",
            |tree| {
                let refused = tree.life.create((tree.a, b"one"), NewNode::File);
                assert_eq!(refused, Err(WriteError::Exists));
            },
            [true; 4],
        ),
        // Changes of `a`.
        (
            "a new file",
            |tree| {
                tree.life.create((tree.a, b"x"), NewNode::File).unwrap();
            },
            [false, false, true, true],
        ),
        (
            "a new link",
            |tree| tree.life.link((tree.a, b"x"), tree.file).unwrap(),
            [false, false, true, true],
        ),
        (
            "a removed name",
            |tree| {
                tree.life.remove((tree.a, b"one"), Usage::InUse).unwrap();
            },
            [false, false, true, true],
        ),
        (
            "a rename inside",
            |tree| {
                let names = [(tree.a, &b"one"[..]), (tree.a, &b"two"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [false, false, true, true],
        ),
        (
            "a rename out of it",
            |tree| {
                let names = [(tree.a, &b"one"[..]), (tree.b, &b"two"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [false, false, true, true],
        ),
        (
            "a rename into it",
            |tree| {
                let root = tree.life.root();
                let names = [(root, &b"empty"[..]), (tree.a, &b"two"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [false, false, true, true],
        ),
        (
            "a name in the empty directory",
            |tree| {
                tree.life.create((tree.sub, b"x"), NewNode::File).unwrap();
            },
            [true, true, false, true],
        ),
        // A directory keeps its parent, gets another one, or goes.
        (
            "a rename of a parent",
            |tree| {
                let root = tree.life.root();
                let names = [(root, &b"a"[..]), (root, &b"c"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [true; 4],
        ),
        (
            "another parent",
            |tree| {
                let root = tree.life.root();
                let names = [(root, &b"a"[..]), (tree.b, &b"a"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [false, false, true, false],
        ),
        (
            "another parent for a neighbor",
            |tree| {
                let root = tree.life.root();
                tree.life.create((root, b"c"), NewNode::Directory).unwrap();
                let names = [(root, &b"c"[..]), (tree.b, &b"c"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [true, true, true, false],
        ),
        (
            "a removed directory",
            |tree| {
                tree.life.remove((tree.a, b"sub"), Usage::InUse).unwrap();
            },
            [false; 4],
        ),
        (
            "a replaced directory",
            |tree| {
                let root = tree.life.root();
                let names = [(root, &b"b"[..]), (tree.a, &b"sub"[..])];
                tree.life.rename(names, Usage::InUse).unwrap();
            },
            [false; 4],
        ),
        (
            "a removed target",
            |tree| {
                let root = tree.life.root();
                tree.life.remove((root, b"b"), Usage::InUse).unwrap();
            },
            [true, true, true, false],
        ),
    ];
    for (what, change, stays) in changes {
        let mut tree = Tree::new(name);
        let scans = tree.scans();
        change(&mut tree);
        if tree.alive(scans) != stays {
            return Err(what);
        }
    }

    Ok(())
}

#[test]
fn a_scan_ends_exactly_when_its_answer_can_change() {
    for name in ["list-1k", "file-4k"] {
        check_changes(name).unwrap();
    }
}

#[test]
fn an_ended_scan_starts_no_change() {
    let mut tree = Tree::new("list-1k");
    let scans = tree.scans();
    tree.life.create((tree.a, b"x"), NewNode::File).unwrap();
    let before = state(&tree.life);
    let now = tree.life.now();
    let file = tree.life.handle(tree.file);
    let volume = tree.life.volume.as_mut().unwrap();
    let [found, free, ..] = scans;
    let stale = |scan| Create {
        scan,
        node: NewNode::File,
        mode: 0,
        uid: 0,
        gid: 0,
        reserve: Reserve::Keep,
        now,
    };
    assert_eq!(volume.create(stale(free)), Err(WriteError::Stale));
    let link = Link {
        scan: free,
        file,
        reserve: Reserve::Keep,
        now,
    };
    assert_eq!(volume.link(link), Err(WriteError::Stale));
    let remove = Remove {
        scan: found,
        empty: None,
        usage: Usage::InUse,
        now,
    };
    assert_eq!(volume.remove(remove), Err(WriteError::Stale));
    let rename = Rename {
        from: found,
        to: free,
        empty: None,
        ancestry: None,
        usage: Usage::InUse,
        reserve: Reserve::Keep,
        now,
    };
    assert_eq!(volume.rename(rename), Err(WriteError::Stale));
    assert_eq!(state(&tree.life), before);
}

/// A 65th scan takes the place that was idle longest.
#[test]
fn a_forgotten_scan_gives_its_place_away() {
    let mut tree = Tree::new("list-1k");
    let first = tree.life.find((tree.a, b"one")).unwrap();
    let names: Vec<_> = (0..63).map(|number| format!("x{number}")).collect();
    let mut scans: Vec<_> = names
        .iter()
        .map(|name| tree.life.find((tree.a, name.as_bytes())).unwrap())
        .collect();
    let volume = tree.life.volume.as_mut().unwrap();
    // All 64 are there. A call for the oldest makes it the newest one.
    assert_eq!(volume.scans.len(), 64);
    let answer = volume.continue_scan(first).unwrap();
    assert!(matches!(answer, Answer::Found { .. }));
    let last = tree.life.find((tree.b, b"new")).unwrap();
    let volume = tree.life.volume.as_mut().unwrap();
    let forgotten = scans.remove(0);
    assert_eq!(volume.continue_scan(forgotten), Err(WriteError::Stale));
    for &scan in scans.iter().chain([&last]) {
        assert_eq!(volume.continue_scan(scan), Ok(Answer::Missing));
    }
    // The next one takes the place of the one that no call named since.
    tree.life.find((tree.b, b"newer")).unwrap();
    let volume = tree.life.volume.as_mut().unwrap();
    assert_eq!(volume.continue_scan(first), Err(WriteError::Stale));

    // An ended scan frees its place, also twice.
    let second = scans.remove(0);
    for _ in 0..2 {
        volume.end_scan(second).unwrap();
        assert_eq!(volume.scans.len(), 63);
    }
    tree.life.find((tree.b, b"last")).unwrap();
    let volume = tree.life.volume.as_mut().unwrap();
    for scan in scans.into_iter().chain([last]) {
        assert_eq!(volume.continue_scan(scan), Ok(Answer::Missing));
    }
}

#[test]
fn a_scan_of_another_mount_is_refused() {
    let mut tree = Tree::new("file-1k");
    let old = tree.life.find((tree.a, b"free")).unwrap();
    let old_file = tree.life.handle(tree.a);
    tree.life.unmount().unwrap();
    tree.life.open().unwrap();
    let now = tree.life.now();
    let new = tree.life.find((tree.a, b"free")).unwrap();
    let volume = tree.life.volume.as_mut().unwrap();
    let wrong = Err(WriteError::WrongVolume);
    assert_eq!(volume.continue_scan(old), wrong.map(|()| Answer::More));
    assert_eq!(volume.end_scan(old), wrong);
    let question = Question::Empty {
        directory: old_file,
    };
    assert_eq!(volume.scan(question).map(drop), wrong);
    let create = Create {
        scan: old,
        node: NewNode::File,
        mode: 0,
        uid: 0,
        gid: 0,
        reserve: Reserve::Keep,
        now,
    };
    assert_eq!(volume.create(create).map(drop), wrong);
    assert_eq!(volume.drop_index(old_file, now), wrong);
    // It ended no scan of this mount.
    assert_eq!(volume.continue_scan(new), Ok(Answer::Missing));
}

/// A deep directory needs several calls, and gives the right answer then.
#[test]
fn a_long_way_to_the_root_takes_several_calls() {
    let mut life = Life::new(volume("list-1k"), 602);
    life.open().unwrap();
    let root = life.root();
    let mut way = Vec::from([root]);
    for _ in 0..40 {
        let parent = way[way.len() - 1];
        way.push(life.create((parent, b"d"), NewNode::Directory).unwrap());
    }
    let other = life.create((root, b"other"), NewNode::Directory).unwrap();
    let last = way[way.len() - 1];
    let [moved, target] = [way[1], last].map(|id| life.handle(id));
    let volume = life.volume.as_mut().unwrap();
    let scan = volume.scan(Question::Ancestry { moved, target }).unwrap();
    let mut calls = 1;
    while volume.continue_scan(scan).unwrap() == Answer::More {
        calls += 1;
    }
    assert!(calls > 3, "{calls}");
    volume.end_scan(scan).unwrap();
    for id in [way[1], way[20], last] {
        let into = [(root, &b"other"[..]), (id, &b"x"[..])];
        life.find_apart(other, id).unwrap();
        life.rename(into, Usage::InUse).unwrap();
        life.rename([into[1], into[0]], Usage::InUse).unwrap();
    }
    // Into itself, its child, and the end of the way.
    for id in [way[1], way[2], last] {
        let into = [(root, &b"d"[..]), (id, &b"x"[..])];
        let refused = life.rename(into, Usage::InUse);
        assert_eq!(refused, Err(WriteError::BelowItself));
    }
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// Lists a directory with changes between the calls. Each entry that stays comes
/// once, and none comes twice.
fn listing(life: &mut Life, id: InodeId, mut change: impl FnMut(&mut Life, usize)) {
    let before = life.names_in(id);
    let directory = life.handle(id);
    let volume = life.volume.as_mut().unwrap();
    let mut at = volume.inode(directory).unwrap().dir_position(0);
    let mut found = BTreeMap::new();
    for step in 0.. {
        let volume = life.volume.as_mut().unwrap();
        match volume.read_dir(directory, at).unwrap() {
            DirStep::Entry { entry, next } => {
                *found.entry(entry.name().to_vec()).or_insert(0) += 1;
                at = next;
            }
            DirStep::More(next) => at = next,
            DirStep::End => break,
        }
        change(life, step);
    }
    let after = life.names_in(id);
    for name in before.iter().filter(|name| after.contains(name)) {
        // A name that went and came back may come twice.
        let changed = name.starts_with(b"t");
        assert!(changed || found.get(name) == Some(&1), "{found:?}");
    }
    for (name, count) in &found {
        assert!(*count == 1 || name.starts_with(b"t"), "{name:?}");
    }
}

#[test]
fn a_listing_returns_each_entry_that_stays_once() {
    let mut life = Life::new(volume("list-1k"), 603);
    life.open().unwrap();
    let root = life.root();
    let id = life.create((root, b"d"), NewNode::Directory).unwrap();
    let file = life.create((root, b"f"), NewNode::File).unwrap();
    for number in 0..40 {
        // Names with an "s" stay, and those with a "t" come and go.
        let name = [format!("s{number}"), format!("t{number:030}")];
        for name in name {
            life.link((id, name.as_bytes()), file).unwrap();
        }
    }
    let mut ends = 0;
    for round in 0..20 {
        listing(&mut life, id, |life, step| {
            if step % 3 != round % 3 {
                return;
            }
            for _ in 0..3 {
                let number = life.random.below(40);
                let name = format!("t{number:030}");
                let at = (id, name.as_bytes());
                if life.at(at).is_none() {
                    // Shorter ones fill several records.
                    life.link(at, file).unwrap();
                } else if life.random.below(3) == 0 {
                    let other = format!("t{:030}", number + 40);
                    let to = (id, other.as_bytes());
                    if life.at(to).is_none() {
                        life.rename([at, to], Usage::InUse).unwrap();
                        life.remove(to, Usage::InUse).unwrap();
                        ends += 1;
                    }
                } else {
                    life.remove(at, Usage::InUse).unwrap();
                    ends += 1;
                }
            }
        });
    }
    assert!(ends > 100, "{ends}");
    life.unmount().unwrap();
    assert!(walk(&life.drive.image()).unwrap().tree == *life.tree());
}

/// A listing goes on where it was when the index goes.
#[test]
fn a_listing_survives_the_end_of_an_index() {
    let mut life = Life::new(index_volume(), 604);
    life.open().unwrap();
    let id = life.planted_root("index");
    for at in [0, 1, 2, 300] {
        let mut life = life.again();
        life.open().unwrap();
        listing(&mut life, id, |life, step| {
            if step == at {
                life.drop_index(id).unwrap();
                life.create((id, &long_name(1)), NewNode::File).unwrap();
            }
        });
    }
}

#[test]
fn the_end_of_an_index_ends_the_scans_of_its_directory() {
    let mut life = Life::new(index_volume(), 605);
    life.open().unwrap();
    let id = life.planted_root("index");
    let name = life.names_in(id).pop().unwrap();
    let root = life.root();
    let own = [
        life.find((id, &name)).unwrap(),
        life.find((id, b"free")).unwrap(),
        life.find_empty(id).unwrap(),
    ];
    let other = life.find((root, b"free")).unwrap();
    life.drop_index(id).unwrap();
    let volume = life.volume.as_mut().unwrap();
    for scan in own {
        assert_eq!(volume.continue_scan(scan), Err(WriteError::Stale));
    }
    assert_eq!(volume.continue_scan(other), Ok(Answer::Missing));
}

/// A directory without a name can still be scanned, until its blocks go.
#[test]
fn a_release_ends_the_scans_of_a_directory() {
    let mut tree = Tree::new("list-1k");
    let life = &mut tree.life;
    life.remove((tree.a, b"sub"), Usage::InUse).unwrap();
    let directory = life.handle(tree.sub);
    let done = life.find_empty(tree.sub).unwrap();
    let volume = life.volume.as_mut().unwrap();
    let begun = [
        Question::Empty { directory },
        Question::Find {
            directory,
            name: b"x",
        },
    ]
    .map(|question| volume.scan(question).unwrap());
    assert_eq!(life.release(tree.sub), Ok(Progress::More));
    let volume = life.volume.as_mut().unwrap();
    for scan in [done, begun[0], begun[1]] {
        assert_eq!(volume.continue_scan(scan), Err(WriteError::Stale));
    }
}

/// For the planted mistakes.
pub(super) fn scans_end_in_time() -> Result<(), String> {
    check_changes("list-1k").map_err(String::from)
}

/// The same: a directory must not go below itself.
pub(super) fn no_directory_goes_below_itself() -> Result<(), String> {
    let mut tree = Tree::new("list-1k");
    let root = tree.life.root();
    let below = [(root, &b"a"[..]), (tree.sub, &b"a"[..])];

    match tree.life.rename(below, Usage::InUse) {
        Err(WriteError::BelowItself) => Ok(()),
        other => Err(format!("{other:?}")),
    }
}
