//! Axiom's first ELF user program: prints a line through the `write` syscall
//! and exits with a known status.
//!
//! Entry convention (ADR 0010): the loader enters `_start` in ring 3 with a
//! WRITE-only console handle in `rdi` and a 16-byte-aligned stack.

#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;

use abi::syscall;

/// Exit status on success.
const EXIT_OK: u64 = 42;
/// Exit status when `write` fails: `EXIT_WRITE_FAILED + status`.
const EXIT_WRITE_FAILED: u64 = 100;

#[unsafe(no_mangle)]
pub extern "C" fn _start(console: u64) -> ! {
    let message = b"hello from user mode\n";
    let (status, _) = syscall3(
        syscall::WRITE,
        console,
        message.as_ptr() as u64,
        message.len() as u64,
    );
    if status == syscall::STATUS_OK {
        exit(EXIT_OK)
    }
    exit(EXIT_WRITE_FAILED + status)
}

/// Makes a syscall with three arguments; returns (status, value).
fn syscall3(number: u64, a0: u64, a1: u64, a2: u64) -> (u64, u64) {
    let status: u64;
    let value: u64;
    // SAFETY: `int 0x80` is the Axiom syscall gate. By the ABI in
    // `abi::syscall`, it reads rax/rdi/rsi/rdx, writes the status to rax and
    // the value to rdx, and preserves every other register.
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => status,
            in("rdi") a0,
            in("rsi") a1,
            inlateout("rdx") a2 => value,
            options(nostack),
        );
    }
    (status, value)
}

fn exit(code: u64) -> ! {
    syscall3(syscall::EXIT, code, 0, 0);
    // `exit` never returns; if it somehow did, fault rather than continue.
    // SAFETY: `ud2` raises #UD, which the kernel contains.
    unsafe { asm!("ud2", options(nomem, nostack, noreturn)) }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    exit(EXIT_WRITE_FAILED + 99)
}
