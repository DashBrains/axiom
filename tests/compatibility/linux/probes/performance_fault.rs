//! First write to a private anonymous base page on Linux.

use core::fmt;
use core::ptr::with_exposed_provenance;

use super::probe::{Clock, Serial, fault, fault::TARGET as ADDRESS, memory::PAGE, record};
use super::{drain, linux, mut_ptr, words::thread_usage};

const MMAP: usize = 9;
const MUNMAP: usize = 11;
const MINCORE: usize = 27;
const MADVISE: usize = 28;
const READ_WRITE: usize = 3;
const PRIVATE_ANONYMOUS_FIXED: usize = 0x100022;
const DONTNEED: usize = 4;

pub(super) fn run(
    output: &mut Serial<'_, impl FnMut(&[u8]) -> fmt::Result>,
    clock: &Clock,
    samples: &mut [u64],
) -> fmt::Result {
    assert_eq!(
        linux(
            MMAP,
            [
                ADDRESS,
                PAGE,
                READ_WRITE,
                PRIVATE_ANONYMOUS_FIXED,
                usize::MAX,
                0
            ],
        ),
        ADDRESS.cast_signed(),
        "reserve anonymous target"
    );
    let mut faults = 0;
    let mut sample = |index| {
        assert_eq!(resident(), 0, "anonymous fault page already resident");
        let value = u64::try_from(index + 1).expect("store value");
        let before = fault_counts();
        // SAFETY: the target names the writable anonymous VMA created above.
        let ticks = unsafe { fault::store(clock, value) };
        let after = fault_counts();
        let delta = (after.0 - before.0, after.1 - before.1);
        assert_eq!(delta, (1, 0), "expected one minor write fault");
        faults += delta.0.unsigned_abs();
        assert_eq!(resident(), 1, "fault did not populate target");
        // SAFETY: this process owns the now present, writable 4 KiB page.
        let stored = unsafe { with_exposed_provenance::<u64>(ADDRESS).read_volatile() };
        assert_eq!(stored, value, "resumed anonymous store");
        assert_eq!(linux(MADVISE, [ADDRESS, PAGE, DONTNEED, 0, 0, 0]), 0);
        ticks
    };

    output.case_start(fault::NAME)?;
    drain();
    record(fault::WARM_UP, samples, &mut sample);
    sample(fault::ROUNDS - 1);
    assert_eq!(resident(), 0, "anonymous fault page survived reset");
    assert_eq!(linux(MUNMAP, [ADDRESS, PAGE, 0, 0, 0, 0]), 0);
    let mut byte = 0u8;
    assert_eq!(
        linux(MINCORE, [ADDRESS, PAGE, mut_ptr(&mut byte), 0, 0, 0]),
        -12
    );
    fault::finish(output, samples, faults)
}

fn resident() -> u8 {
    let mut byte = 0u8;
    assert_eq!(
        linux(MINCORE, [ADDRESS, PAGE, mut_ptr(&mut byte), 0, 0, 0]),
        0
    );
    byte & 1
}

fn fault_counts() -> (i64, i64) {
    let [_, _, _, _, _, _, _, _, minor, major, ..] = thread_usage();
    (minor, major)
}
