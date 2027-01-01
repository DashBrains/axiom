//! Same-CPU handovers and private-word wakes shared by the two guests.

use core::cell::UnsafeCell;
use core::fmt;
use core::hint::{black_box, spin_loop};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

use super::memory::{self, CONSUMER, PRODUCER};
use super::{CaseResult, Clock, Counter, EXCHANGES, SAMPLES, Serial, Series, WARM_UP};

const SWITCH: &str = "switch";
const WAKE: &str = "futex-wake";
const ATTEMPTS: u32 = 16;
const WAITER: usize = 2 * PAIRS.len();
#[expect(
    clippy::cast_possible_truncation,
    reason = "the generation range fits in half a word"
)]
const LAST: u32 = EXCHANGES as u32;
const _: () = assert!(EXCHANGES < u32::MAX as usize / 2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Wait {
    Changed,
    Woken,
}

pub(crate) trait Words {
    type Thread;

    fn start(index: usize, role: usize) -> Self::Thread;
    fn join(thread: Self::Thread);
    fn participants(cpus: u32);
    fn drain();
    #[cfg(feature = "lock-study-counters")]
    fn profile_switch(_operation: u64) {}
    fn nudges() -> Option<u64>;
    fn wait(word: &AtomicU32, expected: u32) -> Wait;
    fn wake(word: &AtomicU32) -> u32;
    fn yield_cpu();
    fn switches() -> u64;
    fn timed_wake(clock: &Clock, word: &AtomicU32) -> ((u64, u64), u32);
}

fn wait_generation<P: Words>(word: &AtomicU32, expected: u32, what: &str) {
    loop {
        let seen = word.load(Acquire);
        if seen >= expected {
            assert_eq!(seen, expected, "{what}");
            return;
        }
        P::yield_cpu();
    }
}

#[repr(align(128))]
struct SwitchWords {
    request: AtomicU32,
    turn: AtomicU32,
    completed: AtomicU32,
}

struct SwitchPair {
    words: SwitchWords,
    responder_started: AtomicBool,
    taken: AtomicBool,
    ready: AtomicBool,
    result: UnsafeCell<SwitchResult>,
    responder_switches: AtomicU64,
}

struct SwitchResult {
    samples: [u64; SAMPLES],
    request_zeros: u64,
    reply_zeros: u64,
    initiator_switches: u64,
}

// SAFETY: only the initiator writes the result, before releasing `ready`.
// Readers acquire `ready` before borrowing the finished result.
unsafe impl Sync for SwitchPair {}

impl SwitchPair {
    #[expect(
        clippy::large_stack_arrays,
        reason = "initialized only in static storage"
    )]
    const fn new() -> Self {
        Self {
            words: SwitchWords {
                request: AtomicU32::new(0),
                turn: AtomicU32::new(0),
                completed: AtomicU32::new(0),
            },
            responder_started: AtomicBool::new(false),
            taken: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            result: UnsafeCell::new(SwitchResult {
                samples: [0; SAMPLES],
                request_zeros: 0,
                reply_zeros: 0,
                initiator_switches: 0,
            }),
            responder_switches: AtomicU64::new(0),
        }
    }

    fn initiate<P: Words>(&self, clock: &Clock) {
        assert!(
            !self.taken.swap(true, Relaxed),
            "switch initiator already started"
        );
        // SAFETY: only the first initiator can get here.
        let result = unsafe { &mut *self.result.get() };
        result.samples.fill(0);
        black_box(&mut result.samples);
        while !self.responder_started.load(Acquire) {
            P::yield_cpu();
        }
        let before = P::switches();
        if clock.serializing_lfence {
            self.rounds::<P, true>(clock, result);
        } else {
            self.rounds::<P, false>(clock, result);
        }
        result.initiator_switches = P::switches() - before;
        clock.check_cpu();
        assert!(
            result.initiator_switches >= u64::from(LAST),
            "missing initiator switches"
        );
        self.ready.store(true, Release);
    }

    fn rounds<P: Words, const LFENCE: bool>(&self, clock: &Clock, result: &mut SwitchResult) {
        for generation in (1..).take(WARM_UP) {
            self.turnaround::<P, LFENCE>((clock, generation), result);
        }
        barrier(&WARMED);
        for (index, generation) in (1..LAST).skip(WARM_UP).enumerate() {
            let elapsed = self.turnaround::<P, LFENCE>((clock, generation), result);
            *result.samples.get_mut(index).expect("switch sample index") = elapsed;
        }
        barrier(&MEASURED);
        self.turnaround::<P, LFENCE>((clock, LAST), result);
    }

    #[inline(never)]
    fn wake_request<P: Words>(&self) -> u64 {
        wake_one::<P, _>(|| ((), P::wake(&self.words.request))).1
    }

    fn turnaround<P: Words, const LFENCE: bool>(
        &self,
        (clock, generation): (&Clock, u32),
        result: &mut SwitchResult,
    ) -> u64 {
        let request = generation * 2 - 1;
        let before = clock.stamp::<LFENCE>();
        self.words.turn.store(request, Release);
        let zeros = self.wake_request::<P>();
        let waited = P::wait(&self.words.turn, request);
        let reply = self.words.turn.load(Acquire);
        let after = clock.stamp::<LFENCE>();

        let elapsed = before.elapsed(after, clock.cpu);
        assert_eq!(reply, request + 1, "switch reply generation");
        let completed = loop {
            let seen = self.words.completed.load(Acquire);
            if seen > request {
                break seen;
            }
            P::yield_cpu();
        };
        assert_eq!(completed / 2, generation, "switch completion generation");
        let woken = completed % 2;
        assert!(
            matches!((waited, woken), (Wait::Woken, 1) | (Wait::Changed, 0)),
            "switch reply wake result: {waited:?}, {woken}"
        );
        result.request_zeros += zeros;
        result.reply_zeros += u64::from(1 - woken);
        elapsed
    }

    fn respond<P: Words>(&self, clock: &Clock) {
        let before = P::switches();
        self.responder_started.store(true, Release);
        for generation in 1..=LAST {
            assert_eq!(
                P::wait(&self.words.request, 0),
                Wait::Woken,
                "switch request wait"
            );
            let request = generation * 2 - 1;
            assert_eq!(
                self.words.turn.load(Acquire),
                request,
                "switch request generation"
            );
            clock.check_running_cpu();
            self.words.turn.store(request + 1, Release);
            let woken = P::wake(&self.words.turn);
            assert!(woken <= 1, "switch reply woke {woken}");
            self.words.completed.store(request + 1 + woken, Release);
        }
        let count = P::switches() - before;
        clock.check_cpu();
        assert!(count >= u64::from(LAST), "missing responder switches");
        self.responder_switches.store(count, Release);
    }

    fn result(&self) -> &SwitchResult {
        assert!(self.ready.load(Acquire), "missing switch result");
        // SAFETY: the initiator released `ready` after its last write.
        unsafe { &*self.result.get() }
    }
}

static ACTIVE: AtomicU32 = AtomicU32::new(0);
static WARMED: AtomicU32 = AtomicU32::new(0);
static MEASURED: AtomicU32 = AtomicU32::new(0);
static PAIRS: [SwitchPair; 4] = [const { SwitchPair::new() }; 4];

fn barrier(arrived: &AtomicU32) {
    arrived.fetch_add(1, AcqRel);
    while arrived.load(Acquire) < ACTIVE.load(Relaxed) {
        spin_loop();
    }
}

fn switch_end(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    cpus: u32,
    nudges: Option<u64>,
) -> fmt::Result {
    let mut series = [Series::new(0, &[]); PAIRS.len()];
    let mut counts = [Counter {
        name: "inactive-nudges",
        cpu: 0,
        value: 0,
    }; 17];
    let mut used = 0;
    for (cpu, pair) in (0..cpus).zip(&PAIRS) {
        let result = pair.result();
        let responder = pair.responder_switches.load(Acquire);
        assert!(
            responder >= u64::from(LAST),
            "missing switch responder result"
        );
        series[cpu as usize] = Series::new(cpu, &result.samples);
        for (name, value) in [
            ("initiator-switches", result.initiator_switches),
            ("responder-switches", responder),
            ("request-zero-wakes", result.request_zeros),
            ("reply-zero-wakes", result.reply_zeros),
        ] {
            counts[used] = Counter { name, cpu, value };
            used += 1;
        }
    }
    if let Some(value) = nudges {
        counts[used].value = value;
        used += 1;
    }
    output.case_end(
        cpus,
        CaseResult {
            name: SWITCH,
            series: &series[..cpus as usize],
            counts: &counts[..used],
        },
    )
}

#[repr(align(128))]
struct WakePair {
    word: AtomicU32,
    announced: AtomicU32,
    ack: AtomicU32,
    returned_at: AtomicU64,
}

static WAKER: WakePair = WakePair {
    word: AtomicU32::new(0),
    announced: AtomicU32::new(0),
    ack: AtomicU32::new(0),
    returned_at: AtomicU64::new(0),
};

impl WakePair {
    fn wait<P: Words>(&self, clock: &Clock) {
        for round in 1..=LAST {
            self.announced.store(round, Release);
            assert_eq!(
                P::wait(&self.word, 0),
                Wait::Woken,
                "futex wake waiter result"
            );
            self.returned_at.store(clock.waiter_turn(), Relaxed);
            self.ack.store(round, Release);
        }
        clock.check_cpu();
    }

    fn measure<P: Words>(&self, clock: &Clock, (samples, flags): (&mut [u64], &mut [bool])) -> u64 {
        flags.fill(false);
        black_box(&mut *flags);
        let mut zeros = 0;
        super::record(WARM_UP, samples, |index| {
            let round = u32::try_from(index + 1).expect("wake generation");
            let ((ticks, end), retries) =
                self.exchange::<P, _>(round, || P::timed_wake(clock, &self.word));
            if let Some(sample) = index.checked_sub(WARM_UP) {
                let returned = self.returned_at.load(Relaxed);
                flags[sample] = returned < end;
            }
            zeros += retries;
            ticks
        });
        zeros += self.exchange::<P, _>(LAST, || ((), P::wake(&self.word))).1;
        clock.check_cpu();
        zeros
    }

    fn exchange<P: Words, T>(&self, round: u32, attempt: impl FnMut() -> (T, u32)) -> (T, u64) {
        wait_generation::<P>(&self.announced, round, "futex wake announcement");
        P::yield_cpu();
        let result = wake_one::<P, _>(attempt);
        wait_generation::<P>(&self.ack, round, "futex wake acknowledgement");
        result
    }
}

fn wake_one<P: Words, T>(mut attempt: impl FnMut() -> (T, u32)) -> (T, u64) {
    for zeros in 0..ATTEMPTS {
        let (sample, woken) = attempt();
        match woken {
            1 => return (sample, u64::from(zeros)),
            0 => P::yield_cpu(),
            _ => panic!("private wake returned {woken}"),
        }
    }
    panic!("private wake exhausted {ATTEMPTS} attempts");
}

fn wake_end(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    (cpus, samples, flags): (u32, &[u64], &[bool]),
    (zeros, nudges): (u64, Option<u64>),
) -> fmt::Result {
    let acks = u64::from(WAKER.ack.load(Acquire));
    let ran = flags.iter().filter(|&&ran| ran).count() as u64;
    let counts = [
        ("attempts", acks + zeros),
        ("zero-wakes", zeros),
        ("waiter-acks", acks),
        ("waiter-ran", ran),
        ("inactive-nudges", nudges.unwrap_or(0)),
    ]
    .map(|(name, value)| Counter {
        name,
        cpu: 0,
        value,
    });
    output.case_end(
        cpus,
        CaseResult {
            name: WAKE,
            series: &[Series {
                name: None,
                cpu: 0,
                ticks: samples,
                waiter_ran: Some(flags),
            }],
            counts: &counts[..if nudges.is_some() { 5 } else { 4 }],
        },
    )
}

#[repr(align(16))]
pub(crate) struct Stack(UnsafeCell<[u8; 32 * 1024]>);

// SAFETY: the launcher reserves one stack per live worker and waits for its exit.
unsafe impl Sync for Stack {}

impl Stack {
    pub(crate) fn top(&self) -> usize {
        self.0.get().wrapping_add(1).expose_provenance()
    }
}

pub(crate) static STACKS: [Stack; 7] = [const { Stack(UnsafeCell::new([0; 32 * 1024])) }; 7];

pub(crate) fn worker<P: Words>(role: usize) {
    if role == WAITER {
        WAKER.wait::<P>(&Clock::on_cpu(0));
        return;
    }
    let clock = Clock::on_cpu(worker_cpu(role));
    if matches!(role, PRODUCER | CONSUMER) {
        memory::worker(&clock, role);
        return;
    }
    let pair = PAIRS.get(clock.cpu as usize).expect("worker CPU");
    if role.is_multiple_of(2) {
        pair.initiate::<P>(&clock);
    } else {
        pair.respond::<P>(&clock);
    }
}

pub(crate) fn run<P: Words>(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    cpus: u32,
    samples: &mut [u64],
) -> fmt::Result {
    let clock = Clock::on_cpu(0);
    assert_eq!(ACTIVE.swap(cpus, Relaxed), 0);
    P::participants(cpus);
    output.case_start(SWITCH)?;
    P::drain();
    #[cfg(feature = "lock-study-counters")]
    P::profile_switch(8);
    let mut threads = [const { None }; STACKS.len()];
    for (index, (slot, role)) in threads.iter_mut().zip(1..2 * cpus as usize).enumerate() {
        *slot = Some(P::start(index, role));
    }
    PAIRS[0].initiate::<P>(&clock);
    for thread in threads.into_iter().flatten() {
        P::join(thread);
    }
    #[cfg(feature = "lock-study-counters")]
    P::profile_switch(9);
    switch_end(output, cpus, P::nudges())?;

    P::participants(1);
    output.case_start(WAKE)?;
    P::drain();
    let waiter = P::start(0, WAITER);
    let mut flags = [false; SAMPLES];
    let zeros = WAKER.measure::<P>(&clock, (samples, &mut flags));
    P::join(waiter);
    wake_end(output, (cpus, samples, &flags), (zeros, P::nudges()))
}

pub(crate) fn worker_cpu(role: usize) -> u32 {
    match role {
        WAITER => 0,
        PRODUCER => 1,
        CONSUMER => 2,
        _ => u32::try_from(role / 2).expect("worker CPU"),
    }
}
