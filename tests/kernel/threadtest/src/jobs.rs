//! What the programs of this package share: the loop that takes jobs from the
//! kernel test, and the helpers of the jobs.
//!
//! Slot 1 is one end of a channel. Each message names a job, and the reply is
//! `ok` or what went wrong. The program exits with 0 when the other end closes.

use alloc::format;
use alloc::string::String;
use core::arch::asm;
use core::fmt;

use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Start, yield_now};

pub(crate) type Outcome = Result<(), String>;

/// Takes jobs until the other end closes, and gives each to `job`.
pub(crate) fn serve(start: &Start, mut job: impl FnMut(&[u8], Handle) -> Outcome) -> u64 {
    let Some(channel) = start.handle(1) else {
        return 2;
    };

    let mut buffer = [0u8; 64];
    loop {
        let length = match user_runtime::receive(channel, &mut buffer, &mut []) {
            Ok((length, _)) => length,
            Err(AxiomError::PeerClosed) => return 0,
            Err(_) => return 3,
        };

        let outcome = job(buffer.get(..length).unwrap_or(&[]), channel);
        let reply = outcome.err().unwrap_or_else(|| String::from("ok"));
        if user_runtime::send(channel, reply.as_bytes(), &[]).is_err() {
            return 4;
        }
    }
}

/// Makes a failed call the reply, with the step it failed in.
pub(crate) fn step<T>(name: &str, result: Result<T, AxiomError>) -> Result<T, String> {
    result.map_err(|error| format!("{name}: {error:?}"))
}

pub(crate) fn expect<T: PartialEq + fmt::Debug>(name: &str, found: T, wanted: T) -> Outcome {
    if found == wanted {
        return Ok(());
    }
    Err(format!("{name}: {found:?} instead of {wanted:?}"))
}

/// Gives up turns until `is_done` holds.
pub(crate) fn wait_until(is_done: impl Fn() -> bool) {
    while !is_done() {
        yield_now();
    }
}

/// The word `index` at the thread pointer.
pub(crate) fn word_at_pointer(index: usize) -> u64 {
    let word;
    // SAFETY: the runtime gave this thread a pointer with eight words behind it.
    unsafe {
        asm!("mov {}, fs:[8 * {}]", out(reg) word, in(reg) index, options(nostack, readonly, preserves_flags));
    }
    word
}

/// The thread pointer, which the first word there repeats. The second one is 0,
/// and so are the 48 bytes for the runtime.
pub(crate) fn check_pointer(align: u64) -> Outcome {
    let pointer = word_at_pointer(0);
    expect("the alignment of the thread pointer", pointer % align, 0)?;
    let at_pointer = core::ptr::with_exposed_provenance(usize::try_from(pointer).unwrap_or(0));
    // SAFETY: the word at the pointer is mapped, or the program faults and the
    // test fails.
    let found: u64 = unsafe { core::ptr::read_volatile(at_pointer) };
    expect("the word at the thread pointer", found, pointer)?;
    let rest: u64 = (1..8).map(word_at_pointer).fold(0, |all, word| all | word);
    expect("the other words at the thread pointer", rest, 0)
}
