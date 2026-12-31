//! `start-1.0`: a program that writes what it found at its start into the file of its
//! first grant. It was built once from the sources of the tag `v0.7.0`, as `README.md`
//! says. This file is its source and is not built any more.
//!
//! Its entry point is its own. It keeps the general registers as the kernel set them, and
//! then goes on in the entry point of the runtime. The report is a row of little-endian
//! numbers of 8 bytes, and the argument bytes:
//!
//! - `rax`, `rbx`, `rcx`, `rdx`, `rsi`, `rdi`, `rbp`, `r8` to `r15`, `rsp`, the flags, and
//!   `rsp` once more, read through `fs`;
//! - the handles that the runtime gives for the four slots, 0 for an empty one;
//! - the argument bytes that the runtime gives.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "the entry point stores the registers")]

use core::arch::naked_asm;
use core::sync::atomic::{AtomicU64, Ordering};

use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Start, write_all};

user_runtime::main!(run);

/// Exit status on success.
const EXIT_OK: u64 = 42;
/// Exit status when a call fails: `EXIT_FAILED + error code`.
const EXIT_FAILED: u64 = 100;
/// Exit status without a first grant.
const EXIT_USAGE: u64 = 2;

static REGISTERS: [AtomicU64; 18] = [const { AtomicU64::new(0) }; 18];

#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn report_start() -> ! {
    naked_asm!(
        "mov [rip + {registers} + 0], rax",
        "mov [rip + {registers} + 8], rbx",
        "mov [rip + {registers} + 16], rcx",
        "mov [rip + {registers} + 24], rdx",
        "mov [rip + {registers} + 32], rsi",
        "mov [rip + {registers} + 40], rdi",
        "mov [rip + {registers} + 48], rbp",
        "mov [rip + {registers} + 56], r8",
        "mov [rip + {registers} + 64], r9",
        "mov [rip + {registers} + 72], r10",
        "mov [rip + {registers} + 80], r11",
        "mov [rip + {registers} + 88], r12",
        "mov [rip + {registers} + 96], r13",
        "mov [rip + {registers} + 104], r14",
        "mov [rip + {registers} + 112], r15",
        "mov [rip + {registers} + 120], rsp",
        "pushfq",
        "pop [rip + {registers} + 128]",
        "lea rax, [rip + {registers} + 120]",
        "mov rax, fs:[rax]",
        "mov [rip + {registers} + 136], rax",
        "mov rax, [rip + {registers} + 0]",
        "jmp _start",
        registers = sym REGISTERS,
    )
}

fn run(start: &Start) -> u64 {
    let Some(file) = start.handle(0) else {
        return EXIT_USAGE;
    };
    match report(file, start) {
        Ok(()) => EXIT_OK,
        Err(error) => EXIT_FAILED + u64::from(error.code()),
    }
}

fn report(file: Handle, start: &Start) -> Result<(), AxiomError> {
    for register in &REGISTERS {
        write_all(file, &register.load(Ordering::Relaxed).to_le_bytes())?;
    }
    for slot in 0..4 {
        let handle = start
            .handle(slot)
            .map_or(0, |handle| u64::from(handle.to_raw()));
        write_all(file, &handle.to_le_bytes())?;
    }
    write_all(file, start.arg_bytes())
}
