//! Resident memory workloads shared by the two guests.

use core::arch::asm;
use core::fmt;
use core::hint::{black_box, spin_loop};
use core::sync::atomic::{AtomicU64, Ordering::*};

use super::words::Words;
use super::{CaseResult, Clock, Counter, SAMPLES, Samples, Serial, Series, record};

const SHARED: &str = "shared-memory";
const MAPS: &str = "map-unmap";
pub(crate) const PAGE: usize = 4096;
const BYTES: usize = 4 * 1024 * 1024;
const WORDS: usize = BYTES / size_of::<u64>();
const WARM: usize = 32;
const TRANSFERS: usize = 512;
const MAP_WARM: usize = 256;
const LAST: u64 = (WARM + TRANSFERS + 1) as u64;
pub(crate) const PRODUCER: usize = 9;
pub(crate) const CONSUMER: usize = 10;
// Inside the native program window and away from the probe, stacks and heap.
const BASE: usize = 0x80_1800_0000;
const ALIAS: usize = BASE + 8 * 1024 * 1024;

#[derive(Clone, Copy)]
pub(crate) struct Range {
    pub(crate) start: usize,
    pub(crate) bytes: usize,
}

impl Range {
    fn pages(self) -> impl Iterator<Item = usize> {
        (self.start..self.start + self.bytes).step_by(PAGE)
    }
}

pub(crate) trait Memory {
    fn create(bytes: usize) -> Self;
    fn close(self);
    fn map(&self, clock: &Clock, range: Range) -> u64;
    fn unmap(&self, clock: &Clock, range: Range) -> u64;
    fn check_page(&self, address: usize, alias: Option<usize>);
}

#[repr(align(128))]
struct Request(AtomicU64);

#[repr(align(128))]
struct Reply {
    sequence: AtomicU64,
    checksum: AtomicU64,
}

static REQUEST: Request = Request(AtomicU64::new(0));
static REPLY: Reply = Reply {
    sequence: AtomicU64::new(0),
    checksum: AtomicU64::new(0),
};
static TICKS: Samples<TRANSFERS> = Samples::new();

fn observe(word: &AtomicU64, sequence: u64) -> u64 {
    // Under a minute even where `pause` takes 140 cycles. The runner ends a
    // case after 60 seconds.
    for _ in 0..1_000_000_000 {
        let seen = word.load(Acquire);
        if seen >= sequence {
            return seen;
        }
        spin_loop();
    }
    panic!("timed out waiting for memory generation {sequence}");
}

pub(crate) fn worker(clock: &Clock, role: usize) {
    if role == PRODUCER {
        let ticks = TICKS.take().expect("shared memory samples");
        if clock.serializing_lfence {
            produce::<true>(clock, ticks);
        } else {
            produce::<false>(clock, ticks);
        }
    } else {
        for sequence in 1..=LAST {
            assert_eq!(observe(&REQUEST.0, sequence), sequence, "request sequence");
            let checksum = read_words();
            clock.check_cpu();
            REPLY.checksum.store(checksum, Relaxed);
            REPLY.sequence.store(sequence, Release);
        }
    }
    clock.check_cpu();
}

fn produce<const LFENCE: bool>(clock: &Clock, ticks: &mut [u64]) {
    let transfer = |sequence| {
        let before = clock.stamp::<LFENCE>();
        write_words(sequence);
        REQUEST.0.store(sequence, Release);
        let seen = observe(&REPLY.sequence, sequence);
        let after = clock.stamp::<LFENCE>();
        assert_eq!(seen, sequence, "reply sequence");
        let expected = sequence * WORDS as u64 + (WORDS as u64 - 1) * WORDS as u64 / 2;
        assert_eq!(
            REPLY.checksum.load(Relaxed),
            expected,
            "full buffer checksum"
        );
        before.elapsed(after, clock.cpu)
    };
    record(WARM, ticks, |index| transfer(index as u64 + 1));
    transfer(LAST);
}

#[inline(never)]
fn write_words(sequence: u64) {
    // SAFETY: the producer owns the writable alias until it publishes the
    // request. It only starts the next write after the consumer releases its reply.
    unsafe {
        asm!(
            "2:",
            "mov [rdi], rsi",
            "lea rax, [rsi + 1]", "mov [rdi + 8], rax",
            "lea rax, [rsi + 2]", "mov [rdi + 16], rax",
            "lea rax, [rsi + 3]", "mov [rdi + 24], rax",
            "add rsi, 4", "add rdi, 32", "dec ecx", "jnz 2b",
            inout("rdi") BASE => _, inout("rsi") sequence => _,
            inout("ecx") WORDS / 4 => _, out("rax") _, options(nostack),
        )
    };
}

#[inline(never)]
fn read_words() -> u64 {
    let sum: u64;
    // SAFETY: the consumer owns the readable alias from the acquire of
    // the request to the release of the acknowledgement.
    unsafe {
        asm!(
            "xor eax, eax",
            "2:",
            "add rax, [rdi]", "add rax, [rdi + 8]",
            "add rax, [rdi + 16]", "add rax, [rdi + 24]",
            "add rdi, 32", "dec ecx", "jnz 2b",
            inout("rdi") ALIAS => _, inout("ecx") WORDS / 4 => _,
            out("rax") sum, options(nostack),
        )
    };
    sum
}

pub(crate) fn run<P: Words, M: Memory>(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    cpus: u32,
) -> fmt::Result {
    let clock = Clock::on_cpu(0);
    if cpus == 4 {
        shared::<P, M>(output, &clock)
    } else {
        maps::<P, M>(output, &clock)
    }
}

fn shared<P: Words, M: Memory>(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
) -> fmt::Result {
    let memory = M::create(BYTES);
    let write = Range {
        start: BASE,
        bytes: BYTES,
    };
    let read = Range {
        start: ALIAS,
        bytes: BYTES,
    };
    memory.map(clock, write);
    memory.map(clock, read);

    P::participants(3);
    output.case_start(SHARED)?;
    P::drain();
    // The producer needs the time for its samples before the first request.
    let producer = P::start(1, PRODUCER);
    let consumer = P::start(0, CONSUMER);
    P::join(producer);
    P::join(consumer);
    P::participants(1);

    for range in [write, read] {
        memory.unmap(clock, range);
        for address in range.pages() {
            memory.check_page(address, None);
        }
    }
    memory.close();
    assert_eq!(REPLY.sequence.load(Acquire), LAST, "final exchange");
    // SAFETY: sample writes precede the final request and acknowledgement.
    // Both threads have joined and the storage will not be taken again.
    let ticks = unsafe { &*TICKS.ticks.get() };
    output.case_end(
        4,
        CaseResult {
            name: SHARED,
            series: &[Series::new(1, ticks)],
            counts: &[Counter {
                name: "bytes-per-sample",
                cpu: 1,
                value: BYTES as u64,
            }],
        },
    )
}

fn maps<P: Words, M: Memory>(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
) -> fmt::Result {
    type MapTicks = [[u64; SAMPLES]; 4];
    let storage = Range {
        start: ALIAS + 8 * 1024 * 1024,
        bytes: size_of::<MapTicks>(),
    };
    let sample_memory = M::create(storage.bytes);
    sample_memory.map(clock, storage);
    let samples = core::ptr::with_exposed_provenance_mut::<MapTicks>(storage.start);
    // SAFETY: this freshly initialized, writable mapping has no aliases and
    // is owned by this thread until the last series has been written.
    let [map_one, unmap_one, map_many, unmap_many] = unsafe { &mut *samples };

    const LARGE: usize = 512 * PAGE;
    let memory = M::create(LARGE);
    let alias = Range {
        start: ALIAS,
        bytes: LARGE,
    };
    memory.map(clock, alias);
    output.case_start(MAPS)?;
    P::drain();
    for (bytes, (maps, unmaps)) in [
        (PAGE, (&mut *map_one, &mut *unmap_one)),
        (LARGE, (&mut *map_many, &mut *unmap_many)),
    ] {
        let range = Range { start: BASE, bytes };
        memory.map(clock, range);
        for (address, reference) in range.pages().zip(alias.pages()) {
            memory.check_page(address, Some(reference));
            // SAFETY: the target is a live, writable mapping used only here.
            unsafe { (address as *mut u64).write_volatile((address ^ bytes) as u64) };
            // SAFETY: the reference alias is a live mapping used only here.
            let actual = unsafe { (reference as *const u64).read_volatile() };
            let expected = (address ^ bytes) as u64;
            assert_eq!(actual, expected, "writable alias at {address:#x}");
        }
        memory.unmap(clock, range);
        for address in range.pages() {
            memory.check_page(address, None);
        }

        unmaps.fill(0);
        black_box(&mut *unmaps);
        record(MAP_WARM, maps, |index| {
            let map = memory.map(clock, range);
            let unmap = memory.unmap(clock, range);
            if let Some(slot) = index.checked_sub(MAP_WARM).and_then(|i| unmaps.get_mut(i)) {
                *slot = unmap;
            }
            map
        });
        for address in range.pages() {
            memory.check_page(address, None);
        }
    }
    memory.unmap(clock, alias);
    for address in alias.pages() {
        memory.check_page(address, None);
    }
    memory.close();

    let result = output.case_end(
        1,
        CaseResult {
            name: MAPS,
            series: &[
                Series::named("map-1", map_one),
                Series::named("unmap-1", unmap_one),
                Series::named("map-512", map_many),
                Series::named("unmap-512", unmap_many),
            ],
            counts: &[],
        },
    );
    sample_memory.unmap(clock, storage);
    for address in storage.pages() {
        sample_memory.check_page(address, None);
    }
    sample_memory.close();
    result
}
