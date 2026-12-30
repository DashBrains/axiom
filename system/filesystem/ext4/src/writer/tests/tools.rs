//! Hands disks to `e2fsck` and checks what it makes of them.
//!
//! `tools/ext4-images.sh check` runs `disks_go_to_other_tools`, then
//! `tools/mkext4/fixtures/crash.pl`, then `other_tools_find_the_same_files`,
//! with a directory in `AXIOM_EXT4_CRASH_DIR`. Without that variable the two
//! tests do nothing.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt::Write as _;

use super::super::opening::{OpenStep, Opening};
use super::bytes::{be32, le16};
use super::cuts::{Cut, Kind, Plan, each};
use super::disk::{Drive, Image, SECTOR};
use super::files::VOLUMES;
use super::foreign::{Totals, takeover};
use super::journal::{self, Header, Number, Writer};
use super::life::Trace;
use super::orphans::TRACES;
use super::simulation::mix;
use super::std::path::PathBuf;
use super::std::{env, eprintln, fs, thread};
use super::walk::{Layout, Tree, walk, walk_owners};
use crate::Timestamp;

/// What the tool does with a disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Task {
    /// As the cut left it: repair it, then check it.
    Raw,
    /// The same with a torn commit block. The tool calls the transaction
    /// corrupt and does not replay it.
    TornCommit,
    /// After our recovery and unmount: check it.
    Recovered,
    /// A first descriptor with an old last sector, and an old commit block with
    /// its number. The tool reports that and replays nothing.
    OldCommit,
    /// The same as a raw disk, but the tool would not finish what waits as a
    /// mount does: a file with a name, or any file next to a torn commit block.
    /// So another tool only replays the journal, and this one checks the result.
    Replayed,
}

/// The inodes that wait after the journal was replayed.
#[derive(Default)]
struct Waits {
    /// Without a name.
    gone: Vec<u32>,
    /// With blocks behind the end, and a size that covers them.
    cut: Vec<(u32, usize)>,
}

impl Waits {
    fn read(replayed: &Image, layout: &Layout) -> Self {
        let mut waits = Self::default();
        let last = u32::try_from(layout.groups).unwrap() * layout.inodes_per_group;
        for number in layout.first_inode..=last {
            let record = layout.record(replayed, number);
            if le16(&record, 0) != 0 && le16(&record, 0x1a) == 0 {
                waits.gone.push(number);
            }
        }
        for (&number, node) in &walk_owners(replayed).unwrap().tree.nodes {
            let end = match node.content.last() {
                Some((logical, _)) => (logical + 1) * layout.block,
                None => 0,
            };
            let size = usize::try_from(node.size).unwrap();
            if size.next_multiple_of(layout.block) < end {
                waits.cut.push((number, end));
            }
        }

        waits
    }

    /// Writes the fields that `crash.pl` reads.
    fn write(&self, line: &mut String) {
        let gone: Vec<_> = self.gone.iter().map(u32::to_string).collect();
        let cut = self.cut.iter();
        let cut: Vec<_> = cut
            .map(|(number, size)| format!("{number}:{size}"))
            .collect();
        for (name, inodes) in [("gone", gone), ("cut", cut)] {
            if !inodes.is_empty() {
                write!(line, " {name}={}", inodes.join(",")).unwrap();
            }
        }
    }
}

struct Disk<'a> {
    task: Task,
    image: &'a Image,
    legal: &'a [Tree],
    /// After our own recovery.
    ours: &'a Image,
    /// Before our own recovery finished what waits.
    replayed: &'a Image,
    waits: &'a Waits,
}

/// Which disks of a trace the tools see.
#[derive(Clone, Copy)]
struct Sample {
    random: usize,
    /// One of this many different disks.
    every: usize,
}

type Visit<'a> = &'a mut dyn FnMut(&Disk<'_>);

/// Calls `visit` for the disks of a trace, in the same order each time.
fn disks(trace: &Trace, sample: Sample, visit: Visit<'_>) {
    let layout = Layout::read(&trace.base);
    let mut raw = BTreeSet::new();
    let mut recovered = BTreeSet::new();
    each(trace, Plan::full(sample.random, 81), &mut |cut| {
        let legal = &trace.states[cut.low..=cut.high];
        let new = raw.insert(cut.image.fingerprint(|_| true));
        if !new || !raw.len().is_multiple_of(sample.every) {
            return Ok(());
        }
        let (replayed, ours) = recover(cut.image);
        let waits = match &replayed {
            Some(replayed) => Waits::read(replayed, &layout),
            None => Waits::default(),
        };
        let replayed = replayed.as_ref().unwrap_or(&ours);
        let torn = has_torn_commit(cut.image, &layout);
        let waiting = !(waits.gone.is_empty() && waits.cut.is_empty());
        // The tool needs a second superblock for a torn one, so it gets these
        // after our recovery alone.
        if !cut.torn {
            visit(&Disk {
                task: if !waits.cut.is_empty() || torn && waiting {
                    Task::Replayed
                } else if torn {
                    Task::TornCommit
                } else {
                    Task::Raw
                },
                image: cut.image,
                legal,
                ours: &ours,
                replayed,
                waits: &waits,
            });
        }
        let old = with_old_commit(cut, &layout).filter(|_| !waiting);
        if let Some(image) = old {
            visit(&Disk {
                task: Task::OldCommit,
                image: &image,
                legal,
                ours: &ours,
                replayed,
                waits: &waits,
            });
        }

        let seen = ours.fingerprint(|offset| layout.log_place(offset).is_none_or(|at| at == 0));
        if recovered.insert(seen) {
            visit(&Disk {
                task: Task::Recovered,
                image: &ours,
                legal,
                ours: &ours,
                replayed,
                waits: &waits,
            });
        }

        Ok(())
    })
    .unwrap();
}

/// Returns the disk after our recovery and unmount. If something waits, also the
/// disk before the first step that finishes it.
fn recover(image: &Image) -> (Option<Image>, Image) {
    let drive = Drive::new(image.clone());
    let now = Timestamp {
        seconds: 1_800_000_000,
        nanoseconds: 0,
    };
    let mut opening = Opening::new(drive.clone(), now, [82; 12]).unwrap();
    let mut replayed = None;
    let volume = loop {
        match opening.step().unwrap() {
            OpenStep::More(next) => {
                if next.finishes_orphans() && replayed.is_none() {
                    replayed = Some(drive.image());
                }
                opening = next;
            }
            OpenStep::Ready(volume) => break volume,
        }
    };
    volume.unmount(now).map_err(|failed| failed.error).unwrap();

    (replayed, drive.image())
}

fn has_torn_commit(image: &Image, layout: &Layout) -> bool {
    let header = journal::header(image, layout);
    let log = journal::read_log(image, layout, header);
    let done = u32::try_from(log.done.len()).unwrap();

    log.open.is_some_and(|at| {
        let block = layout.log_block(image, at);
        let start = [0, 4, 8].map(|field| be32(&block, field));
        header.start == 1 && start == [journal::MAGIC, 2, header.sequence.wrapping_add(done)]
    })
}

/// Adds the old commit block that the first descriptor of a log can meet.
fn with_old_commit(cut: &Cut<'_>, layout: &Layout) -> Option<Image> {
    if cut.kind != Kind::OldTail {
        return None;
    }
    let header = journal::header(cut.image, layout);
    let descriptor = layout.log_block(cut.image, 1);
    let starts = be32(&descriptor, 8) == header.sequence;
    let log = journal::read_log(cut.image, layout, header);
    if header.start == 0 || !starts || log.end != 1 || log.open.is_some() {
        return None;
    }
    let count = descriptor[12..]
        .chunks(16)
        .position(|tag| be32(tag, 4) & 8 != 0)?;
    // The UUID field after the first tag counts as one more.
    let images = count.max(1);
    let older = Header {
        uuid: [7; 16],
        ..header
    };
    let number = Number {
        seed: older.seed(),
        sequence: header.sequence,
    };
    let mut image = cut.image.clone();
    let commit = journal::commit_block(layout.block, number, Writer::Other);
    image.write(layout.journal[1 + images + 1] * layout.block, &commit);

    Some(image)
}

/// Runs `work` for the name, the trace, and the sample of each long test,
/// all at the same time.
fn for_each_trace(work: impl Fn(&str, &Trace, Sample) + Sync) {
    let work = &work;
    thread::scope(|scope| {
        for (stream, (name, _)) in (1..).zip(VOLUMES) {
            scope.spawn(move || {
                let trace = mix(name, stream, 200).trace();
                work(
                    &format!("mix-{name}"),
                    &trace,
                    Sample {
                        random: 60,
                        every: 1,
                    },
                );
            });
        }
        for name in ["list-4k", "file-1k"] {
            scope.spawn(move || {
                let trace = takeover(name, Totals::Right).trace();
                work(
                    &format!("takeover-{name}"),
                    &trace,
                    Sample {
                        random: 10,
                        every: 1,
                    },
                );
            });
        }
        for (kind, traced, names) in TRACES {
            for name in names {
                scope.spawn(move || {
                    work(
                        &format!("{kind}-{name}"),
                        &traced(name),
                        Sample {
                            random: 10,
                            every: 2,
                        },
                    )
                });
            }
        }
    });
}

/// The sectors of many disks, each content once.
#[derive(Default)]
struct Pool {
    places: BTreeMap<Vec<u8>, usize>,
    bytes: Vec<u8>,
}

impl Pool {
    fn place(&mut self, sector: &[u8]) -> usize {
        if let Some(&place) = self.places.get(sector) {
            return place;
        }
        let place = self.places.len();
        self.places.insert(sector.to_vec(), place);
        self.bytes.extend_from_slice(sector);

        place
    }
}

fn directory() -> Option<PathBuf> {
    env::var_os("AXIOM_EXT4_CRASH_DIR").map(PathBuf::from)
}

/// Writes the base of each trace, the pool, and one line for each disk with
/// its task, the form of its orphans, the inodes that wait, and its sectors.
#[test]
fn disks_go_to_other_tools() {
    let Some(directory) = directory() else {
        return;
    };
    for_each_trace(|name, trace, sample| {
        let orphans = match Layout::read(&trace.base).orphan_file {
            Some(_) => "file",
            None => "list",
        };
        let mut pool = Pool::default();
        let mut lines = String::new();
        let mut count = 0;
        disks(trace, sample, &mut |disk| {
            count += 1;
            write!(lines, "{:?} {orphans}", disk.task).unwrap();
            if disk.task != Task::Recovered {
                disk.waits.write(&mut lines);
            }
            for (offset, bytes) in disk.image.changes() {
                let place = pool.place(bytes);
                write!(lines, " {}:{place}", offset / SECTOR).unwrap();
            }
            lines.push('\n');
        });
        fs::write(directory.join(format!("{name}.base")), trace.base.base()).unwrap();
        fs::write(directory.join(format!("{name}.pool")), &pool.bytes).unwrap();
        fs::write(directory.join(format!("{name}.disks")), lines).unwrap();
        eprintln!("{name}: {count} disks for e2fsck");
    });
}

/// The first sector that two replays left with different bytes. Each writes its
/// own superblock and journal header.
fn first_difference(one: &Image, two: &Image, layout: &Layout) -> Option<usize> {
    let bytes = |image: &Image, offset| image.bytes(offset, SECTOR);

    one.changes()
        .chain(two.changes())
        .map(|(offset, _)| offset)
        .filter(|&offset| layout.log_place(offset).is_none() && !(1024..2048).contains(&offset))
        .find(|&offset| bytes(one, offset) != bytes(two, offset))
}

/// Reads one line for each disk with the sectors that it has now.
#[test]
fn other_tools_find_the_same_files() {
    let Some(directory) = directory() else {
        return;
    };
    for_each_trace(|name, trace, sample| {
        let base = fs::read(directory.join(format!("{name}.base"))).unwrap();
        assert!(base == trace.base.base());
        let pool = fs::read(directory.join(format!("{name}.pool"))).unwrap();
        let lines = fs::read_to_string(directory.join(format!("{name}.done"))).unwrap();
        let mut lines = lines.lines();
        let layout = Layout::read(&trace.base);
        let mut trees = BTreeMap::new();
        let mut count = 0;
        disks(trace, sample, &mut |disk| {
            count += 1;
            let context = format!("{name}, disk {count}, {:?}", disk.task);
            let mut image = trace.base.clone();
            for entry in lines.next().unwrap().split_whitespace() {
                let (sector, place) = entry.split_once(':').unwrap();
                let place: usize = place.parse().unwrap();
                let sector: usize = sector.parse().unwrap();
                image.write(sector * SECTOR, &pool[place * SECTOR..][..SECTOR]);
            }
            if disk.task == Task::Replayed {
                assert_eq!(
                    first_difference(&image, disk.replayed, &layout),
                    None,
                    "{context}"
                );
                return;
            }
            let walked = walk(&image).unwrap_or_else(|error| panic!("{context}: {error}"));
            assert!(!walked.in_use, "{context}");
            assert!(disk.legal.contains(&walked.tree), "{context}");
            // Both recoveries find the same transactions.
            let key = disk
                .ours
                .fingerprint(|offset| layout.log_place(offset).is_none());
            let ours = trees
                .entry(key)
                .or_insert_with(|| walk(disk.ours).unwrap().tree);
            assert!(*ours == walked.tree, "{context}");
        });
        assert_eq!(lines.next(), None);
        eprintln!("{name}: e2fsck left {count} legal disks");
    });
}
