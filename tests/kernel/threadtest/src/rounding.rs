//! Four threads that divide with rounding modes of their own, in SSE and in x87.
//!
//! The arithmetic is assembly, because the compiler keeps programs for this
//! target away from the vector registers. The functions follow the C calling
//! convention, in which a caller expects nothing in those registers.

use alloc::vec::Vec;
use core::arch::naked_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use user_runtime::thread;

use crate::jobs::{Outcome, expect, step, wait_until};

/// How often the threads compute. Before each time, all four wait for the
/// others, so each of them is switched out and in again.
const ROUNDS: u64 = 50;

/// 1, -1, and 3 in single precision.
static OPERANDS: [u32; 3] = [0x3F80_0000, 0xBF80_0000, 0x4040_0000];

/// The neighbors of 1/3 in single precision, and the sign bit.
const BELOW: u32 = 0x3EAA_AAAA;
const ABOVE: u32 = 0x3EAA_AAAB;
const MINUS: u32 = 1 << 31;

/// 1/3 and -1/3 as each mode rounds them, in the order of the two bits that
/// select it: to nearest, down, up, and to zero.
const THIRDS: [[u32; 2]; 4] = [
    [ABOVE, ABOVE | MINUS],
    [BELOW, ABOVE | MINUS],
    [ABOVE, BELOW | MINUS],
    [BELOW, BELOW | MINUS],
];

/// Sets the x87 control word and `MXCSR`.
#[unsafe(naked)]
extern "C" fn set_control(control: u32, mxcsr: u32) {
    naked_asm!(
        "sub rsp, 8",
        "mov dword ptr [rsp], edi",
        "fldcw word ptr [rsp]",
        "mov dword ptr [rsp], esi",
        "ldmxcsr dword ptr [rsp]",
        "add rsp, 8",
        "ret"
    )
}

/// Divides the first two operands by the third, in SSE and then in x87.
#[unsafe(naked)]
extern "C" fn divide(operands: &[u32; 3], results: &mut [u32; 4]) {
    naked_asm!(
        "movss xmm0, dword ptr [rdi]",
        "divss xmm0, dword ptr [rdi + 8]",
        "movss dword ptr [rsi], xmm0",
        "movss xmm0, dword ptr [rdi + 4]",
        "divss xmm0, dword ptr [rdi + 8]",
        "movss dword ptr [rsi + 4], xmm0",
        "fld dword ptr [rdi]",
        "fdiv dword ptr [rdi + 8]",
        "fstp dword ptr [rsi + 8]",
        "fld dword ptr [rdi + 4]",
        "fdiv dword ptr [rdi + 8]",
        "fstp dword ptr [rsi + 12]",
        "ret"
    )
}

/// The results of one round.
fn quotients() -> [u32; 4] {
    let mut results = [0; 4];
    divide(&OPERANDS, &mut results);
    results
}

pub(crate) fn four_modes() -> Outcome {
    static ARRIVED: AtomicU64 = AtomicU64::new(0);

    let mut threads = Vec::new();
    for (mode, [plus, minus]) in (0..).zip(THIRDS) {
        let started = thread::spawn(move || {
            let [[nearest, minus_nearest], ..] = THIRDS;
            let at_start = quotients() == [nearest, minus_nearest, nearest, minus_nearest];
            set_control(0x037F | mode << 10, 0x1F80 | mode << 13);

            let mut wrong = 0;
            for round in 1..=ROUNDS {
                ARRIVED.fetch_add(1, Ordering::SeqCst);
                wait_until(|| ARRIVED.load(Ordering::SeqCst) >= 4 * round);
                if quotients() != [plus, minus, plus, minus] {
                    wrong += 1;
                }
            }
            (at_start, wrong)
        });
        threads.push(step("spawn", started)?);
    }

    for (mode, thread) in threads.into_iter().enumerate() {
        let (at_start, wrong) = step("join", thread.join())?;
        expect("a thread starts with round to nearest", at_start, true)?;
        expect("wrong rounds", (mode, wrong), (mode, 0))?;
    }
    Ok(())
}
