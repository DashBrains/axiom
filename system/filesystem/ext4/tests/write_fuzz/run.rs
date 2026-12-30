//! Makes the volumes, damages them, and counts what the calls did.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use mkext4::{BlockSize, Set, generate};

use super::ground::{Disk, Entry, Layout, State};
use super::guard::Requests;
use super::harm::{Ground, Harm};
use super::log;
use super::service::{Condition, Counts, Service, Start};
use crate::rng::Rng;
use crate::sparse::fixture;

const SEED: u64 = 0x4158_494f_4d57_5254;
const VOLUMES: usize = 5000;
const CHANGES: usize = 32;
const THREADS: usize = 4;
const WATCHDOG: Duration = Duration::from_secs(120);
/// How often the runs get a rare volume again.
const RARE: usize = 3;
/// Cases that run twice, to show that a case number is enough to repeat one.
const REPEATED: usize = 100;
/// Results that a run must reach at least so often, so that it cannot pass while
/// the damage no longer gets to the writer. Runs reach about twice as many.
///
/// `set metadata` and `sync` have no damage of their own. The first reads what
/// `handle` has read just before it, and the second writes what is in memory.
const REACHED: &[(&str, &str, usize)] = &[
    ("create", "done", 4000),
    ("link", "done", 5000),
    ("remove", "done", 4000),
    ("rename", "done", 3500),
    ("drop index", "done", 60),
    ("write", "done", 10_000),
    ("set size", "done", 5000),
    ("set metadata", "done", 2400),
    ("release", "done", 3200),
    ("sync", "done", 10_000),
    // Damage that a change meets, which freezes the volume.
    ("create", "Corrupted(BlockBitmap", 8),
    ("create", "Corrupted(InodeBitmap", 5),
    ("create", "Corrupted(Inode()", 4),
    ("link", "Corrupted(BlockBitmap", 1),
    ("link", "Corrupted", 3),
    ("remove", "Corrupted(Inode()", 45),
    ("rename", "Corrupted(Directory", 1),
    ("rename", "Corrupted(Inode()", 10),
    ("drop index", "Corrupted(Directory", 3),
    ("write", "Corrupted(BlockBitmap", 35),
    ("write", "Corrupted(Extent", 15),
    ("write", "Corrupted(Inode()", 140),
    ("set size", "Corrupted(BlockBitmap", 40),
    ("set size", "Corrupted(Extent", 4),
    ("set size", "Corrupted(Inode()", 50),
    ("release", "Corrupted(BlockBitmap", 35),
    ("release", "Corrupted(Extent", 1),
    ("release", "Corrupted(Inode()", 6),
    // And damage that a question meets, which does not.
    ("read", "Corrupted(Extent", 55),
    ("find", "Corrupted(Directory", 2200),
    ("list", "Corrupted(Directory", 1700),
    ("handle", "Corrupted(AttributeBlock", 1100),
    // Every change after the first damage.
    ("create", "ReadOnly", 800),
    ("link", "ReadOnly", 450),
    ("remove", "ReadOnly", 500),
    ("rename", "ReadOnly", 500),
    ("drop index", "ReadOnly", 10),
    ("write", "ReadOnly", 1300),
    ("set size", "ReadOnly", 550),
    ("set metadata", "ReadOnly", 200),
    ("release", "ReadOnly", 15),
    ("sync", "ReadOnly", 1000),
    // Refusals of a legal volume.
    ("create", "Exists", 3000),
    ("create", "NoSpace", 10),
    ("create", "Indexed", 3),
    ("link", "Indexed", 5),
    ("write", "NoSpace", 30),
    ("write", "Protected", 400),
    ("remove", "NotEmpty", 190),
    ("rename", "BelowItself", 25),
    ("rename", "NotEmpty", 10),
    // A mount that finds the damage first, or the mark of an earlier one.
    ("open", "Refused(HasErrors", 450),
    ("open", "Refused(Corrupted", 110),
    ("open", "Refused(Header", 7),
    ("open", "Refused(Superblock", 14),
    ("open", "Refused(Metadata(Descriptor", 190),
    ("open", "Refused(Metadata(BlockBitmap", 14),
    ("open", "Refused(Metadata(Inode()", 60),
    ("open", "Refused(Log", 9),
    ("open", "Refused(NeedsRecovery", 50),
];

/// A volume that the runs damage.
#[derive(Clone)]
struct Base {
    label: String,
    layout: Arc<Layout>,
    state: State,
    entries: Vec<Entry>,
}

impl Base {
    fn new(label: String, mut state: State) -> Self {
        state.disk.settle();
        let layout = Layout::read(&state);
        log::replay(&layout, &mut state);
        let entries = layout.entries(&state);

        Self {
            label,
            layout: Arc::new(layout),
            state,
            entries,
        }
    }

    fn service(&self, rng: Rng) -> Service {
        Service::new(Start {
            layout: self.layout.clone(),
            state: self.state.clone(),
            condition: Condition::Whole,
            entries: self.entries.clone(),
            hurt: Vec::new(),
            rng,
        })
    }
}

fn disk(size: u64, read: impl Fn(u64, &mut [u8])) -> State {
    let mut sb = vec![0; 1024];
    read(1024, &mut sb);
    let block = 1024 << sb[0x18];
    let blocks = (0..size / block as u64).map(|number| {
        let mut bytes = vec![0; block];
        read(number * block as u64, &mut bytes);
        bytes
    });

    State {
        disk: Disk::new(block, blocks),
        logged: BTreeMap::new(),
    }
}

/// Volumes of `mkext4` and `mke2fs`. Each also comes with what Axiom made of it:
/// once after an unmount, and once after a power cut with files that wait.
fn corpus() -> Vec<Base> {
    let mut bases = Vec::new();
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        for set in [
            Set::Empty,
            Set::Tree,
            Set::Names,
            Set::Attributes,
            Set::Sparse,
            Set::Groups,
        ] {
            let image = generate(set, size);
            let state = disk(image.size(), |offset, bytes| {
                image.read(offset, bytes).unwrap();
            });
            bases.push(Base::new(format!("{set:?}-{size:?}"), state));
        }
    }
    for name in [
        "crash-list-1k",
        "crash-list-4k",
        "crash-file-1k",
        "crash-file-4k",
        "index-1k",
        "noble-4k",
        "resolute-4k",
    ] {
        let image = fixture(name);
        let state = disk(image.counts().0, |offset, bytes| {
            image.read_at(offset, bytes).unwrap();
        });
        bases.push(Base::new(name.to_string(), state));
    }

    for name in ["Groups-KiB1", "crash-file-1k"] {
        let base = bases.iter().find(|base| base.label == name).unwrap();
        let mut service = base.service(Rng::new(900));
        service.open().unwrap();
        service.plant_deep();
        service.end_clean();
        bases.push(Base::new(
            format!("{name} with deep trees"),
            service.state(),
        ));
    }

    let used: Vec<_> = bases
        .iter()
        .zip(1000..)
        .flat_map(|(base, stream)| {
            let mut service = base.service(Rng::new(stream));
            service.open().unwrap();
            for _ in 0..3 * CHANGES {
                service.step();
            }
            service.sync(ext4::SyncScope::All).unwrap();
            let cut = Base::new(format!("{} after a cut", base.label), service.state());
            service.mount_again().unwrap();
            service.end_clean();
            let clean = Base::new(format!("{} after an unmount", base.label), service.state());

            [cut, clean]
        })
        .collect();
    bases.extend(used);
    // Few volumes have an index or a tree with two levels.
    let rare = |base: &&Base| base.label.contains("index") || base.label.contains("deep");
    let rare: Vec<_> = bases.iter().filter(rare).cloned().collect();
    for _ in 0..RARE {
        bases.extend_from_slice(&rare);
    }

    bases
}

#[derive(Default)]
struct Totals {
    /// Volumes with each kind of damage, and those of them that were opened.
    harms: BTreeMap<Harm, (usize, usize)>,
    counts: Counts,
    opened: usize,
    frozen: usize,
    changes: usize,
    made: usize,
    refused: usize,
    /// Volumes that took all changes, and showed them again after a mount.
    again: usize,
    requests: Requests,
    time: Duration,
    failed: Vec<usize>,
}

impl Totals {
    fn add(&mut self, other: Self) {
        self.failed.extend(other.failed);
        for (harm, (all, opened)) in other.harms {
            let entry = self.harms.entry(harm).or_default();
            entry.0 += all;
            entry.1 += opened;
        }
        for (what, count) in other.counts {
            *self.counts.entry(what).or_default() += count;
        }
        self.opened += other.opened;
        self.frozen += other.frozen;
        self.changes += other.changes;
        self.made += other.made;
        self.refused += other.refused;
        self.again += other.again;
        self.requests = Requests {
            reads: self.requests.reads.max(other.requests.reads),
            writes: self.requests.writes.max(other.requests.writes),
            flushes: self.requests.flushes.max(other.requests.flushes),
        };
        self.time = self.time.max(other.time);
    }

    fn count(&self, what: &str, result: &str) -> usize {
        self.counts
            .iter()
            .filter(|((call, found), _)| *call == what && found.starts_with(result))
            .map(|(_, count)| count)
            .sum()
    }

    /// That the run was not an empty one.
    fn check(&self) {
        assert!(self.opened >= 3000 && self.frozen >= 450 && self.again >= 1500);
        assert!(self.made >= 25_000 && self.refused >= 25_000);
        // All kinds of damage come up, and all pass a mount at times.
        assert_eq!(self.harms.len(), 13);
        for (harm, &(_, opened)) in &self.harms {
            assert!(opened >= 12, "{opened} volumes with {harm:?} were opened");
        }
        for &(what, result, least) in REACHED {
            let count = self.count(what, result);
            assert!(count >= least, "{what} gave {result} only {count} times");
        }
    }
}

fn run(base: &Base, (seed, case): (u64, usize), only: Option<usize>) -> Totals {
    let mut rng = Rng::new(seed ^ (case as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut state = base.state.clone();
    let mut hurt = Vec::new();
    let mut harms = Vec::new();
    // Most volumes have one place that is damaged, and some up to three.
    for _ in 0..1 + rng.below(6).saturating_sub(3) {
        let ground = &mut Ground {
            layout: &base.layout,
            entries: &base.entries,
            state: &mut state,
            rng: &mut rng,
        };
        if let Some((harm, inodes)) = ground.harm() {
            harms.push(harm);
            hurt.extend(inodes);
        }
    }

    if only.is_some() {
        eprintln!("{harms:?} of {hurt:?}");
    }
    let mut service = Service::new(Start {
        layout: base.layout.clone(),
        state,
        condition: Condition::Damaged,
        entries: base.entries.clone(),
        hurt,
        rng,
    });
    service.talks = only.is_some();
    let mut totals = Totals::default();
    let opened = service.open().is_ok();
    if opened {
        for change in 0..CHANGES {
            service.step();
            totals.changes += 1;
            if change == CHANGES / 2 && service.mount_again().is_err() {
                break;
            }
        }
        if service.is_open() {
            totals.again += usize::from(service.mount_again().is_ok());
        }
    }
    harms.sort_unstable();
    harms.dedup();
    for harm in harms {
        totals.harms.insert(harm, (1, usize::from(opened)));
    }
    totals.opened = usize::from(opened);
    totals.frozen = usize::from(service.frozen.is_some());
    totals.made = service.made;
    totals.refused = service.refused;
    totals.requests = service.most.requests;
    totals.time = service.most.time;
    totals.counts = service.counts;

    totals
}

fn from_env(name: &str) -> Option<u64> {
    let value = std::env::var(name).ok()?;
    let parsed = match value.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => value.parse(),
    };

    Some(parsed.unwrap_or_else(|_| panic!("invalid {name} {value}")))
}

#[test]
fn changes_of_whole_volumes_find_no_damage() {
    let bases = corpus();
    for (base, stream) in bases.iter().zip(2000..) {
        let mut service = base.service(Rng::new(stream));
        service.open().unwrap();
        for _ in 0..CHANGES {
            service.step();
        }
        service.mount_again().unwrap();
        assert!(service.made > CHANGES / 4, "{}", base.label);
        // The counts must fit only now, when no file waits.
        service.end_clean();
        let audit = base.layout.audit(&service.state());
        assert_eq!(audit, Ok(()), "{}", base.label);
    }
}

#[test]
fn damaged_volumes_stay_within_every_limit() {
    let seed = from_env("AXIOM_EXT4_FUZZ_SEED").unwrap_or(SEED);
    let volumes =
        from_env("AXIOM_EXT4_FUZZ_CASES").map_or(VOLUMES, |cases| usize::try_from(cases).unwrap());
    // One case alone also tells what each call did.
    let only = from_env("AXIOM_EXT4_FUZZ_CASE").map(|case| usize::try_from(case).unwrap());
    let start = Instant::now();
    let bases = corpus();
    let active: [AtomicUsize; THREADS] = Default::default();
    let mut totals = Totals::default();
    thread::scope(|scope| {
        let (done, signal) = mpsc::channel::<()>();
        let watched = &active;
        scope.spawn(move || {
            if signal.recv_timeout(WATCHDOG) == Err(mpsc::RecvTimeoutError::Timeout) {
                eprintln!("ext4 write fuzz watchdog, seed {seed:#018x}, cases {watched:?}");
                std::process::exit(1);
            }
        });
        let threads: Vec<_> = active
            .iter()
            .enumerate()
            .map(|(thread, active)| {
                let bases = &bases;
                scope.spawn(move || {
                    let mut totals = Totals::default();
                    let cases = (thread..volumes).step_by(THREADS);
                    for case in cases.filter(|&case| only.is_none_or(|only| only == case)) {
                        active.store(case, Ordering::Relaxed);
                        let base = &bases[case % bases.len()];
                        let done = catch_unwind(AssertUnwindSafe(|| run(base, (seed, case), only)));
                        match done {
                            Ok(done) => totals.add(done),
                            Err(_) => {
                                eprintln!("  case {case} failed, {}", base.label);
                                totals.failed.push(case);
                            }
                        }
                    }
                    totals
                })
            })
            .collect();
        for thread in threads {
            totals.add(thread.join().unwrap());
        }
        drop(done);
    });

    println!(
        "ext4 write fuzz seed {seed:#018x}: {volumes} volumes, {} opened, {} frozen, {} changes, {} made, {} refused, {} mounted again, most {:?} in {:?}, {:.3}s",
        totals.opened,
        totals.frozen,
        totals.changes,
        totals.made,
        totals.refused,
        totals.again,
        totals.requests,
        totals.time,
        start.elapsed().as_secs_f64()
    );
    for (harm, (all, opened)) in &totals.harms {
        println!("  {harm:?}: {opened} of {all} opened");
    }
    for ((what, result), count) in &totals.counts {
        println!("  {what}: {result} {count}");
    }
    assert!(
        totals.failed.is_empty(),
        "seed {seed:#018x} failed for the cases {:?}",
        totals.failed
    );
    if volumes == VOLUMES && only.is_none() {
        totals.check();
    }
}

#[test]
fn a_case_number_repeats_a_case() {
    let bases = corpus();
    for case in 0..REPEATED {
        let base = &bases[case % bases.len()];
        let [first, second] = [(); 2].map(|()| run(base, (SEED, case), None));
        assert_eq!(first.counts, second.counts, "case {case}");
        assert_eq!(first.requests, second.requests, "case {case}");
    }
}
