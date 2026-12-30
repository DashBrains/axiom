#[path = "support/fuzz_disk.rs"]
mod fuzz_disk;
#[path = "support/rng.rs"]
mod rng;
#[path = "support/sparse.rs"]
mod sparse;

use std::fmt::Debug;
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use ext4::{
    AttributeAt, AttributeStep, DirStep, Inode, InodeNumber, Kind, Lookup, LookupQuery, ReadAt,
    Volume,
};

use fuzz_disk::{Base, Damage, Device, Mutation, Overlay, Trace, corpus};
use rng::Rng;

const SEED: u64 = 0x4158_494f_4d45_5854;
const CASES: usize = 20_000;
const WATCHDOG: Duration = Duration::from_secs(120);
const CALL_LIMIT: usize = 256;
const INODE_LIMIT: usize = 64;
const BYTE_LIMIT: usize = 1024 * 1024;
const VISIT_LIMIT: usize = 4096;

#[derive(Debug, Default, PartialEq, Eq)]
struct ResultTrace {
    mounted: bool,
    directory: bool,
    extent: bool,
    repaired: bool,
    reads: usize,
    io_trace: u64,
    responses: Vec<u8>,
}

struct Work<'a> {
    trace: &'a Trace,
    result: ResultTrace,
    capture: bool,
    calls: usize,
    inodes: usize,
    visits: usize,
    bytes: usize,
}

impl Work<'_> {
    fn run<T>(&mut self, request: Request, call: impl FnOnce() -> T) -> T {
        self.calls += 1;
        self.inodes += request.inodes;
        self.visits += request.reads;
        self.bytes += request.bytes;
        assert!(self.calls <= CALL_LIMIT);
        assert!(self.inodes <= INODE_LIMIT);
        assert!(self.visits <= VISIT_LIMIT);
        assert!(self.bytes <= BYTE_LIMIT);

        self.trace.limit.set(self.trace.reads.get() + request.reads);
        call()
    }

    fn record(&mut self, outcome: impl Debug) {
        if self.capture {
            writeln!(&mut self.result.responses, "{outcome:?}")
                .unwrap_or_else(|_| panic!("recording to memory"));
        }
    }

    fn record_data(&mut self, bytes: &[u8]) {
        self.record(bytes.len());
        if self.capture {
            self.result.responses.extend_from_slice(bytes);
        }
    }

    fn finish(mut self) -> ResultTrace {
        self.result.reads = self.trace.reads.get();
        self.result.io_trace = self.trace.digest.get();

        self.result
    }
}

struct Request {
    reads: usize,
    inodes: usize,
    bytes: usize,
}

impl Request {
    fn metadata(reads: usize) -> Self {
        Self {
            reads,
            inodes: 0,
            bytes: 0,
        }
    }

    fn data(reads: usize, bytes: usize) -> Self {
        Self {
            reads,
            inodes: 0,
            bytes,
        }
    }
}

fn directory(
    work: &mut Work<'_>,
    volume: &mut Volume<Device<'_>>,
    inode: &Inode,
) -> Vec<InodeNumber> {
    let mut numbers = Vec::new();
    let mut cursor = inode.dir_position(0);
    for _ in 0..5 {
        match work.run(Request::metadata(64), || volume.read_dir(inode, cursor)) {
            Ok(DirStep::Entry { entry, next }) => {
                work.result.directory = true;
                assert!(next.offset() > cursor.offset());
                assert!(next.offset() <= inode.metadata().size);
                work.record((&entry, next.offset()));
                if !matches!(entry.name(), b"." | b"..") {
                    numbers.push(entry.inode);
                }
                cursor = next;
            }
            Ok(DirStep::More(next)) => {
                work.result.directory = true;
                assert!(next.offset() > cursor.offset());
                assert!(next.offset() <= inode.metadata().size);
                work.record(next.offset());
                cursor = next;
            }
            Ok(DirStep::End) => {
                work.record("end of directory");
                break;
            }
            Err(error) => {
                work.record(error);
                break;
            }
        }
    }

    let start = inode.dir_position(0);
    let query = LookupQuery {
        dir: inode,
        from: start,
        name: b"fuzz_missing_entry",
    };
    match work.run(Request::metadata(64), || volume.lookup(query)) {
        Ok(Lookup::Found(entry)) => work.record(entry),
        Ok(Lookup::More(next)) => {
            let end = next.offset();
            assert!(end > start.offset() && end <= inode.metadata().size);
            work.record(end);
        }
        Ok(Lookup::NotFound) => work.record("missing name"),
        Err(error) => work.record(error),
    }

    numbers
}

fn attributes(work: &mut Work<'_>, volume: &mut Volume<Device<'_>>, inode: &Inode) {
    let mut data = vec![0; 4096];
    let mut at = inode.attributes();
    for _ in 0..4 {
        let result = work.run(Request::data(2, data.len()), || {
            volume.attribute(AttributeAt { inode, at }, &mut data)
        });
        match result {
            Ok(AttributeStep::Entry {
                name,
                value_len,
                next,
            }) => {
                assert_ne!(at, next);
                work.record(name);
                work.record_data(&data[..value_len]);
                at = next;
            }
            Ok(AttributeStep::End) => {
                work.record("end of attributes");
                break;
            }
            Err(error) => {
                work.record(error);
                break;
            }
        }
    }
}

struct ReadProbe<'a> {
    inode: &'a Inode,
    offset: u64,
    length: usize,
}

fn file(work: &mut Work<'_>, volume: &mut Volume<Device<'_>>, probe: ReadProbe<'_>) {
    let inode = probe.inode;
    let mut bytes = vec![0xff; probe.length];
    let at = ReadAt {
        file: inode,
        offset: probe.offset,
    };
    let before = work.trace.reads.get();
    match work.run(Request::data(128, bytes.len()), || {
        volume.read(at, &mut bytes)
    }) {
        Ok(count) => {
            let bs = u64::from(volume.info().block_size);
            assert!(count <= bytes.len());
            assert!(count as u64 <= inode.metadata().size.saturating_sub(probe.offset));
            assert!(
                count as u64 <= 64 * bs - probe.offset % bs,
                "file read exceeded its logical block budget"
            );
            if probe.offset < inode.metadata().size && probe.length != 0 {
                assert!(count > 0, "file read made no progress");
            }
            // Holes in the inode's own extents need no read.
            work.result.extent |= count != 0 && work.trace.reads.get() > before;
            work.record_data(&bytes[..count]);
        }
        Err(error) => work.record(error),
    }
}

fn run_case(base: &Base, seed: u64, case: usize) -> ResultTrace {
    let capture = case < 100;
    let mut rng = Rng::new(seed ^ (case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut overlay = Overlay::new(base);
    let repair = case % 4 != 3;
    let change = match case {
        0 => None,
        1 => Some(Damage::Outside),
        2 => Some(Damage::Cycle),
        _ => Some(match rng.below(12) {
            0 => Damage::Short,
            1 | 2 => Damage::Copy,
            3..=5 => Damage::Bit,
            _ => Damage::Field,
        }),
    };
    let repaired =
        change.is_some_and(|change| overlay.damage(Mutation { change, repair }, &mut rng));

    let trace = Trace::default();
    let mut work = Work {
        trace: &trace,
        result: ResultTrace {
            repaired,
            ..ResultTrace::default()
        },
        capture,
        calls: 0,
        inodes: 0,
        visits: 0,
        bytes: 0,
    };
    let mount = Request {
        reads: 5,
        inodes: 1,
        bytes: 0,
    };
    let mut volume = match work.run(mount, || Volume::mount(overlay.reader(&trace))) {
        Ok(volume) => volume,
        Err(error) => {
            work.record(error);
            return work.finish();
        }
    };
    work.result.mounted = true;
    let request = Request {
        reads: 4,
        inodes: 1,
        bytes: 0,
    };
    let root = match work.run(request, || volume.root()) {
        Ok(root) => root,
        Err(error) => {
            work.record(error);
            return work.finish();
        }
    };
    let found = directory(&mut work, &mut volume, &root);
    let mut seen = Vec::new();
    for number in base
        .files
        .iter()
        .take(2)
        .copied()
        .chain(found.into_iter().map(|number| number.0))
        .chain([13, 16, 19])
    {
        if seen.contains(&number) || seen.len() >= 6 {
            continue;
        }
        seen.push(number);
        let request = Request {
            reads: 4,
            inodes: 1,
            bytes: 0,
        };
        let inode = match work.run(request, || volume.inode(InodeNumber(number))) {
            Ok(inode) => inode,
            Err(error) => {
                work.record((number, error));
                continue;
            }
        };
        work.record((inode.id(), inode.metadata()));
        match inode.metadata().kind {
            Kind::File => {
                file(
                    &mut work,
                    &mut volume,
                    ReadProbe {
                        inode: &inode,
                        offset: 0,
                        length: 4096,
                    },
                );
                // Large sparse fixtures leave a hole here. A whole buffer
                // still counts each logical block in the hole.
                let large = inode.metadata().size > 1 << 32;
                let (offset, length) = if large {
                    (1 << 30, 65 * base.block_size)
                } else {
                    (inode.metadata().size.saturating_sub(17), 37)
                };
                file(
                    &mut work,
                    &mut volume,
                    ReadProbe {
                        inode: &inode,
                        offset,
                        length,
                    },
                );
            }
            Kind::Directory => {
                // The root walk already covers directories at the top level.
                // One more block reaches an indexed directory's root.
                let pos = inode.dir_position(0);
                let query = LookupQuery {
                    dir: &inode,
                    from: pos,
                    name: b".",
                };
                let result = work.run(Request::metadata(64), || volume.lookup(query));
                match result {
                    Ok(Lookup::Found(entry)) => work.record(entry),
                    Ok(Lookup::More(next)) => work.record(next.offset()),
                    Ok(Lookup::NotFound) => work.record("missing dot"),
                    Err(error) => work.record(error),
                }
            }
            Kind::Symlink => {
                let mut bytes = vec![0; 4096];
                let result = work.run(Request::data(6, bytes.len()), || {
                    volume.read_link(&inode, &mut bytes)
                });
                if let Ok(count) = result {
                    work.record_data(&bytes[..count]);
                } else {
                    work.record(result);
                }
            }
            Kind::CharacterDevice | Kind::BlockDevice | Kind::Fifo | Kind::Socket => {}
        }
        attributes(&mut work, &mut volume, &inode);
    }

    work.finish()
}

fn seed_from_env() -> u64 {
    let Ok(value) = std::env::var("AXIOM_EXT4_FUZZ_SEED") else {
        return SEED;
    };
    let parsed = if let Some(hex) = value.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        value.parse()
    };
    parsed.unwrap_or_else(|_| panic!("invalid AXIOM_EXT4_FUZZ_SEED {value}"))
}

#[test]
fn seeded_ext4_mutations_stay_bounded() {
    let seed = seed_from_env();
    let limit = std::env::var("AXIOM_EXT4_FUZZ_CASES").map_or(CASES, |raw| {
        raw.parse()
            .unwrap_or_else(|_| panic!("invalid AXIOM_EXT4_FUZZ_CASES {raw}"))
    });
    assert!(limit != 0, "AXIOM_EXT4_FUZZ_CASES is 0");
    let (done, signal) = mpsc::channel();
    let active = Arc::new(AtomicUsize::new(0));
    let watched = Arc::clone(&active);
    let watchdog = std::thread::spawn(move || {
        if signal.recv_timeout(WATCHDOG) == Err(mpsc::RecvTimeoutError::Timeout) {
            eprintln!(
                "ext4 fuzz watchdog, seed {seed:#018x}, case {}",
                watched.load(Ordering::Relaxed)
            );
            std::process::exit(1);
        }
    });
    let start = Instant::now();
    let sources = corpus();
    let sparse = sources
        .iter()
        .find(|base| base.label == "Sparse-KiB2")
        .unwrap();
    let tree = sources
        .iter()
        .find(|base| base.label == "Tree-KiB2")
        .unwrap();
    let mut counts = (0, 0, 0, 0);

    for case in 0..limit {
        active.store(case, Ordering::Relaxed);
        let base = match case {
            0 | 2 => sparse,
            1 => tree,
            _ => &sources[case % sources.len()],
        };
        let capture = case < 100;
        let execution = catch_unwind(AssertUnwindSafe(|| {
            let result = run_case(base, seed, case);
            if capture {
                assert_eq!(
                    result,
                    run_case(base, seed, case),
                    "deterministic replay disagrees"
                );
            }

            result
        }));
        let result = execution.unwrap_or_else(|panic| {
            eprintln!(
                "ext4 fuzz failure, seed {seed:#018x}, case {case}, source {}",
                base.label
            );
            resume_unwind(panic)
        });
        // Case 0 is undamaged, so it shows nothing about the others.
        if case == 0 {
            assert!(result.mounted && result.directory && result.extent);
            continue;
        }
        if matches!(case, 1 | 2) {
            assert!(result.repaired, "case {case} found nothing to damage");
        }
        counts.0 += usize::from(result.mounted);
        counts.1 += usize::from(result.directory);
        counts.2 += usize::from(result.extent);
        counts.3 += usize::from(result.repaired);
    }

    done.send(()).unwrap();
    watchdog.join().unwrap();
    println!(
        "ext4 fuzz seed {seed:#018x}, {} damaged cases, {} mounted, {} passed a directory, {} passed a file extent, {} repaired, {:.3}s",
        limit - 1,
        counts.0,
        counts.1,
        counts.2,
        counts.3,
        start.elapsed().as_secs_f64()
    );
    assert!(
        limit < 100 || (counts.0 > 0 && counts.1 > 0 && counts.2 > 0 && counts.3 > 0),
        "seed {seed:#x}, corpus did not reach the reader"
    );
}
