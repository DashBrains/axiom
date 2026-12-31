// SPDX-License-Identifier: MPL-2.0
//! Checks the actual x86-64 FS base restored after ARCH_SET_FS.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the freestanding probe enters Linux syscalls directly"
)]

use core::arch::{asm, naked_asm};
use core::panic::PanicInfo;

static WORD: u64 = 0xaec1_2178_8ecd_337a;

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!("call {main}", main = sym main);
}

extern "C" fn main() -> ! {
    let result: u64;
    // SAFETY: this single-thread fixture sets FS to the address of a static
    // word and has no TLS. The syscall preserves the stack.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") 158_u64 => result,
            in("rdi") 0x1002_u64,
            in("rsi") &WORD,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    if result != 0 {
        exit(1);
    }
    let actual: u64;
    // SAFETY: the guest expects the readable static word at FS:0. An
    // incorrect base causes this probe to fault or report a mismatch.
    unsafe { asm!("mov {}, fs:[0]", out(reg) actual, options(nostack, readonly)) };
    exit(if actual == WORD { 37 } else { 2 });
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    exit(3)
}

fn exit(code: u64) -> ! {
    // SAFETY: Linux exit_group terminates the fixture and does not return.
    unsafe { asm!("syscall", in("rax") 231_u64, in("rdi") code, options(noreturn, nostack)) }
}
