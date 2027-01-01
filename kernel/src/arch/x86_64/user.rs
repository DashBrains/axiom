//! Ring-3 support: how a thread starts, thread context switches, system calls, and
//! contained user faults (invariants U4, U8, S1–S6). `entry.rs` has the code that enters
//! the kernel and returns to ring 3.
//!
//! Every thread has its own ring-0 stack. `switch_context` saves the current
//! kernel context (callee-saved registers and `RFLAGS`) on the current stack,
//! and resumes the context saved on the next one. A new user thread's stack is
//! prepared by `prepare_user_stack` as if the thread had entered the kernel before, so
//! the first switch to it ends in the return to ring 3 that all threads use.

use core::arch::naked_asm;

use abi::AxiomError;
pub(crate) use abi::arch::x86_64::{Registers, THREAD_SET_POINTER, ThreadStart};
use abi::memory::Permissions;
use abi::process::ExitFault;
use mapping_table::Span;
use x86_64::VirtAddr;

use super::entry::{self, Frame};
use crate::arch::FaultClass;
use crate::objects::page_fault::FaultCause;

/// Register state for entering user code.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UserEntry {
    pub instruction_pointer: u64,
    pub stack_pointer: u64,
    /// Initial `rdi`, `rsi`, `rdx`, `rcx`, `r8`, `r9`; every other register
    /// starts at 0.
    pub args: [u64; 6],
    /// The base of `fs`.
    pub thread_pointer: u64,
}

impl UserEntry {
    /// Size of the record that `thread_start` takes.
    pub(crate) const RECORD_SIZE: usize = ThreadStart::SIZE;

    /// The entry that a program asks for in the record of `thread_start`.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a field with a value that is not accepted.
    pub(crate) fn from_record(
        record: &[u8; Self::RECORD_SIZE],
        limits: Span,
    ) -> Result<Self, AxiomError> {
        let start = ThreadStart::decode(record);
        start.check_in(limits.start()..limits.end())?;

        let [first, second] = start.args;
        Ok(Self {
            instruction_pointer: start.entry,
            stack_pointer: start.stack,
            args: [first, second, 0, 0, 0, 0],
            thread_pointer: start.thread_pointer,
        })
    }
}

/// A CPU exception taken while running user code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FaultKind {
    DivideError,
    Debug,
    Breakpoint,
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
    /// The kind for the vector of an exception that a program can cause.
    pub(super) const fn from_vector(vector: u8) -> Option<Self> {
        Some(match vector {
            0 => Self::DivideError,
            1 => Self::Debug,
            3 => Self::Breakpoint,
            4 => Self::Overflow,
            5 => Self::BoundRange,
            6 => Self::InvalidOpcode,
            7 => Self::DeviceNotAvailable,
            10 => Self::InvalidTss,
            11 => Self::SegmentNotPresent,
            12 => Self::StackSegment,
            13 => Self::GeneralProtection,
            14 => Self::PageFault,
            16 => Self::X87FloatingPoint,
            17 => Self::AlignmentCheck,
            19 => Self::SimdFloatingPoint,
            _ => return None,
        })
    }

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
            Self::Debug | Self::Breakpoint => FaultClass::Debug,
            Self::AlignmentCheck => FaultClass::Alignment,
        }
    }

    /// The exception's vector number.
    const fn vector(self) -> u8 {
        match self {
            Self::DivideError => 0,
            Self::Debug => 1,
            Self::Breakpoint => 3,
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
            Self::Breakpoint => "BREAKPOINT",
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

/// Checks the values that an answer may load on the way back to the program.
pub(crate) fn check_answer(registers: &Registers, end: u64) -> Result<(), AxiomError> {
    if registers.rip > end || registers.fs_base >= end || registers.gs_base >= end {
        return Err(AxiomError::InvalidArgument);
    }

    Ok(())
}

/// A contained user fault. Only the backend interprets the machine detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UserFault {
    pub class: FaultClass,
    pub instruction_pointer: u64,
    pub address: Option<u64>,
    kind: FaultKind,
    error: u64,
    memory: Option<(FaultCause, Permissions)>,
}

impl UserFault {
    /// Exercises the widest fields of a service fault diagnostic.
    #[cfg(feature = "test-services")]
    pub(crate) const fn for_log_test() -> Self {
        Self {
            class: FaultClass::UnavailableExecutionState,
            instruction_pointer: u64::MAX,
            address: Some(u64::MAX),
            kind: FaultKind::GeneralProtection,
            error: u64::MAX,
            memory: Some((FaultCause::PageUnavailable, Permissions::READ_WRITE)),
        }
    }

    /// Machine diagnostic for the recovery console.
    pub(crate) fn diagnostic_name(&self) -> impl core::fmt::Debug + '_ {
        &self.kind
    }

    /// The record `wait` reports today, which carries the CPU vector. A breakpoint keeps
    /// 13, which it had while its gate refused ring 3.
    pub(crate) const fn wait_status(self) -> abi::process::ExitStatus {
        let kind = if matches!(self.kind, FaultKind::Breakpoint) {
            FaultKind::GeneralProtection
        } else {
            self.kind
        };
        abi::process::ExitStatus::Faulted(kind.vector())
    }

    pub(crate) fn with_memory_cause(mut self, cause: FaultCause, access: Permissions) -> Self {
        self.memory = Some((cause, access));
        self
    }

    pub(crate) fn exit_fault(self) -> ExitFault {
        let class = match self.class {
            FaultClass::MemoryAccess => 1,
            FaultClass::Protection => 2,
            FaultClass::InvalidInstruction => 3,
            FaultClass::UnavailableExecutionState => 4,
            FaultClass::Arithmetic => 5,
            FaultClass::Debug => 6,
            FaultClass::Alignment => 7,
        };
        let (cause, access) = match self.memory {
            Some((cause, access)) => (cause as u32, access.bits()),
            None if self.class == FaultClass::MemoryAccess => (FaultCause::Protection as u32, 0),
            None => (0, 0),
        };
        ExitFault {
            address: self.address,
            instruction: self.instruction_pointer,
            detail: (self.error << 32) | u64::from(self.kind.vector()),
            class,
            cause,
            access,
        }
    }

    #[cfg(any(feature = "test-fpu-preempt", feature = "test-user-negative"))]
    pub(super) const fn machine_kind(self) -> FaultKind {
        self.kind
    }

    /// The CPU's vector and the error that it stored.
    #[cfg(feature = "test-exceptions")]
    pub(super) const fn machine_detail(self) -> (u8, u64) {
        (self.kind.vector(), self.error)
    }
}

/// What `switch_context` takes from the stack of a thread that is not running: the flags
/// with IF clear, r15, r14, r13, r12, rbx, rbp, and where the thread goes on.
const SWITCH_WORDS: usize = 8;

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
    limits: Span,
) -> Result<u64, AxiomError> {
    let entry_in_range = (limits.start()..limits.end()).contains(&entry.instruction_pointer);
    let stack_in_range = entry.stack_pointer.checked_sub(8).is_some_and(|last_word| {
        last_word >= limits.start() && entry.stack_pointer <= limits.end()
    });
    if !entry_in_range || !stack_in_range {
        return Err(AxiomError::InvalidArgument);
    }

    let frame = Frame::first(entry).ok_or(AxiomError::Busy)?;
    // SAFETY: the caller guarantees `stack_top` is the aligned top of an unused
    // mapped kernel stack belonging to the new thread.
    Ok(unsafe { write_initial_stack(stack_top, frame, entry::first_turn) })
}

/// Prepares a fresh ring-0 stack for a foreign thread so that its first turn
/// delivers a start report before entering user mode.
///
/// # Safety
///
/// `stack_top` must be the 16-byte-aligned top of a mapped ring-0 stack that
/// belongs to the new thread and is not in use.
pub(crate) unsafe fn prepare_foreign_stack(stack_top: u64) -> Result<u64, AxiomError> {
    let frame = Frame::initial_foreign().ok_or(AxiomError::Busy)?;
    // SAFETY: the caller guarantees `stack_top` is the aligned top of an unused
    // mapped kernel stack belonging to the new thread.
    Ok(unsafe { write_initial_stack(stack_top, frame, entry::first_foreign_turn) })
}

/// Writes `frame` at the top of the new kernel stack and the initial switch
/// context directly below it.
///
/// # Safety
///
/// `stack_top` must be the 16-byte-aligned top of a mapped, writable ring-0
/// stack owned by the new thread and not in use.
unsafe fn write_initial_stack(
    stack_top: u64,
    frame: Frame,
    first_turn: unsafe extern "sysv64" fn(),
) -> u64 {
    let place = VirtAddr::new_truncate(stack_top)
        .as_mut_ptr::<Frame>()
        .wrapping_sub(1);
    // SAFETY: the caller guarantees that this is mapped, writable kernel memory owned by
    // the new thread and not otherwise in use.
    unsafe { place.write(frame) };

    let context: [u64; SWITCH_WORDS] = [0x2, 0, 0, 0, 0, 0, 0, first_turn as usize as u64];
    let saved = place.cast::<[u64; SWITCH_WORDS]>().wrapping_sub(1);
    // SAFETY: as above, directly below the frame.
    unsafe { saved.write(context) };

    saved as u64
}

/// Where and why a CPU exception happened, besides its kind.
#[derive(Debug, Clone, Copy)]
pub(super) struct FaultSite {
    pub(super) rip: u64,
    pub(super) address: Option<u64>,
    pub(super) error: u64,
}

impl FaultSite {
    /// The site of an exception for which the CPU gives no address.
    pub(super) fn of(frame: &Frame) -> Self {
        Self {
            rip: frame.instruction_pointer(),
            address: None,
            error: frame.error(),
        }
    }
}

/// Handles a page fault taken at CPL 3 for `access`. The address and the error
/// bits in `site` were read with interrupts masked. The wait for a change of the
/// range runs with interrupts enabled, and they are masked again on return.
pub(super) fn page_fault(frame: &mut Frame, site: FaultSite, access: Permissions) {
    crate::arch::enable_interrupts();
    let fault = crate::process::page_fault(user_fault(FaultKind::PageFault, site), access);
    finish_fault(frame, fault);
}

const fn user_fault(kind: FaultKind, site: FaultSite) -> UserFault {
    UserFault {
        class: kind.class(),
        kind,
        instruction_pointer: site.rip,
        address: site.address,
        error: site.error,
        memory: None,
    }
}

/// Reports a CPU exception taken at CPL 3. A debug trap has moved here
/// from its emergency stack. The handler interrupted user mode and holds no
/// lock. It can wait on the thread stack, with interrupts enabled.
pub(super) fn contain_fault(frame: &mut Frame, kind: FaultKind, site: FaultSite) {
    crate::arch::enable_interrupts();
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::before_containment();
    finish_fault(frame, Some(user_fault(kind, site)));
}

fn finish_fault(frame: &mut Frame, fault: Option<UserFault>) {
    let Some(fault) = fault else {
        crate::arch::disable_interrupts();
        return;
    };
    let mut registers = frame.registers(crate::scheduler::segment_bases());
    let resumed = crate::objects::fault_port::report(fault, &mut registers);
    apply_resumed(frame, resumed.then_some(&registers));
}

fn apply_resumed(frame: &mut Frame, registers: Option<&Registers>) {
    crate::arch::disable_interrupts();
    if let Some(registers) = registers {
        frame.set_registers(registers);
        // SAFETY: the bases were validated against the stopped thread's
        // address limits or came from its own save area. IRQs are masked.
        unsafe { crate::scheduler::restore_segment_bases((registers.fs_base, registers.gs_base)) };
    }
}

/// Delivers a requested stop from the final return path. The saved frame and
/// the current thread's segment bases describe the interrupted user context.
pub(super) fn requested_stop(frame: &mut Frame) {
    crate::arch::enable_interrupts();
    let mut registers = frame.registers(crate::scheduler::segment_bases());
    let resumed =
        crate::objects::fault_port::report_requested(frame.instruction_pointer(), &mut registers);
    apply_resumed(frame, resumed.then_some(&registers));
}

/// Delivers the start report of a new foreign thread before its first return
/// to ring 3. Entered with interrupts masked from `first_foreign_turn`.
pub(super) extern "sysv64" fn foreign_start(frame: &mut Frame) {
    crate::arch::enable_interrupts();
    let mut registers = frame.registers(crate::scheduler::segment_bases());
    let resumed = crate::objects::fault_port::report_start(&mut registers);
    apply_resumed(frame, resumed.then_some(&registers));
}

/// Ends the running process because the CPU has refused its return to ring 3 (E5). The
/// thread stops here. The exception frame is below the refused frame on the current
/// thread's kernel stack. Read the refused instruction pointer before enabling IRQs.
/// The TSS still names that stack and the thread still owns the CPU's vector state.
/// Nested IRQs enter from ring 0 and neither switch threads nor use vector registers.
/// `contain_fault` masks interrupts again before the marked thread stops.
pub(super) fn contain_refused_return(kind: FaultKind, error: u64) -> ! {
    let site = FaultSite {
        rip: entry::refused_instruction_pointer(),
        address: None,
        error,
    };
    crate::arch::enable_interrupts();
    crate::process::contain_fault(user_fault(kind, site));
    crate::arch::disable_interrupts();
    crate::scheduler::stop_if_marked();
    panic!("a thread goes on after a refused return (U8)");
}

/// Length of the two-byte `syscall` opcode (`0f 05`), excluding any prefix
/// bytes. The CPU leaves the address after the whole instruction in `rcx`, so
/// subtracting 2 names the `0f 05` opcode without reading user memory (ADR 0050).
const SYSCALL_INSTRUCTION_BYTES: u64 = 2;

/// A `syscall` instruction from ring 3 (ADR 0050). Entered with interrupts
/// masked by `IA32_FMASK`. Foreign threads report a system call with detail
/// `SYSCALL_INSTRUCTION` (0); native threads receive an invalid-instruction
/// fault naming the two-byte `0f 05` opcode (`rcx - 2`, without prefix bytes)
/// while `rcx` and `r11` stay as the CPU changed them.
pub(super) extern "sysv64" fn syscall_instruction(frame: &mut Frame) {
    #[cfg(feature = "test-cpu-start")]
    if super::cpu_start::testing::handle_secondary_syscall(frame) {
        unreachable!("secondary CPU syscall probe restores its own stack");
    }

    if crate::scheduler::is_foreign_thread() {
        crate::arch::enable_interrupts();
        #[cfg(feature = "test-linux-stop")]
        crate::tests::linux_probe::before_guest_report(frame.call().0);
        #[cfg(feature = "linux-cost-hooks")]
        crate::tests::linux_cost::foreign(frame.call().0);
        let mut registers = frame.registers(crate::scheduler::segment_bases());
        let resumed = crate::objects::fault_port::report_syscall(
            abi::fault::SYSCALL_INSTRUCTION,
            frame.instruction_pointer(),
            &mut registers,
        );
        apply_resumed(frame, resumed.then_some(&registers));
        return;
    }

    let rip = frame
        .instruction_pointer()
        .wrapping_sub(SYSCALL_INSTRUCTION_BYTES);
    frame.set_instruction_pointer(rip);
    let site = FaultSite {
        rip,
        address: None,
        error: 0,
    };
    contain_fault(frame, FaultKind::InvalidOpcode, site);
}

#[cfg(feature = "test-performance")]
pub(crate) fn performance_getuid(
    call: &Registers,
    answer: Option<&Registers>,
) -> Option<(u64, u64)> {
    (call.rax == 102).then(|| (call.rdi, answer.unwrap_or(call).rax))
}

/// A system call via `int 0x80`. It runs with interrupts on. The thread's mode
/// is checked before any call number is read (ADR 0050).
pub(super) extern "sysv64" fn system_call(frame: &mut Frame) {
    if !frame.is_from_user() {
        panic!("unexpected interrupt vector {}", abi::syscall::VECTOR);
    }

    crate::arch::enable_interrupts();
    if crate::scheduler::is_foreign_thread() {
        let mut registers = frame.registers(crate::scheduler::segment_bases());
        let resumed = crate::objects::fault_port::report_syscall(
            abi::fault::SYSCALL_INT80,
            frame.instruction_pointer(),
            &mut registers,
        );
        apply_resumed(frame, resumed.then_some(&registers));
        return;
    }

    let (number, args) = frame.call();
    frame.set_result(crate::syscall::handle(number, args));
    crate::arch::disable_interrupts();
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
