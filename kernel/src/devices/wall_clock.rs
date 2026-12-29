//! The wall clock: the platform real-time clock, read once at boot, plus the
//! timer ticks since. `time` reports it.
//!
//! The clock is whatever the machine (under QEMU, the host) set. There is
//! no NTP, and ticks follow emulated time under TCG, so it drifts.

use core::sync::atomic::{AtomicU64, Ordering};

use abi::time::Civil;

use crate::arch;
use crate::scheduler::clock;

/// No valid reading.
const NONE: u64 = u64::MAX;

/// Seconds since the Unix epoch at the boot reading, and the tick it was
/// taken at.
static BOOT_SECONDS: AtomicU64 = AtomicU64::new(NONE);
static BOOT_TICKS: AtomicU64 = AtomicU64::new(0);

/// Names the clock in the boot log.
pub(crate) const SOURCE_NAME: &str = "CMOS";

/// Reads the clock and keeps the reading. Runs once at boot, after the
/// timer starts.
pub(crate) fn init() -> Result<Civil, cmos_rtc::Error> {
    let (civil, seconds) = sample()?;

    BOOT_TICKS.store(clock::ticks(), Ordering::Relaxed);
    BOOT_SECONDS.store(seconds, Ordering::Release);

    Ok(civil)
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

/// UTC seconds since the Unix epoch, or `None` without a valid reading.
pub(crate) fn now() -> Option<u64> {
    #[cfg(feature = "qemu-test")]
    if HIDDEN.load(Ordering::Acquire) {
        return None;
    }

    let seconds = BOOT_SECONDS.load(Ordering::Acquire);
    if seconds == NONE {
        return None;
    }

    let elapsed = clock::ticks().saturating_sub(BOOT_TICKS.load(Ordering::Relaxed));
    Some(seconds.saturating_add(elapsed / u64::from(arch::TICK_HZ)))
}
