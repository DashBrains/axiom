//! Bounded, per-CPU lock samples from the performance workloads.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use cpu_state::{CpuIndex, MAX_CPUS, PerCpu};

use crate::arch::{self, testing::performance_stamp as stamp};
use crate::console::println;
use crate::synchronization::LockName;

const TRACE_LIMIT: usize = 32;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

static SWITCH: Profile = Profile::new("switch");
static MESSAGE: Profile = Profile::new("message-round-trip");
static MIXED_ONE: Profile = Profile::new("mixed-1");
static MIXED_FOUR: Profile = Profile::new("mixed-4");
const PROFILES: [&Profile; 4] = [&MESSAGE, &SWITCH, &MIXED_ONE, &MIXED_FOUR];

struct Profile {
    name: &'static str,
    cpus: PerCpu<Row>,
}

#[repr(align(128))]
struct Row {
    locks: [Stats; LockName::COUNT],
    spins: AtomicU64,
    nudges: AtomicU64,
    requests: AtomicU64,
    confirmations: AtomicU64,
    confirmation_ticks: AtomicU64,
}

struct Stats {
    holds: AtomicU64,
    contended: AtomicU64,
    tries_refused: AtomicU64,
    wait: AtomicU64,
    wait_contended: AtomicU64,
    wait_max: AtomicU64,
    hold: AtomicU64,
    hold_max: AtomicU64,
    trace: [Trace; TRACE_LIMIT],
}

struct Trace {
    start: AtomicU64,
    acquire: AtomicU64,
    release: AtomicU64,
}

impl Profile {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            cpus: PerCpu::new([const { Row::new() }; MAX_CPUS]),
        }
    }
}

impl Row {
    const fn new() -> Self {
        Self {
            locks: [const { Stats::new() }; LockName::COUNT],
            spins: AtomicU64::new(0),
            nudges: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            confirmations: AtomicU64::new(0),
            confirmation_ticks: AtomicU64::new(0),
        }
    }

    #[expect(clippy::indexing_slicing, reason = "every lock name indexes one row")]
    fn stats(&self, name: LockName) -> &Stats {
        &self.locks[name as usize]
    }
}

impl Stats {
    const fn new() -> Self {
        Self {
            holds: AtomicU64::new(0),
            contended: AtomicU64::new(0),
            tries_refused: AtomicU64::new(0),
            wait: AtomicU64::new(0),
            wait_contended: AtomicU64::new(0),
            wait_max: AtomicU64::new(0),
            hold: AtomicU64::new(0),
            hold_max: AtomicU64::new(0),
            trace: [const {
                Trace {
                    start: AtomicU64::new(0),
                    acquire: AtomicU64::new(0),
                    release: AtomicU64::new(0),
                }
            }; TRACE_LIMIT],
        }
    }
}

fn active() -> Option<&'static Profile> {
    PROFILES.get(ACTIVE.load(Relaxed).wrapping_sub(1)).copied()
}

pub(super) fn begin(id: usize) {
    assert!((1..=PROFILES.len()).contains(&id));
    assert_eq!(ACTIVE.swap(id, Relaxed), 0);
}

pub(super) fn end(id: usize) {
    assert_eq!(ACTIVE.swap(0, Relaxed), id);
}

fn here() -> Option<&'static Row> {
    Some(active()?.cpus.get(arch::cpu_index()))
}

/// The interval includes ticket allocation and the poll that observes our turn.
pub(crate) struct Acquisition {
    row: &'static Row,
    start: u64,
    spins: u64,
}

impl Acquisition {
    pub(crate) fn start() -> Option<Self> {
        let row = here()?;
        let spins = row.spins.load(Relaxed);
        Some(Self {
            row,
            start: stamp(),
            spins,
        })
    }
    pub(crate) fn acquired(self, name: LockName) -> Hold {
        Hold {
            acquire: stamp(),
            stats: self.row.stats(name),
            contended: self.row.spins.load(Relaxed) != self.spins,
            trace: matches!(name, LockName::Objects | LockName::Scheduler),
            start: self.start,
        }
    }

    pub(crate) fn refused(self, name: LockName) {
        self.row.stats(name).tries_refused.fetch_add(1, Relaxed);
    }
}

/// Dropped immediately after the ticket guard and before the caller continues.
pub(crate) struct Hold {
    stats: &'static Stats,
    start: u64,
    acquire: u64,
    contended: bool,
    trace: bool,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let release = stamp();
        let wait = self.acquire.saturating_sub(self.start);
        let hold = release.saturating_sub(self.acquire);
        let stats = self.stats;
        let index = stats.holds.fetch_add(1, Relaxed);
        stats.wait.fetch_add(wait, Relaxed);
        stats.wait_max.fetch_max(wait, Relaxed);
        stats.hold.fetch_add(hold, Relaxed);
        stats.hold_max.fetch_max(hold, Relaxed);
        if self.contended {
            stats.contended.fetch_add(1, Relaxed);
            stats.wait_contended.fetch_add(wait, Relaxed);
        }
        if self.trace
            && let Some(sample) = usize::try_from(index).ok().and_then(|i| stats.trace.get(i))
        {
            sample.start.store(self.start, Relaxed);
            sample.acquire.store(self.acquire, Relaxed);
            sample.release.store(release, Relaxed);
        }
    }
}

pub(crate) fn relax(cpu: CpuIndex) {
    if let Some(profile) = active() {
        let spins = &profile.cpus.get(cpu).spins;
        // A nested interrupt can lose a spin from this diagnostic count.
        spins.store(spins.load(Relaxed).wrapping_add(1), Relaxed);
    }
}

pub(super) fn note_nudge() {
    if let Some(row) = here() {
        row.nudges.fetch_add(1, Relaxed);
    }
}

pub(crate) fn confirmation_start() -> Option<u64> {
    active().map(|_| stamp())
}

pub(crate) fn confirmation_end(start: Option<u64>) {
    if let Some(start) = start
        && let Some(row) = here()
    {
        row.requests.fetch_add(1, Relaxed);
        row.confirmation_ticks
            .fetch_add(stamp().saturating_sub(start), Relaxed);
    }
}

pub(crate) fn confirmation_answer(cpu: CpuIndex) {
    if let Some(profile) = active() {
        profile.cpus.get(cpu).confirmations.fetch_add(1, Relaxed);
    }
}

pub(super) fn report(cpus: usize) {
    assert!(active().is_none());
    println!("AXIOM_LOCKS 1 TSC ticks, release stamped after unlock");
    for profile in PROFILES {
        for cpu in CpuIndex::all().take(cpus) {
            let row = profile.cpus.get(cpu);
            let name = profile.name;
            let index = cpu.get();
            let read = |counter: &AtomicU64| counter.load(Relaxed);
            for &lock in LockName::all() {
                let stats = row.stats(lock);
                let holds = read(&stats.holds);
                let refused = read(&stats.tries_refused);
                if holds == 0 && refused == 0 {
                    continue;
                }
                println!(
                    "AXIOM_LOCKS lock {name} {index} {lock:?} holds={holds} contended={} refused={refused} wait={} contended_wait={} max_wait={} hold={} max_hold={}",
                    read(&stats.contended),
                    read(&stats.wait),
                    read(&stats.wait_contended),
                    read(&stats.wait_max),
                    read(&stats.hold),
                    read(&stats.hold_max),
                );
                if name.starts_with("mixed")
                    && matches!(lock, LockName::Objects | LockName::Scheduler)
                {
                    for sample in &stats.trace {
                        let release = read(&sample.release);
                        if release != 0 {
                            println!(
                                "AXIOM_LOCKS span {name} {index} {lock:?} {} {} {release}",
                                read(&sample.start),
                                read(&sample.acquire)
                            );
                        }
                    }
                }
            }
            println!(
                "AXIOM_LOCKS cpu {name} {index} spins={} nudges={} confirmation_calls={} confirmation_ticks={} confirmations_answered={}",
                read(&row.spins),
                read(&row.nudges),
                read(&row.requests),
                read(&row.confirmation_ticks),
                read(&row.confirmations),
            );
        }
    }
}
