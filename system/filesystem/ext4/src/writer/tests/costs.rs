//! What a change costs, on volumes with the groups that `mke2fs` makes by
//! default. ADR 0058 has these numbers for the filesystem service.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::super::names::{Create, NewNode, Remove, Rename};
use super::super::orphans::Usage;
use super::super::scan::{Answer, Question, ScanId};
use super::super::volume::{Handle, Progress, SyncScope};
use super::super::write::{Reserve, WriteAt, WriteStep};
use super::disk::{Drive, Image, Requests};
use super::files::unpack;
use super::life::{Mounted, open};
use super::std::eprintln;
use crate::{Timestamp, Unmounted};

const MIB: usize = 1024 * 1024;
const NOW: Timestamp = Timestamp {
    seconds: 1_800_000_000,
    nanoseconds: 0,
};

/// The most of one call, and the sum of the requests of all.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Cost {
    credits: usize,
    visits: u16,
    requests: Requests,
}

impl Cost {
    fn row(&self) -> Row {
        let requests = self.requests;

        [
            self.credits,
            self.visits.into(),
            requests.reads,
            requests.writes,
            requests.written / 1024,
            requests.flushes,
        ]
    }
}

struct Meter {
    drive: Drive,
    volume: Option<Mounted>,
    rows: Vec<(&'static str, Cost)>,
}

impl Meter {
    fn new(packed: &[u8]) -> Self {
        Self {
            drive: Drive::new(Image::new(unpack(packed))),
            volume: None,
            rows: Vec::new(),
        }
    }

    /// No cost yet, with the requests so far.
    fn before(&self) -> Cost {
        Cost {
            requests: self.drive.requests(),
            ..Cost::default()
        }
    }

    fn mount(&mut self, what: &'static str) {
        let before = self.before();
        self.volume = Some(open(self.drive.clone(), NOW, [58; 12]).unwrap());
        self.note(what, before);
    }

    fn unmount(&mut self, what: &'static str) {
        let before = self.before();
        let end = self.volume.take().unwrap().unmount(NOW);
        assert!(matches!(end, Ok(Unmounted::Clean(_))));
        self.note(what, before);
    }

    /// Adds a row with the requests since `before`.
    fn note(&mut self, what: &'static str, cost: Cost) {
        let requests = self.drive.requests().since(cost.requests);
        self.rows.push((what, Cost { requests, ..cost }));
    }

    /// Runs calls and writes down what they cost.
    fn cost<T>(&mut self, what: &'static str, work: impl FnOnce(&mut Mounted) -> T) -> T {
        let before = self.before();
        let volume = self.volume.as_mut().unwrap();
        volume.reader.device.changed.largest = 0;
        volume.most_visits = 0;
        let done = work(volume);
        let cost = Cost {
            credits: volume.reader.device.changed.largest,
            visits: volume.most_visits,
            ..before
        };
        self.note(what, cost);

        done
    }

    fn sync(&mut self, what: &'static str, scope: SyncScope) {
        self.cost(what, |volume| volume.sync(scope, NOW).unwrap());
    }
}

/// Looks for a name in small directories. One call is enough for that.
fn find(volume: &mut Mounted, (directory, name): (Handle, &str)) -> ScanId {
    let question = Question::Find {
        directory,
        name: name.as_bytes(),
    };
    let scan = volume.scan(question).unwrap();
    let answer = volume.continue_scan(scan).unwrap();
    assert_ne!(answer, Answer::More);

    scan
}

fn create(volume: &mut Mounted, at: (Handle, &str), node: NewNode<'_>) -> Handle {
    let scan = find(volume, at);
    let new = Create {
        scan,
        node,
        mode: 0o755,
        uid: 0,
        gid: 0,
        reserve: Reserve::Keep,
        now: NOW,
    };

    volume.create(new).unwrap()
}

fn rename(volume: &mut Mounted, directory: Handle, [old, new]: [&str; 2]) -> Option<Handle> {
    let [from, to] = [old, new].map(|name| find(volume, (directory, name)));
    let change = Rename {
        from,
        to,
        empty: None,
        ancestry: None,
        usage: Usage::Unused,
        reserve: Reserve::Keep,
        now: NOW,
    };

    volume.rename(change).unwrap()
}

/// Removes a file that nobody uses, and gives its blocks back.
fn remove(volume: &mut Mounted, at: (Handle, &str)) {
    let scan = find(volume, at);
    let gone = volume.remove(Remove {
        scan,
        empty: None,
        usage: Usage::Unused,
        now: NOW,
    });
    release(volume, gone.unwrap().unwrap());
}

fn release(volume: &mut Mounted, file: Handle) {
    while volume.release(file, NOW).unwrap() == Progress::More {}
}

/// Writes all of it, and returns the number of calls.
fn write(volume: &mut Mounted, file: Handle, data: &[u8]) -> usize {
    let mut done = 0;
    let mut calls = 0;
    while done < data.len() {
        let step = volume.write(WriteAt {
            file,
            offset: done as u64,
            data: &data[done..],
            reserve: Reserve::Keep,
            now: NOW,
        });
        let Ok(WriteStep::Written(count)) = step else {
            panic!("{step:?}");
        };
        done += count;
        calls += 1;
    }

    calls
}

fn measure(packed: &[u8]) -> Meter {
    let data = vec![0x5a; MIB];
    let mut meter = Meter::new(packed);
    meter.mount("Mount");
    let volume = meter.volume.as_mut().unwrap();
    let root = volume.root();
    let home = create(volume, (root, "home"), NewNode::Directory);
    create(volume, (home, "earlier"), NewNode::File);
    volume.sync(SyncScope::All, NOW).unwrap();
    volume.checkpoint().unwrap();

    let file = meter.cost("Create a file", |volume| {
        create(volume, (home, "a"), NewNode::File)
    });
    meter.sync("fsync after it", SyncScope::All);
    let calls = meter.cost("Write 1 MiB to it", |volume| write(volume, file, &data));
    assert_eq!(calls * 64 * meter.drive.block(), MIB);
    meter.sync("fsync after it", SyncScope::All);
    meter.cost("Write 1 MiB over it", |volume| write(volume, file, &data));
    meter.sync("fdatasync after it", SyncScope::Data);
    meter.cost("Rename it", |volume| rename(volume, home, ["a", "b"]));
    meter.sync("fsync after it", SyncScope::All);
    meter.cost("Rename a file over it", |volume| {
        let gone = rename(volume, home, ["earlier", "b"]);
        release(volume, gone.unwrap());
    });
    meter.sync("fsync after it", SyncScope::All);
    meter.cost("Remove a file", |volume| remove(volume, (home, "b")));
    meter.sync("fsync after it", SyncScope::All);
    meter.sync("fsync without a change", SyncScope::All);
    meter.cost("Create 64 files", |volume| {
        for index in 0..64 {
            create(volume, (home, &format!("file {index}")), NewNode::File);
        }
    });
    meter.sync("fsync after them", SyncScope::All);
    meter.cost("Checkpoint", |volume| volume.checkpoint().unwrap());
    meter.unmount("Unmount");
    meter.mount("Mount again");
    let volume = meter.volume.as_mut().unwrap();
    let home = volume.handle(home.id().number).unwrap();
    create(volume, (home, "last"), NewNode::File);
    meter.unmount("Unmount with a change");

    meter
}

/// Changed blocks and visits of the dearest call, then reads, writes, KiB that they
/// write, and flushes of all calls.
type Row = [usize; 6];

/// The numbers for blocks of 1 KiB and of 4 KiB. The record repeats them.
const COSTS: [(&str, Row, Row); 20] = [
    ("Mount", [0, 0, 10, 6, 6, 6], [0, 0, 9, 6, 24, 6]),
    ("Create a file", [5, 10, 4, 0, 0, 0], [5, 10, 4, 0, 0, 0]),
    ("fsync after it", [0, 0, 0, 7, 7, 2], [0, 0, 0, 7, 28, 2]),
    (
        "Write 1 MiB to it",
        [4, 9, 2, 32, 1024, 0],
        [4, 9, 2, 32, 1024, 0],
    ),
    ("fsync after it", [0, 0, 0, 6, 6, 2], [0, 0, 0, 6, 24, 2]),
    (
        "Write 1 MiB over it",
        [1, 5, 0, 32, 1024, 0],
        [1, 5, 0, 32, 1024, 0],
    ),
    ("fdatasync after it", [0, 0, 0, 0, 0, 1], [0, 0, 0, 0, 0, 1]),
    ("Rename it", [2, 12, 0, 0, 0, 0], [2, 12, 0, 0, 0, 0]),
    ("fsync after it", [0, 0, 0, 4, 4, 2], [0, 0, 0, 4, 16, 2]),
    (
        "Rename a file over it",
        [4, 17, 0, 0, 0, 0],
        [4, 17, 0, 0, 0, 0],
    ),
    ("fsync after it", [0, 0, 0, 8, 8, 2], [0, 0, 0, 8, 32, 2]),
    ("Remove a file", [4, 11, 0, 0, 0, 0], [4, 11, 0, 0, 0, 0]),
    ("fsync after it", [0, 0, 0, 7, 7, 2], [0, 0, 0, 7, 28, 2]),
    (
        "fsync without a change",
        [0, 0, 0, 0, 0, 0],
        [0, 0, 0, 0, 0, 0],
    ),
    ("Create 64 files", [7, 14, 16, 0, 0, 0], [6, 11, 4, 0, 0, 0]),
    (
        "fsync after them",
        [0, 0, 0, 25, 25, 2],
        [0, 0, 0, 11, 44, 2],
    ),
    ("Checkpoint", [0, 0, 0, 24, 24, 2], [0, 0, 0, 11, 44, 2]),
    ("Unmount", [0, 0, 1, 5, 5, 4], [0, 0, 1, 5, 20, 4]),
    ("Mount again", [0, 0, 10, 6, 6, 6], [0, 0, 9, 6, 24, 6]),
    (
        "Unmount with a change",
        [0, 0, 1, 19, 19, 7],
        [0, 0, 1, 19, 76, 7],
    ),
];

#[test]
fn the_costs_for_a_service_are_as_the_record_says() {
    let [small, large] = [
        &include_bytes!("../../../tests/images/index-1k.sparse")[..],
        include_bytes!("../../../tests/images/noble-4k.sparse"),
    ]
    .map(measure);

    assert_eq!(
        (small.rows.len(), large.rows.len()),
        (COSTS.len(), COSTS.len())
    );
    let mut all = true;
    for (((what, small), (_, large)), expected) in small.rows.iter().zip(&large.rows).zip(COSTS) {
        let [small, large] = [small, large].map(Cost::row);
        eprintln!("{what}: {small:?} at 1 KiB, {large:?} at 4 KiB");
        all &= (*what, small, large) == expected;
    }
    assert!(all, "the record has other numbers");
}
