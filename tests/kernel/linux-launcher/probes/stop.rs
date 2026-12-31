//! A guest for the native stop-order and forwarding-count cases.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "enters Linux syscalls directly")]

use core::arch::{asm, naked_asm};
use core::hint::black_box;
use core::panic::PanicInfo;

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn _start() -> ! {
    naked_asm!(
        "cmp qword ptr [rsp], 2",
        "je 3f",
        "cmp qword ptr [rsp], 3",
        "je 6f",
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
        "6:",
        "call {batch}",
        batch = sym batch,
    );
}

const SAMPLES: usize = 20;
const CALLS: u32 = 256;

extern "C" fn batch() -> ! {
    check_uid();
    let mut packet = [0; 8 + SAMPLES * 16];
    let (header, samples) = packet.split_at_mut(8);
    header.copy_from_slice(&u64::from(CALLS).to_le_bytes());

    for sample in samples.chunks_exact_mut(16) {
        let before = stamp();
        for _ in 0..CALLS {
            black_box(0_u64);
        }
        let baseline = stamp().wrapping_sub(before);

        let before = stamp();
        for _ in 0..CALLS {
            check_uid();
        }
        let elapsed = stamp().wrapping_sub(before);
        let (empty, getuid) = sample.split_at_mut(8);
        empty.copy_from_slice(&baseline.to_le_bytes());
        getuid.copy_from_slice(&elapsed.to_le_bytes());
    }

    let written = syscall(1, (1, packet.as_ptr() as u64, packet.len() as u64));
    exit(if written == packet.len() as u64 {
        37
    } else {
        38
    });
}

#[inline(always)]
fn check_uid() {
    if syscall(102, (0, 0, 0)) != 0 {
        exit(38);
    }
}

#[inline(always)]
fn syscall(number: u64, (first, second, third): (u64, u64, u64)) -> u64 {
    let result;
    // SAFETY: the fixture uses getuid or writes its live stack packet to stdout.
    unsafe {
        asm!("syscall", inlateout("rax") number => result, in("rdi") first,
            in("rsi") second, in("rdx") third, lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    result
}

fn stamp() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the fixture reads the virtual TSC. LFENCE brackets the sample.
    unsafe { asm!("lfence", "rdtsc", "lfence", out("eax") low, out("edx") high, options(nostack)) };
    (u64::from(high) << 32) | u64::from(low)
}

fn exit(code: u64) -> ! {
    // SAFETY: Linux exit_group terminates this probe.
    unsafe { asm!("syscall", in("rax") 231_u64, in("rdi") code, options(noreturn)) }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    exit(39)
}
