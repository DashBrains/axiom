//! `test-clock`: wall-clock time and entropy, from ring 3 through the
//! syscall proxy. The harness pins QEMU's clock to 2024-02-29 12:00:00 UTC
//! and boots this image twice: `clock` on a CPU with RDRAND, and `clock-2`
//! on one without.
//!
//! - **Time:** `time` returns the kernel's clock, at or after the pinned
//!   time, and advances with the ticks; a fresh CMOS reading agrees with
//!   it.
//! - **Clocks:** `clock_read` gives `ticks` and `time` in nanoseconds, and
//!   `clock_info` describes both clocks. Without a date only the monotonic
//!   clock can be read. The date moves in the same steps as the monotonic
//!   clock. Other clocks and bad records are refused, and a 1.0
//!   program reaches neither call.
//! - **Range:** the last date with an offset in range is kept. One second later
//!   there is no date, and neither for the start of 1970.
//! - **With RDRAND:** `random` fills up to 256 bytes, and two fills
//!   differ; a length over 256 and buffers that are unmapped, read-only,
//!   in the kernel, or only partly mapped are refused, with nothing
//!   written; a source with nothing ready for 10 attempts is `Busy` (all
//!   or nothing), and 9 failed attempts are retried. The network service
//!   seeds its identifiers from it.
//! - **Without RDRAND:** `random` is `Unavailable` for every length, with
//!   nothing written, and the network service reports predictable
//!   identifiers.
//! - **Leaks:** every count returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::clock::{ClockInfo, MONOTONIC, TICK_NANOS, UTC, tick_start};
use abi::{AxiomError, syscall, user, version};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use net_protocol::{Reply, Request, SeedReply, SeedSource};

use crate::arch;
use crate::console::println;
use crate::devices::{entropy, wall_clock};
use crate::process::services::{self, Service};
use crate::process::usermode;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::netclient::{ask, connected, idle};
use crate::tests::proxy::{DATA, MAILBOX, Proxy};

use super::to_usize;

/// The harness's `-rtc base=2024-02-29T12:00:00`.
const PINNED: u64 = 1_709_208_000;
/// The RTC runs from QEMU's start, through the firmware: a generous bound
/// on the time from there to this check.
const BOOT_BOUND: u64 = 300;
/// The proxy maps its mailbox, data, and path pages, and nothing after.
const UNMAPPED: u64 = MAILBOX + 5 * user::PAGE_SIZE;
const PATTERN: u8 = 0xA5;

pub(super) fn run() {
    let baseline = counts();
    let present = entropy::present();
    let mut c = Checks::new("clock");
    let (mut p, _) = Proxy::new(&[]);

    time(&mut c, &mut p);
    legacy(&mut c, &mut p);
    let (mut current, _) = Proxy::for_version(version::CURRENT, &[]);
    clocks(&mut c, &mut current);
    refused_clocks(&mut c, &mut current);
    without_date(&mut c, &mut current);
    range(&mut c, &mut current);
    drop(current);
    if present {
        random(&mut c, &mut p);
    } else {
        no_random(&mut c, &mut p);
    }
    drop(p);

    let source = if present {
        SeedSource::Entropy
    } else {
        SeedSource::Predictable
    };
    seed(&mut c, source);
    c.check("every count is back at its baseline")
        .equals(counts(), baseline);

    println!(
        "test clock: {} checks passed ({})",
        c.passed(),
        if present {
            arch::entropy::SOURCE_NAME
        } else {
            arch::entropy::MISSING_SOURCE_NAME
        }
    );
}

fn time(c: &mut Checks, p: &mut Proxy) {
    let seen = p.call(syscall::TIME, [0; 5]);
    let kernel = wall_clock::now();

    c.check("time from ring 3 is the kernel's clock, at or after the pinned time")
        .equals(
            seen.map(|seconds| {
                let close = kernel.is_some_and(|kernel| kernel.abs_diff(seconds) <= 1);
                (close, (PINNED..=PINNED + BOOT_BOUND).contains(&seconds))
            }),
            Ok((true, true)),
        );

    let before = p.call(syscall::TIME, [0; 5]);
    idle(300);
    let after = p.call(syscall::TIME, [0; 5]);
    c.check("after 300 ticks, time has advanced 3 seconds (4 if a tick passed between)")
        .equals(
            before.and_then(|before| after.map(|after| (3..=4).contains(&(after - before)))),
            Ok(true),
        );

    let fresh = wall_clock::sample().map(|(_, seconds)| seconds);
    let now = p.call(syscall::TIME, [0; 5]).unwrap_or(0);
    let drift = fresh.map(|fresh| now.cast_signed() - fresh.cast_signed());

    println!("clock: time() minus a fresh CMOS reading: {drift:?} s");
    c.check("a fresh CMOS reading agrees within 2 seconds")
        .equals(drift.map(|drift| drift.abs() <= 2), Ok(true));
}

fn clock_read(p: &mut Proxy, clock: u32) -> Result<u64, AxiomError> {
    p.call(syscall::CLOCK_READ, [clock.into(), 0, 0, 0, 0])
}

fn clock_info(p: &mut Proxy, clock: u32) -> Result<ClockInfo, AxiomError> {
    p.write(DATA, &[PATTERN; ClockInfo::SIZE]);
    p.call(syscall::CLOCK_INFO, [clock.into(), DATA, 0, 0, 0])?;
    let mut record = [0; ClockInfo::SIZE];
    p.read(DATA, &mut record);
    Ok(ClockInfo::decode(&record))
}

/// Whether `clock_read` gives the same time as an older call, which counts it in
/// steps of `step` nanoseconds. The older one is read before and after, so the
/// answer does not depend on how long the calls take.
fn agrees(p: &mut Proxy, (clock, older, step): (u32, u64, u64)) -> bool {
    let older = |p: &mut Proxy| p.call(older, [0; 5]).expect("a clock");
    let first = older(p);
    let value = clock_read(p, clock).expect("clock_read");
    let last = older(p);
    (first..=last).contains(&(value / step))
}

fn clocks(c: &mut Checks, p: &mut Proxy) {
    let both = |p: &mut Proxy| {
        [
            agrees(p, (MONOTONIC, syscall::TICKS, TICK_NANOS)),
            agrees(p, (UTC, syscall::TIME, 1_000_000_000)),
        ]
    };
    let before = both(p);
    let start = clock_read(p, MONOTONIC);
    idle(150);
    let end = clock_read(p, MONOTONIC);
    c.check("the clocks agree with ticks and time, also 150 ticks later")
        .equals((before, both(p)), ([true; 2], [true; 2]));
    c.check("the monotonic clock steps by whole ticks").equals(
        start.and_then(|start| end.map(|end| (end - start >= 150 * TICK_NANOS, end % TICK_NANOS))),
        Ok((true, 0)),
    );
    let mut three =
        || [MONOTONIC, UTC, MONOTONIC].map(|clock| clock_read(p, clock).expect("clock_read"));
    let [first, date, last] = three();
    idle(50);
    let [later_first, later_date, later_last] = three();
    c.check("the date moves on as far as the monotonic clock does")
        .equals(
            (later_first - last..=later_last - first).contains(&(later_date - date)),
            true,
        );

    let info = |source| ClockInfo {
        resolution: 10_000_000,
        changes: 0,
        source,
        reserved: 0,
    };
    c.check("clock_info has the resolution, and the source of the date")
        .equals(
            [MONOTONIC, UTC].map(|clock| clock_info(p, clock)),
            [Ok(info(0)), Ok(info(1))],
        );
}

fn legacy(c: &mut Checks, p: &mut Proxy) {
    mark(p, DATA, ClockInfo::SIZE);
    let read = clock_read(p, MONOTONIC);
    let info = p.call(syscall::CLOCK_INFO, [MONOTONIC.into(), DATA, 0, 0, 0]);
    c.check("a 1.0 program reaches neither clock_read nor clock_info")
        .equals(
            (read, info, untouched(p, DATA, ClockInfo::SIZE)),
            (
                Err(AxiomError::InvalidArgument),
                Err(AxiomError::InvalidArgument),
                true,
            ),
        );
}

fn refused_clocks(c: &mut Checks, p: &mut Proxy) {
    let others = [0, 3, 4, u64::from(u32::MAX), (1 << 32) | 1, u64::MAX];
    mark(p, DATA, ClockInfo::SIZE);
    c.check("no other clock can be read or described").equals(
        (
            others.map(|clock| p.call(syscall::CLOCK_READ, [clock, 0, 0, 0, 0])),
            others.map(|clock| p.call(syscall::CLOCK_INFO, [clock, DATA, 0, 0, 0])),
            untouched(p, DATA, ClockInfo::SIZE),
        ),
        (
            [Err(AxiomError::InvalidArgument); 6],
            [Err(AxiomError::InvalidArgument); 6],
            true,
        ),
    );

    let partial = UNMAPPED - 8;
    mark(p, partial, 8);
    let bad = [
        0,
        UNMAPPED,
        usermode::CODE_BASE,
        arch::testing::KERNEL_TEST_ADDRESS,
        partial,
        u64::MAX - 7,
    ];
    c.check("nor can a record go where the program cannot write")
        .equals(
            (
                bad.map(|at| p.call(syscall::CLOCK_INFO, [MONOTONIC.into(), at, 0, 0, 0])),
                untouched(p, partial, 8),
            ),
            ([Err(AxiomError::InvalidArgument); 6], true),
        );
}

/// What a program sees of the date: `time`, clock 2, and the source.
fn date(p: &mut Proxy) -> (Result<u64, AxiomError>, Result<u64, AxiomError>, u32) {
    let time = p.call(syscall::TIME, [0; 5]);
    let read = clock_read(p, UTC);
    let info = clock_info(p, UTC).expect("clock_info works without a date");
    (time, read, info.source)
}

const NO_DATE: (Result<u64, AxiomError>, Result<u64, AxiomError>, u32) = (
    Err(AxiomError::Unavailable),
    Err(AxiomError::Unavailable),
    0,
);

fn without_date(c: &mut Checks, p: &mut Proxy) {
    wall_clock::HIDDEN.store(true, Ordering::Release);
    let seen = (date(p), agrees(p, (MONOTONIC, syscall::TICKS, TICK_NANOS)));
    wall_clock::HIDDEN.store(false, Ordering::Release);
    c.check("without a date only the monotonic clock can be read")
        .equals(seen, (NO_DATE, true));
}

/// Made-up readings of the hardware clock at the edges of the range, each with
/// the ticks at which it was read.
fn range(c: &mut Checks, p: &mut Proxy) {
    for (name, ticks, last) in [
        ("at boot 9,223,372,036 s is the last date", 0, 9_223_372_036),
        ("15 ticks later it is 9,223,372,037 s", 15, 9_223_372_037),
    ] {
        let read_at = tick_start(ticks);
        let kept = wall_clock::keep(last, read_at);
        let (time, read, source) = date(p);
        let is_after = [time, read.map(|nanos| nanos / 1_000_000_000)]
            .map(|seconds| seconds.is_ok_and(|seconds| seconds >= last));
        let beyond = wall_clock::keep(last + 1, read_at);
        c.check(name).equals(
            (kept, is_after, source, beyond, date(p)),
            (
                Ok(()),
                [true; 2],
                1,
                Err(wall_clock::Error::OutOfRange),
                NO_DATE,
            ),
        );
    }

    let kept = wall_clock::keep(0, tick_start(1));
    c.check("the start of 1970 with ticks counted is no date")
        .equals(
            (kept, date(p)),
            (Err(wall_clock::Error::OutOfRange), NO_DATE),
        );

    let real = wall_clock::init().map(|_| ());
    c.check("the real date is back").equals(
        (real, agrees(p, (UTC, syscall::TIME, 1_000_000_000))),
        (Ok(()), true),
    );
}

/// `random(pointer, length)` from ring 3.
fn call_random(p: &mut Proxy, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    p.call(syscall::RANDOM, [pointer, length, 0, 0, 0])
}

/// Fills `length` bytes at `at` with the pattern.
fn mark(p: &mut Proxy, at: u64, length: usize) {
    p.write(at, &alloc::vec![PATTERN; length]);
}

fn read(p: &Proxy, at: u64, length: usize) -> Vec<u8> {
    let mut bytes = alloc::vec![0; length];
    p.read(at, &mut bytes);
    bytes
}

fn untouched(p: &Proxy, at: u64, length: usize) -> bool {
    read(p, at, length).iter().all(|&byte| byte == PATTERN)
}

fn random(c: &mut Checks, p: &mut Proxy) {
    let max = to_usize(syscall::MAX_RANDOM);
    mark(p, DATA, max);

    let first = call_random(p, DATA, syscall::MAX_RANDOM).map(|_| read(p, DATA, max));
    let second = call_random(p, DATA, syscall::MAX_RANDOM).map(|_| read(p, DATA, max));

    c.check("random fills 256 bytes, and two fills differ")
        .equals(
            first.and_then(|first| {
                second.map(|second| first != second && first.iter().any(|&b| b != PATTERN))
            }),
            Ok(true),
        );

    c.check("a length of 0 is nothing, and over 256 is refused")
        .equals(
            (
                call_random(p, DATA, 0),
                call_random(p, DATA, syscall::MAX_RANDOM + 1),
            ),
            (Ok(0), Err(AxiomError::InvalidArgument)),
        );

    // The partly mapped buffer: 8 mapped bytes, then the unmapped page.
    let partial = UNMAPPED - 8;
    mark(p, partial, 8);

    c.check(
        "unmapped, read-only, kernel, and partly mapped buffers are refused, with nothing written",
    )
    .equals(
        (
            [
                call_random(p, user::WINDOW_START, 8),
                call_random(p, usermode::CODE_BASE, 8),
                call_random(p, arch::testing::KERNEL_TEST_ADDRESS, 8),
                call_random(p, partial, 16),
            ],
            untouched(p, partial, 8),
        ),
        ([Err(AxiomError::InvalidArgument); 4], true),
    );

    mark(p, DATA, 16);
    entropy::fail_next(arch::entropy::ATTEMPTS_PER_WORD);
    c.check("a source with nothing ready for 10 attempts is Busy, with nothing written")
        .equals(
            (call_random(p, DATA, 16), untouched(p, DATA, 16)),
            (Err(AxiomError::Busy), true),
        );

    entropy::fail_next(arch::entropy::ATTEMPTS_PER_WORD - 1);
    c.check("9 failed attempts are retried, and the 10th fills the buffer")
        .equals(
            (call_random(p, DATA, 8), untouched(p, DATA, 8)),
            (Ok(8), false),
        );
    entropy::fail_next(0);
}

fn no_random(c: &mut Checks, p: &mut Proxy) {
    mark(p, DATA, 256);
    c.check("without RDRAND, random is Unavailable for every length, with nothing written")
        .equals(
            (
                [
                    call_random(p, DATA, 0),
                    call_random(p, DATA, 1),
                    call_random(p, DATA, syscall::MAX_RANDOM),
                ],
                call_random(p, DATA, syscall::MAX_RANDOM + 1),
                untouched(p, DATA, 256),
            ),
            (
                [Err(AxiomError::Unavailable); 3],
                Err(AxiomError::InvalidArgument),
                true,
            ),
        );
}

/// The network service's identifiers come from `random` when it works.
fn seed(c: &mut Checks, want: SeedSource) {
    c.check("the network service starts")
        .equals(services::start(Service::Network).map_err(|_| ()), Ok(true));

    let entry = services::connect(Service::Network).expect("connect endpoint");
    let (mut net, handles) = Proxy::for_version(version::CURRENT, &[(entry, abi::Rights::WRITE)]);
    let channel = connected(&mut net, handles[0]).expect("connect");
    let reply = ask(
        &mut net,
        channel,
        &crate::tests::netclient::encode(&Request::Seed),
    )
    .expect("seed");

    c.check("the network service reports where its identifiers come from")
        .equals(
            SeedReply::decode(&reply, 0).ok().map(|reply| reply.source),
            Some(want),
        );

    net.close(channel).expect("close");
    drop(net);
    services::stop(Service::Network).expect("stop");
}
