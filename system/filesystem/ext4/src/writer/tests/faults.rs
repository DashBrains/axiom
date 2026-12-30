//! Every read, write, and flush of a short mix fails once.

use alloc::collections::BTreeSet;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use super::super::names::NewNode;
use super::super::orphans::Usage;
use super::super::volume::{Progress, SyncScope};
use super::super::{Cause, OpenError, WriteError};
use super::cuts::{self, Plan};
use super::directories::index_volume;
use super::disk::{Fault, Image};
use super::files::{orphan_volume, volume};
use super::life::{Life, NOTHING};
use super::recovery::{Checker, Depth};
use super::std;
use super::walk::Tree;
use super::writes::{data_volume, hidden_volume};
use crate::InodeId;
use crate::journal::Refusal;

const FAULTS: [Fault; 3] = [Fault::Fails, Fault::FailsAndLoses, Fault::SucceedsAndLoses];

#[derive(Clone, Copy, Debug)]
enum Call {
    Open,
    Change,
    /// Changes times alone.
    Touch,
    Read,
    Sync(SyncScope),
    Checkpoint,
    Unmount,
    /// Takes a name of a file that is in use.
    Unlink(&'static str),
    Shorten(&'static str, usize),
    /// The size is in halves of a block.
    ShortenTo(&'static str, u64),
    /// Frees more of a file that is shorter now.
    GoOn(&'static str),
    Release(&'static str),
    /// Writes from one place on. All places are in halves of a block.
    Write(&'static str, u64, usize),
    Grow(&'static str, u64),
    /// Compares the bytes of a file with the model.
    ReadBytes(&'static str),
    /// Changes of names, each a path like `lost+found/one`.
    Create(&'static str, NewNode<'static>),
    Link(&'static str, &'static str),
    Remove(&'static str),
    Rename(&'static str, &'static str),
    DropIndex(&'static str),
    List(&'static str),
    /// Frees all of the first file without a name.
    ReleaseFirst,
}

/// Calls for one volume.
#[derive(Clone, Copy)]
struct Mix {
    volume: fn(&str) -> Image,
    calls: &'static [Call],
    /// The first call that gets faults.
    from: usize,
}

const METADATA: Mix = Mix {
    volume,
    calls: &CALLS,
    from: 0,
};

const ORPHANS: Mix = Mix {
    volume: orphan_volume,
    calls: &[
        Call::Open,
        Call::Shorten("cut1", 2),
        Call::Sync(SyncScope::Data),
        Call::GoOn("cut1"),
        Call::Unlink("cut1"),
        Call::Unlink("share1"),
        Call::Sync(SyncScope::All),
        Call::Release("cut1"),
        Call::Release("cut1"),
        Call::Checkpoint,
        Call::Release("share1"),
        Call::Unlink("dir"),
        Call::Unlink("alone"),
        Call::Release("share1"),
        Call::Sync(SyncScope::All),
        Call::Release("alone"),
        Call::Shorten("cut3", 0),
        Call::GoOn("cut3"),
        // The directory and the rest of the last file still wait.
        Call::Unmount,
    ],
    from: 1,
};

const WRITES: Mix = Mix {
    volume: data_volume,
    calls: &[
        Call::Open,
        // In place, with both ends inside a block.
        Call::Write("flat", 1, 4),
        Call::Sync(SyncScope::Data),
        // Into the hole, the unwritten extent, and behind the end.
        Call::Write("flat", 9, 2),
        Call::Write("flat", 15, 1),
        Call::ReadBytes("flat"),
        Call::Write("flat", 29, 6),
        Call::Sync(SyncScope::Data),
        Call::Checkpoint,
        Call::ReadBytes("flat"),
        // The old bytes behind the end wait for the commit.
        Call::ShortenTo("flat", 5),
        Call::GoOn("flat"),
        Call::Write("flat", 3, 9),
        Call::ShortenTo("flat", 3),
        Call::Write("flat", 7, 1),
        Call::Write("flat", 7, 1),
        Call::Grow("cut0", 27),
        Call::ShortenTo("one", 0),
        Call::Write("one", 0, 5),
        Call::Write("one", 0, 5),
        Call::ReadBytes("one"),
        Call::Sync(SyncScope::All),
        Call::Write("one", 0, 2),
        Call::Unmount,
    ],
    from: 1,
};

/// Files with a whole block of old bytes behind the end.
const HIDDEN: Mix = Mix {
    volume: hidden_volume,
    calls: &[
        Call::Open,
        // The new size ends inside that block, and far behind it.
        Call::Grow("share1", 1),
        Call::Grow("flat", 17),
        // Far behind it, and from its middle on.
        Call::Write("share3", 41, 1),
        Call::Write("share2", 1, 1),
        // In front of it. The first call frees it, and with the second one the
        // tree gets a node.
        Call::Write("twice", 6, 1),
        Call::Write("twice", 6, 1),
        Call::ReadBytes("share1"),
        Call::ReadBytes("flat"),
        Call::Sync(SyncScope::Data),
        Call::ReadBytes("share3"),
        Call::ReadBytes("twice"),
        Call::Unmount,
    ],
    from: 1,
};

const LONG: NewNode<'static> = NewNode::Symlink(&[b'x'; 300]);

const NAMES: Mix = Mix {
    volume: data_volume,
    calls: &[
        Call::Open,
        Call::Create("d", NewNode::Directory),
        Call::Create("d/long", LONG),
        Call::Create("d/file", NewNode::File),
        Call::Sync(SyncScope::Data),
        Call::Create("e", NewNode::Directory),
        Call::Link("d/other", "d/file"),
        Call::Rename("d/file", "e/file"),
        Call::Checkpoint,
        Call::List("d"),
        // Over a file, to another parent, and over an empty directory.
        Call::Rename("d/other", "lost+found/one"),
        Call::Create("d/sub", NewNode::Directory),
        Call::Rename("d/sub", "e/sub"),
        Call::Sync(SyncScope::All),
        Call::Rename("e/sub", "lost+found/dir"),
        Call::ReleaseFirst,
        Call::Remove("e/file"),
        Call::Remove("e"),
        Call::ReleaseFirst,
        Call::Unmount,
    ],
    from: 1,
};

/// A directory with 700 names loses its index, and takes a new one.
const INDEXED: Mix = Mix {
    volume: |_| index_volume(),
    calls: &[
        Call::Open,
        Call::Create("d", NewNode::Directory),
        Call::Rename("index", "d/index"),
        Call::DropIndex("d/index"),
        Call::Link("d/index/new", "shared"),
        Call::Sync(SyncScope::All),
        Call::Checkpoint,
        Call::Remove("d/index/new"),
        Call::Unmount,
    ],
    from: 1,
};

const CALLS: [Call; 22] = [
    Call::Open,
    Call::Change,
    Call::Change,
    Call::Sync(SyncScope::All),
    Call::Read,
    Call::Touch,
    Call::Sync(SyncScope::Data),
    Call::Change,
    Call::Touch,
    Call::Sync(SyncScope::Data),
    Call::Checkpoint,
    Call::Touch,
    Call::Sync(SyncScope::All),
    Call::Change,
    Call::Checkpoint,
    Call::Read,
    Call::Change,
    Call::Unmount,
    Call::Open,
    Call::Read,
    Call::Change,
    Call::Unmount,
];

/// What a call told its caller. `None` if it does not exist for the caller.
fn call(life: &mut Life, call: Call) -> Result<(), Failed> {
    let file = life.any_file();
    let half = life.layout().block as u64 / 2;
    let done = match call {
        Call::Open => return life.open().map_err(Failed::Open),
        Call::Change => {
            let mut fields = life.any_fields(file);
            fields.uid = Some(7);
            life.change(file, fields)
        }
        Call::Touch => life.change(file, NOTHING),
        Call::Read => life.read(file),
        Call::Sync(scope) => life.sync(scope),
        Call::Checkpoint => {
            // It has no caller of its own. An operation starts it.
            let volume = life.volume.as_mut().unwrap();
            volume
                .commit(crate::Timestamp {
                    seconds: 1_800_000_000,
                    nanoseconds: 0,
                })
                .and_then(|()| volume.checkpoint())
                .map_err(WriteError::from)
        }
        Call::Unmount => return life.unmount().map_err(Failed::Unmount),
        Call::Unlink(name) => life.unlink(name, Usage::InUse).map(drop),
        Call::Shorten(name, blocks) => life.shorten(life.planted(name), blocks),
        Call::ShortenTo(name, halves) => life.shorten_to(life.planted(name), halves * half),
        Call::Write(name, start, halves) => {
            let bytes = halves * life.layout().block / 2;
            life.write(life.planted(name), (start * half, bytes))
                .map(drop)
        }
        Call::Grow(name, halves) => life.grow(life.planted(name), halves * half),
        Call::ReadBytes(name) => {
            let bytes = 40 * life.layout().block;
            life.read_bytes(life.planted(name), (0, bytes))
        }
        Call::GoOn(name) => life.go_on(life.planted(name)).map(drop),
        Call::Release(name) => life.release(life.planted(name)).map(drop),
        Call::Create(path, node) => {
            let (directory, name) = parent_of(life, path);
            life.create((directory, name), node).map(drop)
        }
        Call::Link(path, file) => {
            let file = parent_of(life, file);
            let id = life.at(file).unwrap();
            life.link(parent_of(life, path), id)
        }
        Call::Remove(path) => life.remove(parent_of(life, path), Usage::InUse).map(drop),
        Call::Rename(from, to) => {
            let names = [from, to].map(|path| parent_of(life, path));
            life.rename(names, Usage::InUse).map(drop)
        }
        Call::DropIndex(path) => {
            let directory = parent_of(life, path);
            life.drop_index(life.at(directory).unwrap())
        }
        Call::List(path) => {
            let directory = parent_of(life, path);
            life.list(life.at(directory).unwrap())
        }
        Call::ReleaseFirst => release_first(life),
    };

    done.map_err(Failed::Call)
}

/// The directory of a path, and the last name of it.
fn parent_of<'a>(life: &Life, path: &'a str) -> (InodeId, &'a [u8]) {
    let mut parts: Vec<_> = path.split('/').map(str::as_bytes).collect();
    let name = parts.pop().unwrap();
    let directory = parts.into_iter().fold(life.root(), |directory, name| {
        life.at((directory, name)).unwrap()
    });

    (directory, name)
}

fn release_first(life: &mut Life) -> Result<(), WriteError> {
    let volume = life.volume.as_ref().unwrap();
    let number = volume.orphans.first().unwrap().number();
    // Its record says the generation, also when only memory has it.
    let id = InodeId {
        number,
        generation: life.generations[&number.0],
    };
    while life.release(id)? == Progress::More {}

    Ok(())
}

#[derive(Debug)]
enum Failed {
    Open(OpenError),
    Call(WriteError),
    Unmount(WriteError),
}

/// Runs the calls with one fault. A volume that froze must stay frozen, and a
/// failed read may have no effect at all. Also returns true if the fault ended
/// the life.
fn run(mix: Mix, base: &Life, (request, fault): (usize, Fault)) -> Result<(Life, bool), String> {
    let mut life = base.again();
    life.drive.plan(request, fault);
    for &step in mix.calls {
        let states = life.states.len();
        let Err(failed) = call(&mut life, step) else {
            let volume = life.volume.as_ref();
            if life.drive.lost() && volume.is_some_and(|volume| volume.waiting().frozen.is_none()) {
                return Err(format!("{step:?} hid that writes were lost"));
            }
            continue;
        };
        if !life.drive.faulted() {
            return Err(format!("{step:?} failed without a fault: {failed:?}"));
        }
        match failed {
            Failed::Open(OpenError::Refused(Refusal::Device))
            | Failed::Unmount(WriteError::Device) => return Ok((life, true)),
            Failed::Call(WriteError::Device) if life.states.len() == states => {}
            Failed::Open(_) | Failed::Unmount(_) | Failed::Call(_) => {
                return Err(format!("{step:?} gave {failed:?}"));
            }
        }
        let frozen = life.volume.as_ref().unwrap().waiting().frozen;
        match frozen {
            Some(Cause::Device) => return stays_frozen(life).map(|life| (life, true)),
            // A read failed, and no write was lost. The same call works now.
            None if !life.drive.lost() => {
                call(&mut life, step).map_err(|error| format!("again: {error:?}"))?;
            }
            _ => return Err(format!("{step:?} left {frozen:?}")),
        }
    }
    if !life.drive.faulted() {
        return Err("the fault never happened".into());
    }

    Ok((life, false))
}

fn stays_frozen(mut life: Life) -> Result<Life, String> {
    let requests = life.drive.requests();
    let frozen = Err(WriteError::ReadOnly(Cause::Device));
    for step in [
        Call::Sync(SyncScope::All),
        Call::Sync(SyncScope::Data),
        Call::Change,
        Call::Touch,
    ] {
        match call(&mut life, step) {
            Err(Failed::Call(error)) if Err(error) == frozen => {}
            other => return Err(format!("{step:?} on a frozen volume gave {other:?}")),
        }
    }
    // Old bytes could pass as new ones now. Metadata comes from memory.
    let nodes = &life.tree().nodes;
    let is_file = |id: &&InodeId| nodes[&id.number.0].mode >> 12 == 8;
    let file = *life.files.iter().find(is_file).unwrap();
    if life.read_bytes(file, (0, 100)) != Err(WriteError::Device) {
        return Err("a read hid that writes may be lost".into());
    }
    for id in life.files.clone() {
        life.read(id)
            .map_err(|error| format!("a read of a frozen volume gave {error:?}"))?;
    }
    if life.unmount() != frozen {
        return Err("a frozen volume was unmounted".into());
    }
    let after = life.drive.requests();
    if (after.writes, after.flushes) != (requests.writes, requests.flushes) {
        return Err("a frozen volume was written".into());
    }

    Ok(life)
}

/// The mix with a fault in each request, then every cut from there on.
pub(super) fn one_fault_anywhere(name: &str) -> Result<usize, String> {
    one_fault_in(name, METADATA)
}

fn one_fault_in(name: &str, mix: Mix) -> Result<usize, String> {
    let base = Life::new((mix.volume)(name), 51);
    let requests = {
        let mut life = base.again();
        let mut first = 0;
        for (index, &step) in mix.calls.iter().enumerate() {
            if index == mix.from {
                first = life.drive.total();
            }
            call(&mut life, step).unwrap();
        }
        first..life.drive.total()
    };
    let mut disks = 0;
    for request in requests {
        for fault in FAULTS {
            let context = |error| format!("{name}, {fault:?} at request {request}: {error}");
            let (life, stopped) = run(mix, &base, (request, fault)).map_err(context)?;
            let trace = life.trace();
            // Without an effect, the rest of the mix is like any other.
            let from = if stopped {
                life.drive.faulted_at()
            } else {
                trace.events.len()
            };
            let plan = Plan {
                from,
                ..Plan::full(0, 52)
            };
            let counts = Checker::new(&trace, Depth::Flat)
                .all(plan)
                .map_err(context)?;
            disks += counts.disks;
        }
    }

    Ok(disks)
}

/// The same for a short mix of writes.
pub(super) fn one_fault_in_writes(name: &str) -> Result<usize, String> {
    one_fault_in(name, WRITES)
}

#[test]
fn every_request_fails_once_with_a_block_behind_the_end() {
    for name in ["list-1k", "file-4k"] {
        let disks = one_fault_in(name, HIDDEN).unwrap();
        std::eprintln!("faults with a block behind the end on {name}: {disks} disks");
    }
}

/// The same for a mix of names.
pub(super) fn one_fault_in_names(name: &str) -> Result<usize, String> {
    one_fault_in(name, NAMES)
}

#[test]
fn every_request_of_a_name_fails_once() {
    std::thread::scope(|scope| {
        for name in ["list-1k", "file-4k"] {
            scope.spawn(move || {
                let disks = one_fault_in_names(name).unwrap();
                std::eprintln!("faults with names on {name}: {disks} disks");
            });
        }
        scope.spawn(|| {
            let disks = one_fault_in("index-1k", INDEXED).unwrap();
            std::eprintln!("faults with an index: {disks} disks");
        });
    });
}

#[test]
fn every_request_of_a_write_fails_once_with_a_list() {
    let disks = one_fault_in_writes("list-4k").unwrap();
    std::eprintln!("faults with writes on list-4k: {disks} disks");
}

#[test]
fn every_request_of_a_write_fails_once_with_an_orphan_file() {
    let disks = one_fault_in_writes("file-1k").unwrap();
    std::eprintln!("faults with writes on file-1k: {disks} disks");
}

fn orphans_survive_faults(name: &str) {
    let disks = one_fault_in(name, ORPHANS).unwrap();
    std::eprintln!("faults with orphans on {name}: {disks} disks");
}

#[test]
fn every_request_with_an_orphan_file_fails_once() {
    orphans_survive_faults("file-1k");
}

#[test]
fn every_request_with_an_orphan_list_fails_once() {
    orphans_survive_faults("list-4k");
}

#[test]
fn every_request_fails_once_on_file_1k() {
    let disks = one_fault_anywhere("file-1k").unwrap();
    std::eprintln!("faults on file-1k: {disks} disks");
}

#[test]
fn every_request_fails_once_on_list_4k() {
    let disks = one_fault_anywhere("list-4k").unwrap();
    std::eprintln!("faults on list-4k: {disks} disks");
}

/// Disks that need a recovery, each with the only legal state: one in use, and
/// every torn superblock.
fn unfinished(name: &str) -> Result<Vec<(Image, Tree)>, String> {
    let mut life = Life::new(volume(name), 53);
    life.open().unwrap();
    for _ in 0..2 {
        let file = life.any_file();
        life.change(file, NOTHING).unwrap();
        life.sync(SyncScope::All).unwrap();
    }
    let last = life.states[life.states.len() - 1].clone();
    let mut disks = vec![(life.drive.image(), last)];
    life.unmount().unwrap();

    let trace = life.trace();
    let mut seen = BTreeSet::new();
    cuts::each(&trace, Plan::full(0, 54), &mut |cut| {
        let new = cut.torn && cut.low == cut.high;
        if new && seen.insert(cut.image.fingerprint(|_| true)) {
            disks.push((cut.image.clone(), trace.states[cut.low].clone()));
        }
        Ok(())
    })?;

    Ok(disks)
}

/// One fault in each request of a mount that recovers, then every cut.
pub(super) fn one_fault_in_a_recovery(name: &str) -> Result<[usize; 2], String> {
    let mut counts = [0; 2];
    for (index, (image, tree)) in unfinished(name)?.into_iter().enumerate() {
        let base = Life::with_tree(image, tree, 55);
        one_fault_in_a_mount(&base, Cuts::All, &mut counts)
            .map_err(|error| format!("{name}, disk {index}, {error}"))?;
    }

    Ok(counts)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Cuts {
    All,
    /// Those after the fault. The others are the same without it.
    Later,
}

fn one_fault_in_a_mount(
    base: &Life,
    cuts: Cuts,
    [runs, disks]: &mut [usize; 2],
) -> Result<(), String> {
    let requests = {
        let mut life = base.again();
        life.open().map_err(|error| format!("{error:?}"))?;
        life.drive.total()
    };
    for request in 0..requests {
        for fault in FAULTS {
            let context = |error| format!("{fault:?} at {request}: {error}");
            let mut life = base.again();
            life.drive.plan(request, fault);
            let harmless = match life.open() {
                Ok(()) => fault == Fault::SucceedsAndLoses && !life.drive.lost(),
                Err(error) => error == OpenError::Refused(Refusal::Device),
            };
            if !life.drive.faulted() || !harmless {
                return Err(context("the mount hid the fault".into()));
            }
            let from = match cuts {
                Cuts::All => 0,
                Cuts::Later if life.volume.is_some() => life.trace().events.len(),
                Cuts::Later => life.drive.faulted_at(),
            };
            let plan = Plan {
                from,
                ..Plan::full(0, 56)
            };
            let counts = Checker::new(&life.trace(), Depth::Flat)
                .all(plan)
                .map_err(context)?;
            *runs += 1;
            *disks += counts.disks;
        }
    }

    Ok(())
}

/// The same for a mount that finishes orphans.
fn cleanup_survives_faults(name: &str) {
    let mut life = Life::new(orphan_volume(name), 57);
    life.open().unwrap();
    for (name, blocks) in [("cut1", 2), ("cut3", 0), ("both1", 1)] {
        life.shorten(life.planted(name), blocks).unwrap();
    }
    for name in ["both1", "share1", "dir"] {
        life.unlink(name, Usage::Unused).unwrap();
    }
    life.sync(SyncScope::All).unwrap();

    let mut base = Life::with_tree(life.drive.image().flatten(), life.tree().clone(), 58);
    base.area = life.area.clone();
    let mut counts = [0; 2];
    one_fault_in_a_mount(&base, Cuts::Later, &mut counts).unwrap();
    let [runs, disks] = counts;
    std::eprintln!("faults in a cleanup of {name}: {runs} runs, {disks} disks");
}

#[test]
fn every_request_of_a_cleanup_fails_once_with_a_list() {
    cleanup_survives_faults("list-1k");
}

#[test]
fn every_request_of_a_cleanup_fails_once_with_an_orphan_file() {
    cleanup_survives_faults("file-4k");
}

fn recovery_survives_faults(name: &str) {
    let [runs, disks] = one_fault_in_a_recovery(name).unwrap();
    std::eprintln!("faults in a recovery of {name}: {runs} runs, {disks} disks");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_list_1k() {
    recovery_survives_faults("list-1k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_file_1k() {
    recovery_survives_faults("file-1k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_list_4k() {
    recovery_survives_faults("list-4k");
}

#[test]
fn every_request_of_a_recovery_fails_once_on_file_4k() {
    recovery_survives_faults("file-4k");
}
