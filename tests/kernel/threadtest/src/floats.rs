//! Rust float code that keeps its values in registers while the timer switches to
//! another program with the same code and other values.

use core::arch::naked_asm;
use core::hint::black_box;

use user_runtime::Deadline;
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::{AxiomError, Handle};

use crate::jobs::{Outcome, expect, step};

/// Sums that are live at the same time. Two fit into each of the 16 registers.
const SUMS: u32 = 24;
/// Additions to each sum between two comparisons. The sums stay far below 2^53,
/// so all of them are exact.
const ADDITIONS: u32 = 10_000;

/// Computes until the next message arrives, also after a mistake, because the kernel
/// test counts switches until then. `seed` makes the values differ from those of
/// another program.
pub(crate) fn until_message(seed: u32, channel: Handle) -> Outcome {
    let mut outcome = Ok(());
    loop {
        let sums = expect("wrong sums", wrong_sums(seed), 0);
        let red_zone = expect("changed words in the red zone", red_zone(seed.into()), 0);
        outcome = outcome.and(sums).and(red_zone);

        match user_runtime::object_wait(channel, Conditions::READABLE, Deadline::PASSED) {
            Ok(_) => break,
            Err(AxiomError::TimedOut) => {}
            Err(error) => step("wait", Err(error))?,
        }
    }

    step(
        "receive",
        user_runtime::receive(channel, &mut [0; 64], &mut []),
    )?;
    outcome
}

/// Adds up a different number in each sum, and returns how many differ from the
/// products that integers give.
fn wrong_sums(seed: u32) -> usize {
    let steps: [u32; SUMS as usize] = core::array::from_fn(|index| {
        let index = u32::try_from(index).unwrap_or(0);
        seed * SUMS + index + 1
    });
    let addends = black_box(steps).map(f64::from);

    let mut sums = [0.0; SUMS as usize];
    for _ in 0..black_box(ADDITIONS) {
        for (sum, addend) in sums.iter_mut().zip(addends) {
            *sum += addend;
        }
    }

    let wanted = steps.map(|step| f64::from(step * ADDITIONS).to_bits());
    let pairs = sums.map(f64::to_bits).into_iter().zip(wanted);
    pairs.filter(|(sum, wanted)| sum != wanted).count()
}

/// Fills the 128 bytes below the stack pointer, which a function may use without
/// moving it, waits in a loop, and returns how many of the 16 words changed.
#[unsafe(naked)]
extern "C" fn red_zone(seed: u64) -> u64 {
    naked_asm!(
        "mov rcx, -16",
        "2:",
        "lea rdx, [rdi + rcx]",
        "mov qword ptr [rsp + 8 * rcx], rdx",
        "inc rcx",
        "jnz 2b",
        "mov ecx, 20000",
        "3:",
        "dec ecx",
        "jnz 3b",
        "xor eax, eax",
        "mov rcx, -16",
        "4:",
        "lea rdx, [rdi + rcx]",
        "cmp rdx, qword ptr [rsp + 8 * rcx]",
        "je 5f",
        "inc rax",
        "5:",
        "inc rcx",
        "jnz 4b",
        "ret"
    )
}
