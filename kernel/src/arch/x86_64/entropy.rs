//! RDRAND, the CPU's random-number instruction: whether the CPU has it, and
//! one attempt at a 64-bit value. Retries and their bound are
//! `devices::entropy`'s.

use core::arch::asm;
use core::arch::x86_64::__cpuid;

/// Attempts per 64-bit value from Intel's RDRAND guidance.
pub(crate) const ATTEMPTS_PER_WORD: u32 = 10;
pub(crate) const SOURCE_NAME: &str = "RDRAND";
pub(crate) const MISSING_SOURCE_NAME: &str = "no RDRAND";

/// CPUID leaf 1, ECX bit 30: RDRAND is available.
const CPUID_RDRAND: u32 = 1 << 30;

/// Whether the CPU implements RDRAND.
pub(crate) fn present() -> bool {
    __cpuid(1).ecx & CPUID_RDRAND != 0
}

/// One RDRAND: a random value, or `None` if the CPU had none ready (the
/// carry flag clear). Call only when [`present`] is true: without RDRAND
/// the instruction raises #UD.
pub(crate) fn attempt() -> Option<u64> {
    let value: u64;
    let ready: u8;
    // SAFETY: the caller checked `present`, so the instruction exists. It
    // writes only the two named registers and the flags (not preserved),
    // and touches no memory or stack.
    unsafe {
        asm!(
            "rdrand {value}",
            "setc {ready}",
            value = out(reg) value,
            ready = out(reg_byte) ready,
            options(nomem, nostack),
        );
    }
    (ready != 0).then_some(value)
}
