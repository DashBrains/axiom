//! Hands disks to `e2fsck` and checks what it makes of them.
//!
//! `tools/ext4-images.sh check` runs `disks_go_to_other_tools`, then
//! `tools/mkext4/fixtures/crash.pl`, then `other_tools_find_the_same_files`,
//! with a directory in `AXIOM_EXT4_CRASH_DIR`. Without that variable the two
//! tests do nothing.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use super::bytes::be32;
use super::cuts::{Cut, Kind, Plan, each};
use super::disk::{Image, SECTOR};
use super::files::VOLUMES;
use super::foreign::{Totals, takeover};
use super::journal::{self, Header, Number, Writer};
use super::life::{Life, Trace};
use super::simulation::mix;
use super::std::path::PathBuf;
use super::std::{env, eprintln, fs, thread};
use super::walk::{Layout, Tree, walk};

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
}

struct Disk<'a> {
    task: Task,
    image: &'a Image,
    legal: &'a [Tree],
    /// After our own recovery.
    ours: &'a Image,
}

type Visit<'a> = &'a mut dyn FnMut(&Disk<'_>);

/// Calls `visit` for every disk of a trace, in the same order each time.
fn disks(trace: &Trace, random: usize, visit: Visit<'_>) {
    let layout = Layout::read(&trace.base);
    let mut raw = BTreeSet::new();
    let mut recovered = BTreeSet::new();
    each(trace, Plan::full(random, 81), &mut |cut| {
        let legal = &trace.states[cut.low..=cut.high];
        if !raw.insert(cut.image.fingerprint(|_| true)) {
            return Ok(());
        }
        let mut life = Life::with_tree(cut.image.clone(), Tree::default(), 82);
        life.open().unwrap();
        life.unmount().unwrap();
        let ours = life.drive.image();
        // The tool needs a second superblock for a torn one, so it gets these
        // after our recovery alone.
        if !cut.torn {
            visit(&Disk {
                task: if has_torn_commit(cut.image, &layout) {
                    Task::TornCommit
                } else {
                    Task::Raw
                },
                image: cut.image,
                legal,
                ours: &ours,
            });
        }
        if let Some(image) = with_old_commit(cut, &layout) {
            visit(&Disk {
                task: Task::OldCommit,
                image: &image,
                legal,
                ours: &ours,
            });
        }

        let seen = ours.fingerprint(|offset| layout.log_place(offset).is_none_or(|at| at == 0));
        if recovered.insert(seen) {
            visit(&Disk {
                task: Task::Recovered,
                image: &ours,
                legal,
                ours: &ours,
            });
        }

        Ok(())
    })
    .unwrap();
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

/// Runs `work` for the name, the trace, and the random cuts of each long test,
/// all at the same time.
fn for_each_trace(work: impl Fn(&str, &Trace, usize) + Sync) {
    let work = &work;
    thread::scope(|scope| {
        for (stream, (name, _)) in (1..).zip(VOLUMES) {
            scope.spawn(move || {
                let trace = mix(name, stream, 200).trace();
                work(&format!("mix-{name}"), &trace, 60);
            });
        }
        for name in ["list-4k", "file-1k"] {
            scope.spawn(move || {
                let trace = takeover(name, Totals::Right).trace();
                work(&format!("takeover-{name}"), &trace, 10);
            });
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
/// its task, the form of its orphans, and its sectors.
#[test]
fn disks_go_to_other_tools() {
    let Some(directory) = directory() else {
        return;
    };
    for_each_trace(|name, trace, random| {
        let orphans = match Layout::read(&trace.base).orphan_file {
            Some(_) => "file",
            None => "list",
        };
        let mut pool = Pool::default();
        let mut lines = String::new();
        let mut count = 0;
        disks(trace, random, &mut |disk| {
            count += 1;
            write!(lines, "{:?} {orphans}", disk.task).unwrap();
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

/// Reads one line for each disk with the sectors that it has now.
#[test]
fn other_tools_find_the_same_files() {
    let Some(directory) = directory() else {
        return;
    };
    for_each_trace(|name, trace, random| {
        let base = fs::read(directory.join(format!("{name}.base"))).unwrap();
        assert!(base == trace.base.base());
        let pool = fs::read(directory.join(format!("{name}.pool"))).unwrap();
        let lines = fs::read_to_string(directory.join(format!("{name}.done"))).unwrap();
        let mut lines = lines.lines();
        let layout = Layout::read(&trace.base);
        let mut trees = BTreeMap::new();
        let mut count = 0;
        disks(trace, random, &mut |disk| {
            count += 1;
            let context = format!("{name}, disk {count}, {:?}", disk.task);
            let mut image = trace.base.clone();
            for entry in lines.next().unwrap().split_whitespace() {
                let (sector, place) = entry.split_once(':').unwrap();
                let place: usize = place.parse().unwrap();
                let sector: usize = sector.parse().unwrap();
                image.write(sector * SECTOR, &pool[place * SECTOR..][..SECTOR]);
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
