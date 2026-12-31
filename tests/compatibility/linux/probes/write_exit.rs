// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![no_main]
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]
#![expect(
    unsafe_code,
    reason = "the probe defines its entry and invokes Linux syscalls"
)]

use core::arch::{asm, naked_asm};
use core::panic::PanicInfo;

const LINE: &[u8] = b"axiom probe\n";

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    // Linux enters with a 16-byte aligned stack. CALL sets up Rust's C ABI.
    naked_asm!("call {main}", main = sym main);
}

extern "C" fn main() -> ! {
    let bad = write(0x3000_0000, 1);
    if bad.cast_signed() != -14 {
        exit(110);
    }

    let written = write(LINE.as_ptr() as usize, LINE.len());
    let status = if written == LINE.len() { 37 } else { 111 };
    exit(status)
}

fn write(address: usize, length: usize) -> usize {
    let written: usize;

    // SAFETY: the syscall validates the raw guest address without Rust dereferencing it.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") 1_usize => written,
            in("rdi") 1_usize,
            in("rsi") address,
            in("rdx") length,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, readonly),
        );
    }

    written
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    exit(111)
}

fn exit(status: usize) -> ! {
    // SAFETY: x86-64 Linux syscall 231 terminates the process.
    unsafe {
        asm!(
            "syscall",
            in("rax") 231_usize,
            in("rdi") status,
            options(noreturn, nostack),
        );
    }
}
