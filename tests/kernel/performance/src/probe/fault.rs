//! Identical faulting instructions and verification frames on both guests.

use core::fmt;

use super::{CaseResult, Clock, Counter, SAMPLES, Serial, Series, stamped};

pub(crate) const NAME: &str = "page-fault";
pub(crate) const TARGET: usize = 0x80_1a00_0000;
pub(crate) const WARM_UP: usize = 256;
pub(crate) const ROUNDS: usize = WARM_UP + SAMPLES + 1;
pub(crate) const VERIFIED: &str = "verified-faults";

/// # Safety
///
/// The target must be owned by the caller, with a writable page supplied by
/// the fault handler before the instruction resumes.
pub(crate) unsafe fn store(clock: &Clock, value: u64) -> u64 {
    // SAFETY: Clock checked RDTSCP. The caller exclusively owns the target
    // page and arranges for this unmapped store to resume with write access.
    let (before, after) = unsafe {
        stamped!(clock, ["mov qword ptr [{address}], {value}"],
            address = in(reg) TARGET, value = in(reg) value,
        )
    };
    before.elapsed(after, clock.cpu)
}

pub(crate) fn finish(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    samples: &[u64],
    faults: u64,
) -> fmt::Result {
    output.case_end(
        1,
        CaseResult {
            name: NAME,
            series: &[Series::new(0, samples)],
            counts: &[Counter {
                name: VERIFIED,
                cpu: 0,
                value: faults,
            }],
        },
    )
}
