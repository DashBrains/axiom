//! The entropy source: RDRAND, when the CPU has it. `random` reports it.
//!
//! Bytes pass through as the CPU gives them: there is no pool, no mixing,
//! and no fallback. A CPU without RDRAND has no source (`Unavailable`),
//! and one that has no value ready after [`RETRIES`] attempts fails the
//! request (`Busy`).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch;

/// Attempts per 64-bit value: Intel's guidance for RDRAND.
pub(crate) const RETRIES: u32 = 10;

static PRESENT: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntropyError {
    /// No source on this machine.
    Unavailable,
    /// The source had nothing ready for [`RETRIES`] attempts.
    Failed,
}

/// Looks for the source; returns whether there is one. Runs once at boot.
pub(crate) fn init() -> bool {
    let present = arch::rdrand::present();
    PRESENT.store(present, Ordering::Release);
    present
}

pub(crate) fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Fills `buffer` from the source. On failure its contents are
/// unspecified, so callers copy it out only on success.
pub(crate) fn fill(buffer: &mut [u8]) -> Result<(), EntropyError> {
    if !present() {
        return Err(EntropyError::Unavailable);
    }
    for chunk in buffer.chunks_mut(8) {
        let bytes = value()?.to_le_bytes();
        for (target, source) in chunk.iter_mut().zip(bytes) {
            *target = source;
        }
    }
    Ok(())
}

/// One value, within the retry bound.
fn value() -> Result<u64, EntropyError> {
    for _ in 0..RETRIES {
        if injected_failure() {
            continue;
        }
        if let Some(value) = arch::rdrand::attempt() {
            return Ok(value);
        }
    }
    Err(EntropyError::Failed)
}

#[cfg(feature = "qemu-test")]
static FAIL_NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Test kernels only: the next `attempts` attempts fail as if the CPU had
/// no value ready.
#[cfg(feature = "qemu-test")]
pub(crate) fn fail_next(attempts: u32) {
    FAIL_NEXT.store(attempts, Ordering::Release);
}

#[cfg(feature = "qemu-test")]
fn injected_failure() -> bool {
    FAIL_NEXT
        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .is_ok()
}

#[cfg(not(feature = "qemu-test"))]
fn injected_failure() -> bool {
    false
}
