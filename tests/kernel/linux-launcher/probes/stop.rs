//! A guest for the native stop-order and forwarding-count cases.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "enters Linux syscalls directly")]

use core::arch::naked_asm;
use core::panic::PanicInfo;

// The launcher supplies argv[1] only for the call-free spinner.
#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!(
        "cmp qword ptr [rsp], 2",
        "je 3f",
        "mov eax, 102",
        "syscall",
        "test eax, eax",
        "jne 4f",
        "mov eax, 102",
        "syscall",
        "test eax, eax",
        "jne 4f",
        "mov edi, 37",
        "jmp 5f",
        "3:",
        "pause",
        "jmp 3b",
        "4:",
        "mov edi, 38",
        "5:",
        "mov eax, 231",
        "syscall",
        "ud2",
    );
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    // SAFETY: Linux exit_group terminates this probe.
    unsafe { core::arch::asm!("syscall", in("rax") 231_u64, in("rdi") 39_u64, options(noreturn)) }
}
