//! `start-report`: writes what it found at its start into the file of its first grant.
//!
//! Its entry point is its own. It keeps every register as the kernel set it, and then
//! goes on in the entry point of the runtime. So the report has the registers, the
//! start record as it lies in memory, and what the runtime made of it. The report is a
//! row of little-endian numbers:
//!
//! - 8 bytes each: `rax`, `rbx`, `rcx`, `rdx`, `rsi`, `rdi`, `rbp`, `r8` to `r15`,
//!   `rsp`, the flags, and `rsp` once more, read through `fs`;
//! - 4 bytes each: the x87 control word, `MXCSR`, and how many of the vector and x87
//!   registers are not 0;
//! - for each of the four places of a grant 4 bytes each: the handle that the runtime
//!   gives for it, its kind, and its rights, all 0 without a grant;
//! - 1 in 4 bytes if the runtime gives the argument as text, and 0 if not;
//! - the length of the argument bytes in 4 bytes, and the bytes;
//! - the start record.
//!
//! Without a grant it has no file. Then its exit status is the address of the record, if
//! every register is as it should be.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the entry point stores the registers, and the report reads the start record"
)]

extern crate alloc;

use alloc::vec::Vec;
use core::arch::naked_asm;
use core::ptr;
use core::slice;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use user_runtime::abi::AxiomError;
use user_runtime::abi::process::MAX_GRANTS;
use user_runtime::abi::start::{self, HEADER_SIZE};
use user_runtime::{Start, handle_info, write_all};

user_runtime::main!(run);

const EXIT_OK: u64 = 42;
/// Exit status without a start record, or without a first grant if a register is wrong.
const EXIT_USAGE: u64 = 2;
/// Exit status when a call fails: `EXIT_FAILED + error code`.
const EXIT_FAILED: u64 = 100;

/// The words of the report that the entry point stores.
const WORDS: usize = 18;
/// Where these are among them.
const RSI: usize = 4;
const RSP: usize = 15;
const FLAGS: usize = 16;
const THROUGH_FS: usize = 17;
/// Interrupts on, and the bit that is always set.
const INITIAL_FLAGS: u64 = 0x202;

static REGISTERS: [AtomicU64; WORDS] = [const { AtomicU64::new(0) }; WORDS];
static VECTOR: VectorState = VectorState([const { AtomicU32::new(0) }; 128]);

/// What `fxsave64` writes.
#[repr(C, align(16))]
struct VectorState([AtomicU32; 128]);

/// The entry point of this program, which `build.rs` names to the linker.
///
/// # Safety
///
/// Only the kernel enters it, once, as the runtime's `_start`.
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
        "fxsave64 [rip + {vector}]",
        // The thread pointer is 0 if both ways lead to the same word.
        "lea rax, [rip + {registers} + 120]",
        "mov rax, fs:[rax]",
        "mov [rip + {registers} + 136], rax",
        "mov rax, [rip + {registers} + 0]",
        "jmp _start",
        registers = sym REGISTERS,
        vector = sym VECTOR,
    )
}

fn run(start: &Start) -> u64 {
    let Some(record) = start_record() else {
        return EXIT_USAGE;
    };
    let Some(file) = start.handle(0) else {
        return without_file(record.as_ptr().addr() as u64);
    };

    let written = grants(start).and_then(|grants| {
        let mut report = Vec::new();
        for register in &REGISTERS {
            report.extend_from_slice(&register.load(Ordering::Relaxed).to_le_bytes());
        }
        for word in vector_state().iter().chain(grants.as_flattened()) {
            report.extend_from_slice(&word.to_le_bytes());
        }
        report.extend_from_slice(&u32::from(start.args().is_some()).to_le_bytes());
        let args = start.arg_bytes();
        report.extend_from_slice(&word(args.len()).to_le_bytes());
        report.extend_from_slice(args);
        report.extend_from_slice(record);
        write_all(file, &report)
    });
    match written {
        Ok(()) => EXIT_OK,
        Err(error) => EXIT_FAILED + u64::from(error.code()),
    }
}

/// The exit status for a record at `address` when no file was granted.
fn without_file(address: u64) -> u64 {
    let is_right = REGISTERS.iter().enumerate().all(|(place, register)| {
        let wanted = match place {
            RSI | RSP | THROUGH_FS => address,
            FLAGS => INITIAL_FLAGS,
            _ => 0,
        };
        register.load(Ordering::Relaxed) == wanted
    });
    if is_right { address } else { EXIT_USAGE }
}

fn word(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// The x87 control word, `MXCSR`, and how many words of the registers are not 0.
fn vector_state() -> [u32; 3] {
    let VectorState(words) = &VECTOR;
    let at = |place: usize| {
        words
            .get(place)
            .map_or(0, |word| word.load(Ordering::Relaxed))
    };
    // The x87 registers follow 32 bytes of state, and `xmm0` to `xmm15` them.
    let used = (8..104).filter(|&place| at(place) != 0).count();

    [at(0) & 0xffff, at(6), word(used)]
}

/// Handle, kind, and rights for each place.
fn grants(start: &Start) -> Result<[[u32; 3]; MAX_GRANTS], AxiomError> {
    let mut found = [[0; 3]; MAX_GRANTS];
    for (place, found) in found.iter_mut().enumerate() {
        if let Some(handle) = start.handle(place) {
            let info = handle_info(handle)?;
            *found = [handle.to_raw(), info.raw_kind, info.raw_rights];
        }
    }
    Ok(found)
}

/// The bytes of the start record, whose address was in `rsi`.
fn start_record() -> Option<&'static [u8]> {
    let address = REGISTERS.get(RSI)?.load(Ordering::Relaxed);
    let pointer: *const u8 = ptr::with_exposed_provenance(usize::try_from(address).ok()?);
    // SAFETY: the runtime has read the record at this address, and did not refuse it.
    let header = unsafe { &*pointer.cast::<[u8; HEADER_SIZE]>() };
    let length = start::block_length(header).ok()?;

    // SAFETY: as above. Nobody writes to a start record.
    Some(unsafe { slice::from_raw_parts(pointer, length) })
}
