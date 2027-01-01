//! Block boundaries and operation order shared by both guests.

use super::{CaseResult, Clock, Counter, Series};
use core::hint::{black_box, spin_loop};
use core::sync::atomic::{AtomicU32, Ordering::*};

const WARM: u32 = 16;
const MEASURED: u32 = 256;
const ROUNDS: u32 = WARM + MEASURED;
pub(crate) const BLOCKS: usize = MEASURED as usize;
const RPCS: usize = 64;
const YIELDS_BEFORE_CHECK: u32 = 1 << 12;
pub(crate) const TOTAL_RPCS: usize = ROUNDS as usize * RPCS;
pub(crate) const CONTROL: usize = 0x80_1800_0000;
pub(crate) const ALIAS: usize = CONTROL + 0x20_0000;
pub(crate) const TARGET: usize = ALIAS + 0x20_0000;

pub(crate) fn name(pairs: usize) -> &'static str {
    match pairs {
        1 => "lock-contention-1p",
        4 => "lock-contention-4p",
        _ => panic!("invalid pair count"),
    }
}

#[repr(C, align(128))]
struct Pair {
    done: AtomicU32,
    rpcs: AtomicU32,
    cycles: AtomicU32,
}

#[repr(C, align(128))]
pub(crate) struct Control {
    release: AtomicU32,
    ready: AtomicU32,
    first_reply: AtomicU32,
    pairs: [Pair; 4],
}

#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) rpcs: u32,
    pub(crate) cycles: u32,
}

pub(crate) struct Client<'a> {
    pub(crate) clock: &'a Clock,
    pub(crate) pairs: usize,
    pub(crate) samples: &'a mut [u64; BLOCKS],
}

pub(crate) struct Report<'a> {
    pub(crate) name: &'static str,
    pub(crate) pairs: usize,
    pub(crate) samples: &'a [u64],
    pub(crate) overlap: u64,
    pub(crate) nudges: Option<u64>,
}

impl Control {
    /// # Safety
    ///
    /// The caller owns a writable, zero-filled shared page at `CONTROL` for
    /// the lifetime of the reference. Only this protocol accesses its bytes.
    pub(crate) unsafe fn mapped<'a>() -> &'a Self {
        const { assert!(size_of::<Control>() <= super::memory::PAGE) };
        // SAFETY: the shared mapping is page-aligned and zero is valid for every atomic.
        unsafe { &*core::ptr::with_exposed_provenance(CONTROL) }
    }

    pub(crate) fn run(
        &self,
        client: Client<'_>,
        (rpc, cycle): (impl FnMut(usize), impl FnMut()),
    ) -> (Counts, u64) {
        client.samples.fill(0);
        black_box(&mut *client.samples);
        self.ready.fetch_or(1 << client.clock.cpu, Release);
        if client.clock.serializing_lfence {
            self.blocks::<true>(client, (rpc, cycle))
        } else {
            self.blocks::<false>(client, (rpc, cycle))
        }
    }

    fn blocks<const LFENCE: bool>(
        &self,
        Client {
            clock,
            pairs,
            samples,
        }: Client<'_>,
        (mut rpc, mut cycle): (impl FnMut(usize), impl FnMut()),
    ) -> (Counts, u64) {
        let leader = clock.cpu == 0;
        let slots = &self.pairs[..pairs];
        let slot = &slots[clock.cpu as usize];
        let mask = (1 << pairs) - 1;
        let mut counts = Counts::default();
        let mut overlap = 0;
        if leader {
            wait_for_clients(
                || self.ready.load(Acquire) == mask,
                (crate::mixed::yield_cpu, YIELDS_BEFORE_CHECK),
            );
        }

        for round in 1..=ROUNDS {
            let before = if leader {
                self.first_reply.store(0, Relaxed);
                let before = clock.stamp::<LFENCE>();
                self.release.store(round, Release);
                Some(before)
            } else {
                spin_until(|| self.release.load(Acquire) == round);
                None
            };

            let mut concurrent = false;
            for index in 0..RPCS {
                if index == RPCS - 1 {
                    concurrent = self.first_reply.load(Acquire) == mask;
                }
                rpc((round as usize - 1) * RPCS + index);
                counts.rpcs += 1;
                if index == 0 {
                    self.first_reply.fetch_or(1 << clock.cpu, Release);
                }
                if index % 16 == 15 {
                    cycle();
                    counts.cycles += 1;
                }
            }
            slot.done.store(2 * round + u32::from(concurrent), Release);

            if let Some(before) = before {
                let mut all = true;
                for pair in slots {
                    let mut done = 0;
                    wait_for_clients(
                        || {
                            done = pair.done.load(Acquire);
                            done / 2 == round
                        },
                        (spin_loop, 1 << 20),
                    );
                    all &= done % 2 == 1;
                }
                let elapsed = before.elapsed(clock.stamp::<LFENCE>(), 0);
                if round > WARM {
                    samples[(round - WARM - 1) as usize] = elapsed;
                    overlap += u64::from(all);
                }
            }
        }

        if leader {
            self.release.store(ROUNDS + 1, Release);
        } else {
            spin_until(|| self.release.load(Acquire) == ROUNDS + 1);
        }
        clock.check_cpu();
        (counts, overlap)
    }

    pub(crate) fn settled(&self, cpu: u32, counts: Counts) {
        let slot = &self.pairs[cpu as usize];
        slot.cycles.store(counts.cycles, Relaxed);
        slot.rpcs.store(counts.rpcs, Release);
    }

    pub(crate) fn report(
        &self,
        output: &mut super::Serial<'_, impl FnMut(&[u8]) -> core::fmt::Result>,
        Report {
            name,
            pairs,
            samples,
            overlap,
            nudges,
        }: Report<'_>,
    ) -> core::fmt::Result {
        let mut counters = [Counter {
            name: "overlap-blocks",
            cpu: 0,
            value: overlap,
        }; 10];
        for (cpu, slot) in (0u32..).zip(&self.pairs[..pairs]) {
            let mut rpcs = 0;
            wait_for_clients(
                || {
                    rpcs = slot.rpcs.load(Acquire);
                    rpcs != 0
                },
                (crate::mixed::yield_cpu, YIELDS_BEFORE_CHECK),
            );
            let cycles = slot.cycles.load(Relaxed);
            let offset = 1 + 2 * cpu as usize;
            counters[offset] = Counter {
                name: "rpcs",
                cpu,
                value: rpcs.into(),
            };
            counters[offset + 1] = Counter {
                name: "memory-cycles",
                cpu,
                value: cycles.into(),
            };
        }
        let mut len = 1 + 2 * pairs;
        if let Some(value) = nudges {
            counters[len] = Counter {
                name: "inactive-nudges",
                cpu: 0,
                value,
            };
            len += 1;
        }
        output.case_end(
            4,
            CaseResult {
                name,
                series: &[Series::new(0, samples)],
                counts: &counters[..len],
            },
        )
    }
}

fn spin_until(mut ready: impl FnMut() -> bool) {
    // The host bounds the case and shuts down the VM if a process fails.
    while !ready() {
        spin_loop();
    }
}

fn wait_for_clients(mut ready: impl FnMut() -> bool, (pause, attempts): (impl Fn(), u32)) {
    loop {
        for _ in 0..attempts {
            if ready() {
                return;
            }
            pause();
        }
        // Normal blocks finish in the spin loop. Check for a dead child only
        // after a prolonged stall. Axiom checks process exits on kernel ticks.
        crate::mixed::check_clients();
    }
}
