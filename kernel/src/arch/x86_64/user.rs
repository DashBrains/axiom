//! Ring-3 support: user entry frames, thread context switches, the
//! `int 0x80` entry stub, user copies, and contained user faults (invariants
//! U4, U8, S1–S6).
//!
//! Every thread has its own ring-0 stack. `switch_context` saves the current
//! kernel context (callee-saved registers and `RFLAGS`) on the current stack,
//! and resumes the context saved on the next one. A new user thread's stack is
//! prepared by `prepare_user_stack`, so the first switch to it `iretq`s into
//! ring 3. Leaving ring 3 for good (`exit`, or a fault) hands the thread's
//! result to the scheduler, which switches away and never returns to it.

use core::arch::naked_asm;

use abi::AxiomError;
use abi::user;
use x86_64::VirtAddr;
use x86_64::registers::control::{Cr4, Cr4Flags};

use super::gdt;
use crate::arch::FaultClass;

/// User `RFLAGS`: IF=1 and the reserved bit 1; IOPL=0; AC, NT, TF, DF clear.
const USER_RFLAGS: u64 = 0x202;

/// Register state for entering user code.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UserEntry {
    pub instruction_pointer: u64,
    pub stack_pointer: u64,
    /// Initial `rdi`, `rsi`, `rdx`, `rcx`, `r8`, `r9`; every other register
    /// starts at 0.
    pub args: [u64; 6],
}

/// A CPU exception taken while running user code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FaultKind {
    DivideError,
    Debug,
    Overflow,
    BoundRange,
    InvalidOpcode,
    DeviceNotAvailable,
    InvalidTss,
    SegmentNotPresent,
    StackSegment,
    GeneralProtection,
    PageFault,
    X87FloatingPoint,
    AlignmentCheck,
    SimdFloatingPoint,
}

impl FaultKind {
    const fn class(self) -> FaultClass {
        match self {
            Self::PageFault => FaultClass::MemoryAccess,
            Self::BoundRange
            | Self::InvalidTss
            | Self::SegmentNotPresent
            | Self::StackSegment
            | Self::GeneralProtection => FaultClass::Protection,
            Self::InvalidOpcode => FaultClass::InvalidInstruction,
            Self::DeviceNotAvailable => FaultClass::UnavailableExecutionState,
            Self::DivideError
            | Self::Overflow
            | Self::X87FloatingPoint
            | Self::SimdFloatingPoint => FaultClass::Arithmetic,
            Self::Debug => FaultClass::Debug,
            Self::AlignmentCheck => FaultClass::Alignment,
        }
    }

    /// The exception's vector number.
    const fn vector(self) -> u8 {
        match self {
            Self::DivideError => 0,
            Self::Debug => 1,
            Self::Overflow => 4,
            Self::BoundRange => 5,
            Self::InvalidOpcode => 6,
            Self::DeviceNotAvailable => 7,
            Self::InvalidTss => 10,
            Self::SegmentNotPresent => 11,
            Self::StackSegment => 12,
            Self::GeneralProtection => 13,
            Self::PageFault => 14,
            Self::X87FloatingPoint => 16,
            Self::AlignmentCheck => 17,
            Self::SimdFloatingPoint => 19,
        }
    }

    /// The exception's name, as the fatal-exception panic message gives it.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::DivideError => "DIVIDE ERROR",
            Self::Debug => "DEBUG",
            Self::Overflow => "OVERFLOW",
            Self::BoundRange => "BOUND RANGE EXCEEDED",
            Self::InvalidOpcode => "INVALID OPCODE",
            Self::DeviceNotAvailable => "DEVICE NOT AVAILABLE",
            Self::InvalidTss => "INVALID TSS",
            Self::SegmentNotPresent => "SEGMENT NOT PRESENT",
            Self::StackSegment => "STACK SEGMENT FAULT",
            Self::GeneralProtection => "GENERAL PROTECTION",
            Self::PageFault => "PAGE FAULT",
            Self::X87FloatingPoint => "X87 FLOATING POINT",
            Self::AlignmentCheck => "ALIGNMENT CHECK",
            Self::SimdFloatingPoint => "SIMD FLOATING POINT",
        }
    }
}

/// How a user program left ring 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserReturn {
    /// The program called `exit(code)`.
    Exited(u64),
    /// The program raised a CPU exception and was terminated.
    Fault(UserFault),
}

/// A contained user fault. Only the backend interprets the machine detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UserFault {
    pub class: FaultClass,
    pub instruction_pointer: u64,
    pub address: Option<u64>,
    kind: FaultKind,
    error: u64,
}

impl UserFault {
    /// Machine diagnostic for the recovery console.
    pub(crate) fn diagnostic_name(&self) -> impl core::fmt::Debug + '_ {
        &self.kind
    }

    #[cfg(feature = "test-user-negative")]
    pub(super) const fn machine_kind(self) -> FaultKind {
        self.kind
    }
}

impl UserReturn {
    /// The ABI record `wait` reports.
    pub(crate) const fn status(self) -> abi::process::ExitStatus {
        match self {
            Self::Exited(code) => abi::process::ExitStatus::Exited(code),
            Self::Fault(fault) => abi::process::ExitStatus::Faulted(fault.kind.vector()),
        }
    }
}

/// Registers saved by `syscall_entry`, followed by the CPU's interrupt frame.
#[repr(C)]
#[derive(Debug)]
pub(super) struct SyscallFrame {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rbp: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rbx: u64,
    rax: u64,
    instruction_pointer: u64,
    cs: u64,
    rflags: u64,
    stack_pointer: u64,
    ss: u64,
}

impl SyscallFrame {
    /// Whether the syscall came from ring 3.
    pub(super) fn is_from_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

/// Words `prepare_user_stack` writes: the kernel context `switch_context`
/// pops, the return into `user_start`, six argument registers, and an
/// `iretq` frame.
const INITIAL_FRAME_WORDS: usize = 19;

/// Prepares a fresh ring-0 stack so that switching to it enters user code at
/// `entry`. Returns the saved stack pointer to hand to `switch_context`.
///
/// # Safety
///
/// `stack_top` must be the 16-byte-aligned top of a mapped ring-0 stack that
/// belongs to the new thread and is not in use.
pub(crate) unsafe fn prepare_user_stack(
    stack_top: u64,
    entry: &UserEntry,
) -> Result<u64, AxiomError> {
    let (code_selector, data_selector) = gdt::user_selectors().ok_or(AxiomError::Busy)?;
    user::range(entry.instruction_pointer, 1)?;
    user::range(entry.stack_pointer.wrapping_sub(8), 8)?;

    let [rdi, rsi, rdx, rcx, r8, r9] = entry.args;
    let frame: [u64; INITIAL_FRAME_WORDS] = [
        // Kernel context popped by `switch_context` (lowest address first):
        // RFLAGS with IF clear until the `iretq`, then r15, r14, r13, r12,
        // rbx, rbp, and the return address.
        0x2,
        0,
        0,
        0,
        0,
        0,
        0,
        user_start as unsafe extern "sysv64" fn() as usize as u64,
        // Popped by `user_start` into rdi, rsi, rdx, rcx, r8, r9.
        rdi,
        rsi,
        rdx,
        rcx,
        r8,
        r9,
        // The `iretq` frame: rip, cs, rflags, rsp, ss (U4).
        entry.instruction_pointer,
        u64::from(code_selector),
        USER_RFLAGS,
        entry.stack_pointer,
        u64::from(data_selector),
    ];
    let base = stack_top - (INITIAL_FRAME_WORDS * 8) as u64;
    let destination = VirtAddr::new_truncate(base).as_mut_ptr::<u64>();

    // SAFETY: the caller guarantees `[base, stack_top)` is mapped, writable
    // kernel memory owned by the new thread and not otherwise in use.
    unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), destination, INITIAL_FRAME_WORDS) };

    Ok(base)
}

/// Ends the running user thread with `code`. Called by the `exit` syscall.
pub(crate) fn exit_to_kernel(code: u64) -> ! {
    crate::scheduler::finish_current(UserReturn::Exited(code))
}

/// Where and why a CPU exception happened, besides its kind.
#[derive(Debug, Clone, Copy)]
pub(super) struct FaultSite {
    pub(super) rip: u64,
    pub(super) address: Option<u64>,
    pub(super) error: u64,
}

/// Terminates the running user thread after a CPU exception taken at CPL 3.
/// No kernel code can hold a lock while ring 3 runs, so the scheduler lock is
/// free here (invariant S2); nothing is allocated (U8).
pub(super) fn contain_fault(kind: FaultKind, site: FaultSite) -> ! {
    crate::scheduler::finish_current(UserReturn::Fault(UserFault {
        class: kind.class(),
        kind,
        instruction_pointer: site.rip,
        address: site.address,
        error: site.error,
    }))
}

/// Runs `copy` with supervisor access to user memory allowed. With SMAP
/// enabled, `stac`/`clac` open and close the window; without it, user memory
/// is always accessible.
fn with_user_access(copy: impl FnOnce()) {
    if !smap_enabled() {
        copy();
        return;
    }

    // SAFETY: `stac` only sets RFLAGS.AC, and exists because SMAP is enabled.
    unsafe { core::arch::asm!("stac", options(nomem, nostack)) };

    // `copy` touches only validated user memory (callers' contract).
    copy();

    // SAFETY: `clac` only clears RFLAGS.AC, and exists because SMAP is
    // enabled.
    unsafe { core::arch::asm!("clac", options(nomem, nostack)) };
}

fn smap_enabled() -> bool {
    Cr4::read().contains(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION)
}

/// Copies validated user memory into `destination`.
///
/// # Safety
///
/// `[source, source + destination.len())` must lie in the user window and be
/// mapped user-readable in the active address space, and stay mapped for the
/// duration (U6, U7).
pub(crate) unsafe fn copy_from_user(source: u64, destination: &mut [u8]) {
    // A validated user address is below the canonical hole, so truncation
    // keeps it unchanged.
    let source = VirtAddr::new_truncate(source).as_ptr::<u8>();

    with_user_access(|| {
        // SAFETY: the caller validated the source range; the destination is
        // a disjoint kernel buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(source, destination.as_mut_ptr(), destination.len());
        }
    });
}

/// Copies `source` into validated user memory.
///
/// # Safety
///
/// `[destination, destination + source.len())` must lie in the user window
/// and be mapped user-writable in the active address space, and stay mapped
/// for the duration (U6, U7).
pub(crate) unsafe fn copy_to_user(destination: u64, source: &[u8]) {
    // A validated user address is below the canonical hole, so truncation
    // keeps it unchanged.
    let destination = VirtAddr::new_truncate(destination).as_mut_ptr::<u8>();

    with_user_access(|| {
        // SAFETY: the caller validated the destination range; the source is
        // a disjoint kernel buffer.
        unsafe { core::ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len()) };
    });
}

/// Address of the `int 0x80` entry stub, for the IDT.
pub(super) fn syscall_entry_address() -> u64 {
    syscall_entry as unsafe extern "sysv64" fn() as usize as u64
}

extern "sysv64" fn syscall_trampoline(frame: &mut SyscallFrame) {
    let (status, value) = if frame.is_from_user() {
        let args = [frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8];
        crate::syscall::handle(frame.rax, args)
    } else {
        (u64::from(AxiomError::InvalidArgument.code()), 0)
    };

    frame.rax = status;
    frame.rdx = value;
}

/// Saves the current kernel context on the current stack and its stack
/// pointer to `*save`, then resumes the context saved at `load`.
///
/// # Safety
///
/// Interrupts must be disabled. `save` must point at the current thread's
/// saved-stack-pointer cell, and `load` must be a stack pointer saved by
/// `switch_context` or produced by `prepare_user_stack` for a thread that is
/// not running. `RSP0` and CR3 must already be set for the next thread.
#[unsafe(naked)]
pub(crate) unsafe extern "sysv64" fn switch_context(save: *mut u64, load: u64) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "pushfq",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "popfq",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// First code of a new user thread, reached by `switch_context`'s `ret`:
/// loads the argument registers, clears the rest, and `iretq`s to ring 3.
#[unsafe(naked)]
unsafe extern "sysv64" fn user_start() {
    naked_asm!(
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop r8",
        "pop r9",
        "xor eax, eax",
        "xor ebx, ebx",
        "xor ebp, ebp",
        "xor r10d, r10d",
        "xor r11d, r11d",
        "xor r12d, r12d",
        "xor r13d, r13d",
        "xor r14d, r14d",
        "xor r15d, r15d",
        "iretq",
    )
}

/// `int 0x80` entry (trap gate, DPL 3): saves every general register as a
/// `SyscallFrame`, calls the dispatcher, restores, and returns to user code.
/// Entered from ring 3 on the 16-byte-aligned `RSP0` stack: the CPU pushes
/// 5 qwords and the stub 15, so the `call` is 16-byte aligned.
#[unsafe(naked)]
unsafe extern "sysv64" fn syscall_entry() {
    naked_asm!(
        "cld",
        "push rax",
        "push rbx",
        "push rcx",
        "push rdx",
        "push rsi",
        "push rdi",
        "push rbp",
        "push r8",
        "push r9",
        "push r10",
        "push r11",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov rdi, rsp",
        "call {dispatch}",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop r11",
        "pop r10",
        "pop r9",
        "pop r8",
        "pop rbp",
        "pop rdi",
        "pop rsi",
        "pop rdx",
        "pop rcx",
        "pop rbx",
        "pop rax",
        "iretq",
        dispatch = sym syscall_trampoline,
    )
}
