//! Register and instruction fixtures for the foreign stop case.

use crate::arch::user::Registers;

// mov byte ptr [rdi], 1; jmp .
pub(crate) const SPIN: &[u8] = &[0xc6, 0x07, 0x01, 0xeb, 0xfe];
// int 0x80; mov byte ptr [rdi], 1; jmp .
pub(crate) const CALL: &[u8] = &[0xcd, 0x80, 0xc6, 0x07, 0x01, 0xeb, 0xfe];
// int3; jmp .
pub(crate) const BREAKPOINT: &[u8] = &[0xcc, 0xeb, 0xfe];
// syscall; jmp .
pub(crate) const SYSCALL: &[u8] = &[0x0f, 0x05, 0xeb, 0xfe];
// nop; jmp . The fixture sets TF for the debug trap after the nop.
pub(crate) const SINGLE_STEP: &[u8] = &[0x90, 0xeb, 0xfe];

pub(crate) fn registers_at(instruction: u64, data: u64, stack: u64) -> Registers {
    Registers {
        rax: 0x101,
        rbx: 0x202,
        rcx: 0x303,
        rdx: 0x404,
        rsi: 0x505,
        rdi: data,
        rbp: 0x707,
        rsp: stack,
        r8: 0x909,
        r9: 0xa0a,
        r10: 0xb0b,
        r11: 0xc0c,
        r12: 0xd0d,
        r13: 0xe0e,
        r14: 0xf0f,
        r15: 0x1010,
        rip: instruction,
        rflags: 0xa93,
        fs_base: data + 8,
        gs_base: data + 16,
    }
}

pub(crate) fn single_step(mut registers: Registers) -> Registers {
    registers.rflags |= 1 << 8;
    registers
}

pub(crate) const fn instruction(registers: Registers) -> u64 {
    registers.rip
}
