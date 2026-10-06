//! `test-clock`: wall-clock time and entropy (M24, ADR 0028), from ring 3
//! through the syscall proxy. The harness pins QEMU's clock to
//! 2024-02-29 12:00:00 UTC and boots this image twice: `clock` on a CPU
//! with RDRAND, and `clock-2` on one without.
//!
//! - **Time:** `time` returns the kernel's clock, at or after the pinned
//!   time, and advances with the ticks; a fresh CMOS reading agrees with
//!   it.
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

use abi::{AxiomError, syscall, user};
use alloc::vec::Vec;

use crate::arch;
use crate::console::println;
use crate::devices::{entropy, wall_clock};
use crate::process::services::{self, Service};
use crate::process::usermode;
use crate::scheduler::{self, clock};
use crate::tests::counts;
use crate::tests::netclient::{Checks, ask, connected};
use crate::tests::proxy::{DATA, MAILBOX, Proxy};

/// The harness's `-rtc base=2024-02-29T12:00:00`.
const PINNED: u64 = 1_709_208_000;
/// The RTC runs from QEMU's start, through the firmware: a generous bound
/// on the time from there to this check.
const BOOT_BOUND: u64 = 300;
/// The proxy maps its mailbox, data, and path pages, and nothing after.
const UNMAPPED: u64 = MAILBOX + 5 * user::PAGE_SIZE;
const KERNEL_ADDRESS: u64 = 0xffff_8000_0000_0000;
const PATTERN: u8 = 0xA5;

pub fn run() {
    let baseline = counts();
    let present = entropy::present();
    let mut c = Checks {
        case: "clock",
        passed: 0,
    };
    let (mut p, _) = Proxy::new(&[]);
    time(&mut c, &mut p);
    if present {
        random(&mut c, &mut p);
    } else {
        no_random(&mut c, &mut p);
    }
    drop(p);
    seed(&mut c, present);
    c.expect("every count is back at its baseline", counts(), baseline);
    println!(
        "test clock: {} checks passed ({})",
        c.passed,
        if present { "RDRAND" } else { "no RDRAND" }
    );
}

/// Waits `ticks` timer ticks.
fn wait(ticks: u64) {
    let until = clock::ticks() + ticks;
    while clock::ticks() < until {
        scheduler::kernel_yield();
    }
}

fn time(c: &mut Checks, p: &mut Proxy) {
    let seen = p.call(syscall::TIME, [0; 5]);
    let kernel = wall_clock::now();
    c.expect(
        "time from ring 3 is the kernel's clock, at or after the pinned time",
        seen.map(|seconds| {
            let close = kernel.is_some_and(|kernel| kernel.abs_diff(seconds) <= 1);
            (close, (PINNED..=PINNED + BOOT_BOUND).contains(&seconds))
        }),
        Ok((true, true)),
    );
    let before = p.call(syscall::TIME, [0; 5]);
    wait(300);
    let after = p.call(syscall::TIME, [0; 5]);
    c.expect(
        "after 300 ticks, time has advanced 3 seconds (4 if a tick passed between)",
        before.and_then(|before| after.map(|after| (3..=4).contains(&(after - before)))),
        Ok(true),
    );
    let fresh = cmos_rtc::read_settled(arch::cmos::read)
        .and_then(|reading| cmos_rtc::decode(&reading))
        .map(|(_, seconds)| seconds);
    let now = p.call(syscall::TIME, [0; 5]).unwrap_or(0);
    let drift = fresh.map(|fresh| now as i64 - fresh as i64);
    println!("clock: time() minus a fresh CMOS reading: {drift:?} s");
    c.expect(
        "a fresh CMOS reading agrees within 2 seconds",
        drift.map(|drift| drift.abs() <= 2),
        Ok(true),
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
    let max = syscall::MAX_RANDOM as usize;
    mark(p, DATA, max);
    let first = call_random(p, DATA, syscall::MAX_RANDOM).map(|_| read(p, DATA, max));
    let second = call_random(p, DATA, syscall::MAX_RANDOM).map(|_| read(p, DATA, max));
    c.expect(
        "random fills 256 bytes, and two fills differ",
        first.and_then(|first| {
            second.map(|second| first != second && first.iter().any(|&b| b != PATTERN))
        }),
        Ok(true),
    );
    c.expect(
        "a length of 0 is nothing, and over 256 is refused",
        (
            call_random(p, DATA, 0),
            call_random(p, DATA, syscall::MAX_RANDOM + 1),
        ),
        (Ok(0), Err(AxiomError::InvalidArgument)),
    );
    // The partly mapped buffer: 8 mapped bytes, then the unmapped page.
    let partial = UNMAPPED - 8;
    mark(p, partial, 8);
    c.expect(
        "unmapped, read-only, kernel, and partly mapped buffers are refused, with nothing written",
        (
            [
                call_random(p, user::WINDOW_START, 8),
                call_random(p, usermode::CODE_BASE, 8),
                call_random(p, KERNEL_ADDRESS, 8),
                call_random(p, partial, 16),
            ],
            untouched(p, partial, 8),
        ),
        ([Err(AxiomError::InvalidArgument); 4], true),
    );
    mark(p, DATA, 16);
    entropy::fail_next(entropy::RETRIES);
    c.expect(
        "a source with nothing ready for 10 attempts is Busy, with nothing written",
        (call_random(p, DATA, 16), untouched(p, DATA, 16)),
        (Err(AxiomError::Busy), true),
    );
    entropy::fail_next(entropy::RETRIES - 1);
    c.expect(
        "9 failed attempts are retried, and the 10th fills the buffer",
        (call_random(p, DATA, 8), untouched(p, DATA, 8)),
        (Ok(8), false),
    );
    entropy::fail_next(0);
}

fn no_random(c: &mut Checks, p: &mut Proxy) {
    mark(p, DATA, 256);
    c.expect(
        "without RDRAND, random is Unavailable for every length, with nothing written",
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
fn seed(c: &mut Checks, present: bool) {
    use net_protocol::{SEED, SeedReply, SeedSource, VERSION};
    c.expect(
        "the network service starts",
        services::start(Service::Network).map_err(|_| ()),
        Ok(true),
    );
    let entry = services::connect(Service::Network).expect("connect endpoint");
    let (mut net, handles) = Proxy::new(&[(entry, abi::Rights::WRITE)]);
    let channel = connected(&mut net, handles[0]).expect("connect");
    let reply = ask(&mut net, channel, &[VERSION, SEED]).expect("seed");
    let want = if present {
        SeedSource::Entropy
    } else {
        SeedSource::Predictable
    };
    c.expect(
        "the network service reports where its identifiers come from",
        SeedReply::decode(&reply).map(|reply| reply.source),
        Some(want),
    );
    net.close(channel).expect("close");
    drop(net);
    services::stop(Service::Network).expect("stop");
}
