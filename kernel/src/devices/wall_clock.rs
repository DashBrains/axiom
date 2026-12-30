//! The wall clock: the monotonic clock plus one offset (ADR 0061). The offset
//! comes from the platform real-time clock, read once at boot. `time` and
//! `clock_read` report it.
//!
//! The clock is whatever the machine (under QEMU, the host) set. There is
//! no NTP, and ticks follow emulated time under TCG, so it drifts.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use abi::clock::{MAX_UTC_OFFSET, utc_offset, whole_seconds};
use abi::time::Civil;

use crate::arch;
use crate::scheduler::clock;

/// No date. No offset has this value.
const NONE: u64 = u64::MAX;
const _: () = assert!(NONE > MAX_UTC_OFFSET);

/// What the wall clock is ahead of the monotonic clock, in nanoseconds. It is
/// set once, before the first program runs.
static OFFSET: AtomicU64 = AtomicU64::new(NONE);

/// Names the clock in the boot log.
pub(crate) const SOURCE_NAME: &str = "CMOS";

/// Why the kernel has no date after boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Error {
    /// The real-time clock gave no valid date.
    Reading(cmos_rtc::Error),
    /// The offset for the date is outside its range.
    OutOfRange,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reading(error) => error.fmt(f),
            Self::OutOfRange => f.write_str("the date is before the boot or after April 2262"),
        }
    }
}

impl core::error::Error for Error {}

/// Reads the clock and keeps the offset. Runs once at boot, after the timer
/// starts.
pub(crate) fn init() -> Result<Civil, Error> {
    let (civil, seconds) = sample().map_err(Error::Reading)?;
    keep(seconds, clock::nanos())?;

    Ok(civil)
}

/// Keeps the offset of a date that was read when the monotonic clock was at
/// `monotonic`. Without one in range, there is no date.
pub(crate) fn keep(seconds: u64, monotonic: u64) -> Result<(), Error> {
    let offset = utc_offset(seconds, monotonic);
    OFFSET.store(offset.unwrap_or(NONE), Ordering::Relaxed);

    offset.map(|_| ()).ok_or(Error::OutOfRange)
}

/// Takes a fresh sample on the boot or clock test thread.
pub(crate) fn sample() -> Result<(Civil, u64), cmos_rtc::Error> {
    let reading = cmos_rtc::read_settled(arch::cmos::read)?;
    cmos_rtc::decode(&reading)
}

/// Test kernels only: while set, the clock reads as invalid (QEMU's RTC
/// always holds a valid date, so this is how a case shows what happens
/// without one).
#[cfg(feature = "qemu-test")]
pub(crate) static HIDDEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// UTC nanoseconds since the Unix epoch, or `None` without a date.
pub(crate) fn nanos() -> Option<u64> {
    #[cfg(feature = "qemu-test")]
    if HIDDEN.load(Ordering::Acquire) {
        return None;
    }

    match OFFSET.load(Ordering::Relaxed) {
        NONE => None,
        offset => Some(offset.saturating_add(clock::nanos())),
    }
}

/// UTC seconds since the Unix epoch, or `None` without a date.
pub(crate) fn now() -> Option<u64> {
    nanos().map(whole_seconds)
}
