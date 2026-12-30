//! Four threads that divide with rounding modes of their own, in SSE and in x87,
//! and Rust code that calculates beside them.
//!
//! Rust code expects round to nearest, so no Rust code may run while a thread has
//! another mode. [`with_modes`] is assembly for this reason. It sets the modes,
//! gives up the CPU with them, divides, and puts the modes back before it returns.
//! The Rust code of a thread runs while the others are in there. If a switch did
//! not load its own modes for it, it would round as another thread does.

use alloc::vec::Vec;
use core::arch::naked_asm;
use core::hint::black_box;
use core::sync::atomic::{AtomicU64, Ordering};

use user_runtime::abi::syscall;
use user_runtime::{thread, yield_now};

use crate::jobs::{Outcome, expect, step};

/// How often the threads compute. Before each time, all four wait for the
/// others in their own modes, so each of them is switched out and in again.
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

/// The x87 control word and `MXCSR`.
#[repr(C)]
struct Modes {
    x87: u32,
    sse: u32,
}

/// What [`with_modes`] needs beside the modes.
#[repr(C)]
struct Round<'a> {
    operands: &'a [u32; 3],
    /// Counts how often a thread has set its modes.
    arrived: &'a AtomicU64,
    /// The count to wait for before the division.
    wanted: u64,
}

/// Sets the modes, gives up turns until enough threads have done the same, calls
/// [`divide`], and restores the modes of the caller.
#[unsafe(naked)]
extern "C" fn with_modes(modes: &Modes, round: &Round<'_>, results: &mut [u32; 4]) {
    naked_asm!(
        "push rbx",
        "sub rsp, 16",
        "fnstcw word ptr [rsp]",
        "stmxcsr dword ptr [rsp + 4]",
        "fldcw word ptr [rdi]",
        "ldmxcsr dword ptr [rdi + 4]",
        // The call below writes to rax and rdx only.
        "mov rbx, rdx",
        "mov rcx, qword ptr [rsi + 8]",
        "lock inc qword ptr [rcx]",
        "2:",
        "mov rdx, qword ptr [rcx]",
        "cmp rdx, qword ptr [rsi + 16]",
        "jae 3f",
        "mov eax, {yield_call}",
        "int 0x80",
        "jmp 2b",
        "3:",
        "mov rdi, qword ptr [rsi]",
        "mov rsi, rbx",
        "call {divide}",
        "fldcw word ptr [rsp]",
        "ldmxcsr dword ptr [rsp + 4]",
        "add rsp, 16",
        "pop rbx",
        "ret",
        yield_call = const syscall::YIELD,
        divide = sym divide,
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

/// The results in the modes of the caller.
fn quotients() -> [u32; 4] {
    let mut results = [0; 4];
    divide(&OPERANDS, &mut results);
    results
}

/// 1/3 and -1/3 as Rust computes them, with a switch before each division. No
/// other mode gives both of them the values of round to nearest.
fn rust_thirds() -> [u32; 2] {
    [1.0f32, -1.0].map(|dividend| {
        let dividend = black_box(dividend);
        yield_now();
        (dividend / black_box(3.0)).to_bits()
    })
}

pub(crate) fn four_modes() -> Outcome {
    static ARRIVED: AtomicU64 = AtomicU64::new(0);
    const NEAREST: [u32; 2] = THIRDS[0];

    let mut threads = Vec::new();
    for (mode, [plus, minus]) in (0..).zip(THIRDS) {
        let started = thread::spawn(move || {
            let [nearest, minus_nearest] = NEAREST;
            let at_start = quotients() == [nearest, minus_nearest, nearest, minus_nearest];
            let modes = Modes {
                x87: 0x037F | mode << 10,
                sse: 0x1F80 | mode << 13,
            };

            let mut wrong = 0;
            let mut wrong_in_rust = 0;
            for round in 1..=ROUNDS {
                wrong_in_rust += u64::from(rust_thirds() != NEAREST);

                let round = Round {
                    operands: &OPERANDS,
                    arrived: &ARRIVED,
                    wanted: 4 * round,
                };
                let mut results = [0; 4];
                with_modes(&modes, &round, &mut results);
                wrong += u64::from(results != [plus, minus, plus, minus]);
            }
            (at_start, wrong, wrong_in_rust)
        });
        threads.push(step("spawn", started)?);
    }

    for (mode, thread) in threads.into_iter().enumerate() {
        let (at_start, wrong, wrong_in_rust) = step("join", thread.join())?;
        expect("a thread starts with round to nearest", at_start, true)?;
        let name = "the mode, its wrong rounds, and those in Rust";
        expect(name, (mode, wrong, wrong_in_rust), (mode, 0, 0))?;
    }
    expect("all rounds", ARRIVED.load(Ordering::SeqCst), 4 * ROUNDS)
}
