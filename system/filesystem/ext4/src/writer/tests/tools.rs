//! Hands disks to `e2fsck` and checks what it makes of them.
//!
//! `tools/ext4-images.sh check` runs `disks_go_to_other_tools`, then
//! `tools/mkext4/fixtures/crash.pl`, then `other_tools_find_the_same_files`,
//! with a directory in `AXIOM_EXT4_CRASH_DIR`. Without that variable the two
//! tests do nothing.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString as _};
use alloc::vec::Vec;
use core::fmt::Write as _;

use super::super::opening::{OpenStep, Opening};
use super::bytes::{be32, le16, le32, split16};
use super::cuts::{Cut, Kind, Plan, each};
use super::directories::NAMES;
use super::disk::{Drive, Image, SECTOR};
use super::files::VOLUMES;
use super::foreign::{Totals, takeover};
use super::journal::{self, Header, Number, Writer};
use super::life::Trace;
use super::orphans::TRACES;
use super::simulation::mix;
use super::std::path::PathBuf;
use super::std::{env, eprintln, fs, thread};
use super::walk::{Layout, Node, Tree, walk, walk_owners};
use super::writes::WRITES;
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

/// The inodes that wait after the journal was replayed, and what a check says
/// about them. A list has the next inode in the place of the deletion time.
#[derive(Default)]
struct Waits {
    /// Inodes without a name: number, user, group, mode, size, and next inode.
    gone: Vec<[u64; 6]>,
    /// Inodes with a name: number, a size that covers all blocks, and next inode.
    cut: Vec<[u64; 3]>,
    /// Blocks that only inodes without a name have.
    blocks: Vec<usize>,
    /// Attribute blocks that they share: block, count of users, and users with a
    /// name.
    attributes: Vec<[u64; 3]>,
    /// Groups with directories among them: group, count, and those with a name.
    directories: Vec<[u64; 3]>,
}

impl Waits {
    fn read(replayed: &Image, layout: &Layout) -> Self {
        let mut waits = Self::default();
        let owners = walk_owners(replayed).unwrap();
        let mut blocks = BTreeSet::new();
        let mut shared = BTreeMap::new();
        for number in layout.orphans(replayed) {
            let record = layout.record(replayed, number);
            let next = u64::from(le32(&record, 0x14));
            assert!(
                layout.orphan_file.is_none() || next == 0,
                "inode {number} is in no list"
            );
            let Some(node) = owners.tree.nodes.get(&number) else {
                assert_eq!(le16(&record, 0x1a), 0, "inode {number}");
                let mode = le16(&record, 0);
                waits.gone.push([
                    number.into(),
                    split16(&record, 0x02, 0x78).into(),
                    split16(&record, 0x18, 0x7a).into(),
                    mode.into(),
                    u64::from(le32(&record, 4)) | u64::from(le32(&record, 0x6c)) << 32,
                    next,
                ]);
                blocks.extend(layout.all_blocks_of(replayed, number));
                *shared.entry(le32(&record, 0x68)).or_insert(0) += 1;
                if mode >> 12 == 4 {
                    let group = (number as usize - 1) / layout.inodes_per_group as usize;
                    let raw = layout.descriptor(replayed, group);
                    let count = split16(&raw, 0x10, 0x30);
                    let left = owners.directories[group];
                    assert!(count > left);
                    waits
                        .directories
                        .push([group as u64, count.into(), left.into()]);
                }
                continue;
            };
            let end = end_of(node, layout).max(node.size);
            waits.cut.push([number.into(), end, next]);
        }

        // An entry that is missing would leave such a file behind.
        let has = |list: &[u64], number: u32| list.contains(&number.into());
        let [gone, cut] = [
            waits.gone.iter().map(|inode| inode[0]).collect::<Vec<_>>(),
            waits.cut.iter().map(|inode| inode[0]).collect(),
        ];
        for number in layout.first_inode..=layout.last_inode() {
            let record = layout.record(replayed, number);
            let nameless = le16(&record, 0) != 0 && le16(&record, 0x1a) == 0;
            assert!(!nameless || has(&gone, number), "inode {number}");
        }
        for (&number, node) in &owners.tree.nodes {
            assert!(
                !is_too_long(node, layout) || has(&cut, number),
                "inode {number}"
            );
        }

        shared.remove(&0);
        for (block, users) in shared {
            let count = le32(&replayed.bytes(block as usize * layout.block, 512), 4);
            if count > users {
                blocks.remove(&(block as usize));
                waits
                    .attributes
                    .push([block.into(), count.into(), (count - users).into()]);
            }
        }
        waits.blocks = blocks.into_iter().collect();

        waits
    }

    fn is_empty(&self) -> bool {
        self.gone.is_empty() && self.cut.is_empty()
    }

    /// Writes the fields that `crash.pl` reads.
    fn write(&self, line: &mut String) {
        let blocks: Vec<_> = self.blocks.iter().map(|&block| [block as u64]).collect();
        field(line, "gone", &self.gone);
        field(line, "cut", &self.cut);
        field(line, "blocks", &blocks);
        field(line, "attributes", &self.attributes);
        field(line, "directories", &self.directories);
    }
}

/// Directories of three blocks or more without an index. A repair rebuilds each
/// but `lost+found`, which is shorter or has an index then.
fn large_directories(image: &Image, layout: &Layout, lost_found: u32) -> Vec<u32> {
    // The feature `dir_index`.
    if le32(&image.bytes(1024, 1024), 0x5c) & 0x20 == 0 {
        return Vec::new();
    }

    (2..=layout.last_inode())
        .filter(|&number| number == 2 || number >= layout.first_inode && number != lost_found)
        // An unused record can hold anything.
        .filter(|&number| {
            let index = number - 1;
            let group = (index / layout.inodes_per_group) as usize;
            let bit = (index % layout.inodes_per_group) as usize;
            let raw = layout.descriptor(image, group);
            let bitmap = le32(&raw, 4) as usize * layout.block + bit / 8;
            let bits = image.bytes(bitmap / SECTOR * SECTOR, SECTOR)[bitmap % SECTOR];

            le16(&raw, 0x12) & 1 == 0 && bits & (1 << (bit % 8)) != 0
        })
        .filter(|&number| {
            let record = layout.record(image, number);
            let is_directory = le16(&record, 0) >> 12 == 4 && le16(&record, 0x1a) != 0;

            is_directory
                && le32(&record, 0x20) & 0x1000 == 0
                && le32(&record, 4) as usize >= 3 * layout.block
        })
        .collect()
}

/// Gives the directories that a repair rebuilt the shape that we left. The walk has
/// checked theirs, and the names are compared.
fn forget_new_shapes(tree: &mut Tree, ours: &Tree, large: &[u32]) {
    for number in large {
        let ours = &ours.nodes[number];
        let node = Rc::make_mut(tree.nodes.get_mut(number).unwrap());
        assert!(node.size < ours.size || node.flags & 0x1000 != 0);
        node.size = ours.size;
        node.flags = ours.flags;
        node.content.clone_from(&ours.content);
    }
}

/// The size that covers all blocks of an inode.
fn end_of(node: &Node, layout: &Layout) -> u64 {
    node.content
        .last()
        .map_or(0, |(logical, _)| ((logical + 1) * layout.block) as u64)
}

/// True for a written block behind the end that `e2fsck` always refuses. It
/// accepts unwritten ones, and one that starts exactly there if the tree has no
/// node. The walk knows the difference.
fn is_too_long(node: &Node, layout: &Layout) -> bool {
    node.content.iter().any(|&(logical, sum)| {
        let start = (logical * layout.block) as u64;
        sum.is_some() && start > node.size
    })
}

fn field<const N: usize>(line: &mut String, name: &str, items: &[[u64; N]]) {
    if items.is_empty() {
        return;
    }
    let items: Vec<_> = items
        .iter()
        .map(|item| item.map(|number| number.to_string()).join(":"))
        .collect();
    write!(line, " {name}={}", items.join(",")).unwrap();
}

struct Disk<'a> {
    task: Task,
    image: &'a Image,
    cut: &'a Cut<'a>,
    /// After our own recovery.
    ours: &'a Image,
    /// Before our own recovery finished what waits.
    replayed: &'a Image,
    waits: &'a Waits,
    /// The directories that a repair rebuilds.
    large: &'a [u32],
}

impl Disk<'_> {
    fn is_repaired(&self) -> bool {
        match self.task {
            Task::Raw | Task::TornCommit | Task::OldCommit => true,
            Task::Recovered | Task::Replayed => false,
        }
    }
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
    let lost_found = trace.states[0].names[&(2, b"lost+found".to_vec())];
    let mut raw = BTreeSet::new();
    let mut recovered = BTreeSet::new();
    each(trace, Plan::full(sample.random, 81), &mut |cut| {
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
        let large = large_directories(replayed, &layout, lost_found);
        let torn = has_torn_commit(cut.image, &layout);
        let waiting = !waits.is_empty();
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
                cut,
                ours: &ours,
                replayed,
                waits: &waits,
                large: &large,
            });
        }
        let old = with_old_commit(cut, &layout).filter(|_| !waiting);
        if let Some(image) = old {
            visit(&Disk {
                task: Task::OldCommit,
                image: &image,
                cut,
                ours: &ours,
                replayed,
                waits: &waits,
                large: &large,
            });
        }

        let seen = ours.fingerprint(|offset| layout.log_place(offset).is_none_or(|at| at == 0));
        if recovered.insert(seen) {
            visit(&Disk {
                task: Task::Recovered,
                image: &ours,
                cut,
                ours: &ours,
                replayed,
                waits: &waits,
                large: &large,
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
        let removals = TRACES.iter().map(|trace| (trace, 2));
        let writes = WRITES.iter().map(|trace| (trace, 8));
        let changes = NAMES.iter().map(|trace| (trace, 8));
        for (&(kind, traced, names), every) in removals.chain(writes).chain(changes) {
            for &name in names {
                scope.spawn(move || {
                    work(
                        &format!("{kind}-{name}"),
                        &traced(name),
                        Sample { random: 10, every },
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
            Some(number) => format!("file:{number}"),
            None => "list".into(),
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
            if disk.is_repaired() {
                let large: Vec<_> = disk.large.iter().map(|&inode| [inode.into()]).collect();
                field(&mut lines, "large", &large);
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
        let mut rebuilt = 0;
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
            let mut walked = walk(&image).unwrap_or_else(|error| panic!("{context}: {error}"));
            assert!(!walked.in_use, "{context}");
            // Both recoveries find the same transactions.
            let key = disk
                .ours
                .fingerprint(|offset| layout.log_place(offset).is_none());
            let ours = trees
                .entry(key)
                .or_insert_with(|| walk(disk.ours).unwrap().tree);
            if disk.is_repaired() {
                rebuilt += disk.large.len();
                forget_new_shapes(&mut walked.tree, ours, disk.large);
            }
            assert!(*ours == walked.tree, "{context}");

            let found = trace.history.found(&image, walked);
            assert!(
                trace.history.allows((&trace.states, disk.cut), &found),
                "{context}"
            );
        });
        assert_eq!(lines.next(), None);
        eprintln!("{name}: e2fsck left {count} legal disks, and rebuilt {rebuilt} directories");
    });
}
