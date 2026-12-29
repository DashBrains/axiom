//! The platform entropy source, when available. `random` reports it.
//!
//! Bytes pass through as the CPU gives them: there is no pool, no mixing,
//! and no fallback. A machine without a source returns `Unavailable`,
//! and one that exhausts its attempt budget returns `Busy`.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch;

static PRESENT: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntropyError {
    /// No source on this machine.
    Unavailable,
    /// The source had nothing ready within its attempt budget.
    Failed,
}

/// Looks for the source; returns whether there is one. Runs once at boot.
pub(crate) fn init() -> bool {
    let present = arch::entropy::present();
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
    for _ in 0..arch::entropy::ATTEMPTS_PER_WORD {
        if injected_failure() {
            continue;
        }
        if let Some(value) = arch::entropy::attempt() {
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
