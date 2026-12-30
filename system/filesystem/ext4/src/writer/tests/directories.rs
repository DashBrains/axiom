//! Names and directories that change, cut at every write and flush.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::WriteError;
use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::write::Reserve;
use super::audit::audit;
use super::cuts::Plan;
use super::files::{INDEX, VOLUMES, unpack};
use super::life::{Life, NOTHING, Trace};
use super::names::{At, NewFile};
use super::orphans::{Pace, Script, Traced};
use super::recovery::{Checker, Depth};
use super::std::{eprintln, thread};
use super::writes::{RESERVE, data_volume, fill};
use crate::InodeId;

/// A name with as many bytes as one can have, which ends with this number.
pub(super) fn long_name(number: usize) -> Vec<u8> {
    format!("{number:->255}").into_bytes()
}

impl Script {
    pub(super) fn make<'a>(&mut self, at: At<'_>, new: impl Into<NewFile<'a>>) -> InodeId {
        let id = self.life.create(at, new).unwrap();
        self.pause();

        id
    }

    fn link_as(&mut self, at: At<'_>, id: InodeId) {
        self.life.link(at, id).unwrap();
        self.pause();
    }

    fn take(&mut self, at: At<'_>) -> Option<InodeId> {
        let gone = self.life.remove(at, Usage::InUse).unwrap();
        self.pause();

        gone
    }

    /// Removes a name, and the file if it has no other one.
    fn drop_name(&mut self, at: At<'_>) {
        let gone = self.life.remove(at, Usage::Unused).unwrap();
        self.pause();
        if let Some(id) = gone {
            self.release(id);
        }
    }

    fn move_to(&mut self, names: [At<'_>; 2]) -> Option<InodeId> {
        let gone = self.life.rename(names, Usage::InUse).unwrap();
        self.pause();

        gone
    }

    fn end(mut self) -> Trace {
        self.life.unmount().unwrap();

        self.life.trace()
    }
}

/// Each kind of file, and each kind of link.
fn files(name: &str) -> Trace {
    let mut script = Script::on(data_volume(name), (Pace::Mixed, 301));
    let block = script.life.layout().block;
    let root = script.life.root();
    for round in 0..2 {
        let outer = script.make((root, b"outer"), NewNode::Directory);
        let file = script.make((outer, b"f"), NewNode::File);
        script.life.write_all(file, (3, 2 * block)).unwrap();
        for length in [1, 58, 59, 60, 61, block - 1] {
            let target: Vec<u8> = (b'a'..=b'z').cycle().take(length).collect();
            let name = format!("link{length}");
            let link = script.make((outer, name.as_bytes()), NewNode::Symlink(&target));
            script.life.read_link(link, &target).unwrap();
        }
        // One more name for a file, a device, and a symbolic link.
        let pipe = script.life.planted("pipe");
        let link = script.life.planted("link");
        let lost = script.life.lost_found();
        script.link_as((lost, b"second"), file);
        script.link_as((outer, b"pipe"), pipe);
        script.link_as((outer, &long_name(round)), link);
        script.life.write_all(file, (0, 9)).unwrap();
        script.life.list(outer).unwrap();

        // The first name goes, and the file stays. Then an open file goes.
        assert_eq!(script.take((outer, b"f")), None);
        script.life.write_all(file, (block as u64, 9)).unwrap();
        assert_eq!(script.take((lost, b"second")), Some(file));
        script.life.write_all(file, (0, 3 * block)).unwrap();
        script.pause();
        script.release(file);
        script.drop_name((outer, b"pipe"));
        script.drop_name((outer, &long_name(round)));
        if round == 0 {
            script.remount();
        }

        let inner = script.make((outer, b"inner"), NewNode::Directory);
        script.make((inner, b"deep"), NewNode::Directory);
        script.life.sync(SyncScope::Data).unwrap();
        script.drop_name((inner, b"deep"));
        for length in [1, 58, 59, 60, 61, block - 1] {
            script.drop_name((outer, format!("link{length}").as_bytes()));
        }
        script.drop_name((outer, b"inner"));
        script.life.list(outer).unwrap();
        // An open directory without a name.
        let gone = script.take((root, b"outer"));
        assert_eq!(gone, Some(outer));
        script.life.sync(SyncScope::All).unwrap();
        script.release(outer);
    }

    script.end()
}

/// Every case of a rename.
fn renames(name: &str) -> Trace {
    let mut script = Script::on(data_volume(name), (Pace::Mixed, 302));
    let block = script.life.layout().block;
    let root = script.life.root();
    let [a, b] = [b"a", b"b"].map(|name| script.make((root, name), NewNode::Directory));
    for round in 0..2 {
        let [one, two, open] =
            [b"one", b"two", b"opn"].map(|name| script.make((a, name), NewNode::File));
        for id in [one, two, open] {
            script.life.write_all(id, (0, block + 7)).unwrap();
        }
        // In one block of a directory: a longer name, and a shorter one.
        script.move_to([(a, b"one"), (a, &long_name(1))]);
        script.move_to([(a, &long_name(1)), (a, b"1")]);
        // To another parent, over a file with a second name, and over the last
        // name of one.
        script.move_to([(a, b"1"), (b, b"one")]);
        script.link_as((b, b"twin"), two);
        assert_eq!(script.move_to([(b, b"one"), (a, b"two")]), None);
        assert_eq!(script.move_to([(b, b"twin"), (a, b"two")]), Some(one));
        script.life.write_all(one, (0, 5)).unwrap();
        script.release(one);
        // Two names of one file both stay.
        script.link_as((b, b"twin"), two);
        assert_eq!(script.move_to([(b, b"twin"), (a, b"two")]), None);
        assert_eq!(script.move_to([(b, b"twin"), (b, b"twin")]), None);
        script.drop_name((b, b"twin"));
        assert_eq!(script.move_to([(a, b"opn"), (a, b"two")]), Some(two));
        script.release(two);

        // Directories: in one parent, over an empty one there, to another
        // parent, and over an empty one there.
        for name in [b"d1", b"d2", b"d3"] {
            script.make((a, name), NewNode::Directory);
        }
        let [d1, d2, d3] = [b"d1", b"d2", b"d3"].map(|name| script.life.at((a, name)).unwrap());
        script.make((d1, b"inside"), NewNode::Directory);
        script.move_to([(a, b"d1"), (a, b"moved")]);
        assert_eq!(script.move_to([(a, b"moved"), (a, b"d2")]), Some(d2));
        script.move_to([(a, b"d2"), (b, b"other")]);
        if round == 0 {
            script.remount();
        } else {
            script.release(d2);
        }
        script.life.list(d1).unwrap();
        let d4 = script.make((b, b"d4"), NewNode::Directory);
        assert_eq!(script.move_to([(b, b"other"), (b, b"d4")]), Some(d4));
        script.release(d4);
        assert_eq!(script.move_to([(b, b"d4"), (a, b"d3")]), Some(d3));
        script.release(d3);
        // Below one that was a neighbor, and out again.
        script.move_to([(root, b"b"), (d1, b"b")]);
        script.life.list(b).unwrap();
        script.move_to([(d1, b"b"), (root, b"b")]);

        script.drop_name((d1, b"inside"));
        script.drop_name((a, b"d3"));
        script.drop_name((a, b"two"));
        script.life.list(a).unwrap();
        script.life.list(b).unwrap();
    }

    script.end()
}

/// A directory gets many blocks where at most two lie next to each other, so
/// that its tree gets a node. The names go in any order, and others take their
/// bytes.
fn growing(name: &str) -> Trace {
    let mut image = data_volume(name);
    fill(&mut image, 40);
    let mut script = Script::on(image.flatten(), (Pace::Mixed, 303));
    let block = script.life.layout().block;
    let root = script.life.root();
    let directory = script.make((root, b"many"), NewNode::Directory);
    let file = script.make((root, b"file"), NewNode::File);
    let per_block = (block - 12) / 264;
    let count = 10 * per_block;
    for number in 0..count {
        script
            .life
            .link((directory, &long_name(number)), file)
            .unwrap();
        if number % per_block == 0 {
            let at = (number / per_block * 2 * block) as u64;
            script.life.write_all(file, (at, block)).unwrap();
            script.pause();
        }
    }
    script.life.list(directory).unwrap();
    let blocks = script.life.tree().nodes[&directory.number.0].content.len();
    assert!(blocks >= 9);
    script.life.sync(SyncScope::All).unwrap();
    script.life.volume.as_mut().unwrap().checkpoint().unwrap();
    let all = script
        .life
        .layout()
        .all_blocks_of(&script.life.drive.image(), directory.number.0);
    assert!(all.len() > blocks, "the tree has no node");

    // A full block becomes empty from its front. The first record stays there.
    let gone = per_block..2 * per_block;
    for number in gone.clone() {
        script
            .life
            .remove((directory, &long_name(number)), Usage::Unused)
            .unwrap();
        if number % 2 == 0 {
            script.pause();
        }
    }
    // Its bytes get short names, and names in the slack of others.
    for number in 0..6 {
        let node = [NewNode::File, NewNode::Directory, NewNode::Symlink(b"x")][number % 3];
        script
            .life
            .create((directory, format!("{number}").as_bytes()), node)
            .unwrap();
    }
    script.pause();
    // Within the directory: to another block, and to the bytes of the old name.
    let last = long_name(count - 1);
    script.move_to([(directory, b"0"), (directory, &long_name(count))]);
    script.move_to([(directory, &last), (directory, &long_name(count + 1))]);
    script.move_to([(directory, &long_name(2 * per_block)), (directory, b"s")]);
    script.life.list(directory).unwrap();
    script.remount();
    script.life.list(directory).unwrap();
    script.drop_name((directory, b"1"));
    script.drop_name((directory, b"4"));
    // No other directory takes the place of this one while it has names.
    let other = script.make((root, b"other"), NewNode::Directory);
    let refused = script
        .life
        .rename([(root, b"other"), (root, b"many")], Usage::InUse);
    assert_eq!(refused, Err(WriteError::NotEmpty));
    let names: Vec<_> = script.life.names_in(directory);
    for (index, name) in names.iter().enumerate() {
        script
            .life
            .remove((directory, name), Usage::Unused)
            .unwrap();
        if index % per_block == 0 {
            script.pause();
        }
    }
    script.life.sync(SyncScope::All).unwrap();
    // Now it has only empty blocks, and frees them after the rename.
    let gone = script.move_to([(root, b"other"), (root, b"many")]);
    assert_eq!(gone, Some(directory));
    script.release(directory);
    script.life.list(other).unwrap();

    script.end()
}

/// Something new that can take the last free blocks.
fn reserved(node: NewNode<'_>) -> NewFile<'_> {
    NewFile {
        reserve: Reserve::Use,
        ..NewFile::from(node)
    }
}

/// Names on a disk without space.
fn full(name: &str) -> Trace {
    let mut image = data_volume(name);
    fill(&mut image, 6);
    let mut script = Script::on(image.flatten(), (Pace::Mixed, 304));
    let root = script.life.root();
    let long = vec![b'x'; 200];
    let directory = script.make((root, b"names"), NewNode::Directory);
    let free = |script: &Script| script.life.volume.as_ref().unwrap().stats().free_blocks;

    // Each takes one block, down to the reserve.
    let mut count = 0;
    loop {
        let node = [NewNode::Symlink(&long), NewNode::Directory][count % 2];
        let name = format!("n{count}");
        match script.life.create((directory, name.as_bytes()), node) {
            Ok(_) => script.pause(),
            Err(error) => {
                assert_eq!(error, WriteError::NoSpace);
                break;
            }
        }
        count += 1;
    }
    assert!(count > 0);
    assert_eq!(free(&script), u64::from(RESERVE));
    // What needs no block still works, until the directory needs one.
    let mut number = 0;
    let refused = loop {
        let done = script
            .life
            .create((directory, &long_name(number)), NewNode::File);
        if let Err(error) = done {
            break error;
        }
        script.pause();
        number += 1;
    };
    assert_eq!(refused, WriteError::NoSpace);
    let file = script.life.at((directory, &long_name(0))).unwrap();
    let link = script.life.link((directory, &long_name(number)), file);
    assert_eq!(link, Err(WriteError::NoSpace));
    let moved = [(root, &b"empty"[..]), (directory, &long_name(number))];
    let refused = script.life.rename(moved, Usage::InUse);
    assert_eq!(refused, Err(WriteError::NoSpace));
    // In the place of an old name there is room, and the reserve has more.
    script.move_to([(directory, &long_name(0)), (directory, &long_name(number))]);
    script.make((directory, &long_name(0)), reserved(NewNode::File));
    let mut more = 0;
    loop {
        let name = format!("r{more}");
        let new = reserved(NewNode::Symlink(&long));
        match script.life.create((directory, name.as_bytes()), new) {
            Ok(_) => script.pause(),
            Err(error) => {
                assert_eq!(error, WriteError::NoSpace);
                break;
            }
        }
        more += 1;
    }
    assert_eq!(free(&script), 0);

    // The only free block is the one that a link or a directory has just lost.
    // Its old bytes, or those in the log, must not come back for the new link.
    for number in 0..count.min(6) {
        let name = format!("n{number}");
        let at = (directory, name.as_bytes());
        let id = script.life.remove(at, Usage::Unused).unwrap().unwrap();
        while script.life.release(id).unwrap() == Progress::More {}
        assert_eq!(free(&script), 1);
        let target = [b"abcdef"[number]; 200];
        let link = NewNode::Symlink(&target);
        script.life.create(at, reserved(link)).unwrap();
        script.life.sync(SyncScope::All).unwrap();
    }
    script.life.list(directory).unwrap();

    script.end()
}

/// The directory with 700 long names and an index of two levels.
fn indexed(_: &str) -> Trace {
    let mut script = Script::on(index_volume(), (Pace::Mixed, 305));
    let root = script.life.root();
    let index = script.life.at((root, b"index")).unwrap();
    let shared = script.life.at((root, b"shared")).unwrap();
    let names = script.life.names_in(index);
    assert!(names.len() > 600);
    // A name can go, and the directory can move, while the index stays.
    for name in [&names[0], &names[300], &names[699]] {
        script.take((index, name));
    }
    let outer = script.make((root, b"outer"), NewNode::Directory);
    script.move_to([(root, b"index"), (outer, b"index")]);
    script.life.sync(SyncScope::All).unwrap();
    let new = (index, &names[0][..]);
    let refused = script.life.create(new, NewNode::File);
    assert_eq!(refused, Err(WriteError::Indexed));
    assert_eq!(script.life.link(new, shared), Err(WriteError::Indexed));
    let inside = [(index, &names[1][..]), (index, &names[0][..])];
    let refused = script.life.rename(inside, Usage::InUse);
    assert_eq!(refused, Err(WriteError::Indexed));
    // An entry in the place of another one needs no hash.
    let file = script.make((outer, b"file"), NewNode::File);
    script.move_to([(outer, b"file"), (index, &names[2])]);

    script.life.drop_index(index).unwrap();
    script.pause();
    script.life.drop_index(index).unwrap();
    script.life.change(file, NOTHING).unwrap();
    script.life.link((index, &names[0]), shared).unwrap();
    script.pause();
    for number in 0..6 {
        script
            .life
            .create((index, &long_name(number)), NewNode::File)
            .unwrap();
    }
    script.pause();
    script.move_to([(index, &names[1]), (index, b"1")]);
    script.move_to([(outer, b"index"), (root, b"index")]);
    script.life.list(index).unwrap();

    script.end()
}

pub(super) fn index_volume() -> super::disk::Image {
    super::disk::Image::new(unpack(INDEX))
}

impl Life {
    /// The names of a directory in the model.
    pub(super) fn names_in(&self, directory: InodeId) -> Vec<Vec<u8>> {
        self.tree()
            .names
            .keys()
            .filter(|(parent, _)| *parent == directory.number.0)
            .map(|(_, name)| name.clone())
            .collect()
    }
}

/// The traces for other tools.
pub(super) const NAMES: [(&str, Traced, &[&str]); 5] = [
    ("files", files, &["list-4k", "file-1k"]),
    ("renames", renames, &["list-1k", "file-4k"]),
    ("growing", growing, &["list-4k", "file-1k"]),
    ("full-names", full, &["list-1k", "file-4k"]),
    ("indexed", indexed, &["index-1k"]),
];

/// The traces for the planted mistakes.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Files,
    Renames,
    Full,
    Indexed,
}

/// One trace, and every required cut of it.
pub(super) fn part(part: Part) -> Result<(), String> {
    let trace = match part {
        Part::Files => files("list-1k"),
        Part::Renames => renames("file-1k"),
        Part::Full => full("list-1k"),
        Part::Indexed => indexed("index-1k"),
    };
    audit(&trace)?;

    Checker::new(&trace, Depth::Flat)
        .all(Plan::full(10, 311))
        .map(drop)
}

/// What each change can cost at most: the credits of ADR 0058.
fn most_credits(what: &str) -> usize {
    match what {
        "create a file" | "create a short link" => 28,
        "create a long link" => 30,
        "create a directory" => 31,
        "link" => 26,
        "remove" => 5,
        "rename" => 29,
        "drop index" => 34,
        _ => 0,
    }
}

pub(super) fn check_costs(trace: &Trace) {
    for (what, cost) in &trace.names {
        assert!(cost.credits <= most_credits(what), "{what}: {cost:?}");
    }
}

fn every_cut_is_legal(what: &str, name: &str, traced: Traced) {
    let trace = traced(name);
    audit(&trace).unwrap_or_else(|error| panic!("{what} on {name}: {error}"));
    let counts = Checker::new(&trace, Depth::Sample)
        .all(Plan::full(40, 310))
        .unwrap_or_else(|error| panic!("{what} on {name}: {error}"));
    let costs: Vec<String> = trace
        .names
        .iter()
        .map(|(what, cost)| format!("{what} {}/{}", cost.credits, cost.visits))
        .collect();
    eprintln!(
        "{what} on {name}: {} states, {} events, credits/visits: {}, {counts:?}",
        trace.states.len(),
        trace.events.len(),
        costs.join(", ")
    );
    check_costs(&trace);
}

fn on_all_volumes(what: &str, traced: Traced) {
    thread::scope(|scope| {
        for (name, _) in VOLUMES {
            scope.spawn(move || every_cut_is_legal(what, name, traced));
        }
    });
}

#[test]
fn files_and_links_come_and_go() {
    on_all_volumes("files", files);
}

#[test]
fn every_rename_is_whole() {
    on_all_volumes("renames", renames);
}

#[test]
fn a_directory_grows_and_becomes_empty() {
    on_all_volumes("growing", growing);
}

#[test]
fn names_need_space_only_for_new_blocks() {
    on_all_volumes("full names", full);
}

#[test]
fn an_index_goes_before_a_new_name() {
    every_cut_is_legal("indexed", "index-1k", indexed);
}

/// Nothing goes with it, so `fdatasync` has nothing to commit.
#[test]
fn a_missing_index_is_no_change() {
    let mut life = Life::new(super::files::volume("list-1k"), 306);
    life.open().unwrap();
    let root = life.root();
    life.sync(SyncScope::All).unwrap();
    life.change(root, NOTHING).unwrap();
    life.drop_index(root).unwrap();
    life.sync(SyncScope::Data).unwrap();
    assert_ne!(life.volume.as_ref().unwrap().waiting().changes, 0);
}
