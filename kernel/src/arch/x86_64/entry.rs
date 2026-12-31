//! Every way into the kernel, and the two ways out of it (E1 to E12 of ADR 0050).
//!
//! 1. The code of a vector stores two words, the vector and the error, and then every
//!    general register. With what the CPU stored that is a [`Frame`]. From ring 3 it lies
//!    at the top of the kernel stack of the thread, except in the entries of
//!    [`ON_EMERGENCY_STACK`].
//! 2. It loads the flags with a constant, because no gate clears AC and DF. The code can
//!    have interrupted another entry that has not done so yet, so this holds for an entry
//!    from ring 0 too.
//! 3. It calls the handler of the vector. Interrupts are off, and a handler that turns
//!    them on turns them off again.
//! 4. [`leave_to_user`] looks at the mark of the thread and returns to ring 3, also for a
//!    thread that has not been there. [`leave`] returns to interrupted kernel code. Each
//!    of the two has an `iretq` of its own, so a fault there says whose frame was bad.
//!    An entry on an emergency stack goes back only to the kernel.
//!
//! No other code in the kernel returns to ring 3. The fields of a frame are private, so
//! a new thread, a system call result, or a checked fault answer can change it.

use core::arch::x86_64::__cpuid;
use core::arch::{asm, naked_asm};
use core::mem::offset_of;

use x86_64::registers::control::{Efer, EferFlags};
use x86_64::registers::debug::Dr7;
use x86_64::registers::model_specific::Msr;

use super::user::{self, UserEntry};
use super::{gdt, interrupts, pointer_at};
use crate::scheduler;

/// The flags of a new thread: IF and the bit that is always 1. IOPL is 0, and AC, NT, TF,
/// and DF are clear.
const INITIAL_FLAGS: u64 = 0x202;
/// What a program cannot change in its flags: IF, IOPL, and VM.
#[cfg(debug_assertions)]
const KERNEL_FLAGS: u64 = 1 << 9 | 3 << 12 | 1 << 17;

/// Debug builds look at each frame. So does the case about entries, in every build.
const HAS_CHECKS: u8 = cfg!(any(debug_assertions, feature = "test-exceptions")) as u8;
/// In that case a second entry comes before the first instruction of each system call.
const INTERRUPTS_CALLS: u8 = cfg!(feature = "test-exceptions") as u8;

// The user owns CF, PF, AF, ZF, SF, TF, DF, OF, AC, and ID.
const USER_FLAGS: u64 = 0x24_0dd5;

const fn user_flags(flags: u64) -> u64 {
    (flags & USER_FLAGS) | INITIAL_FLAGS
}

/// The registers of the code that an entry has interrupted.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct Frame {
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
    vector: u64,
    /// What the CPU stored for the vector, or 0.
    error: u64,
    instruction_pointer: u64,
    cs: u64,
    flags: u64,
    stack_pointer: u64,
    ss: u64,
}

/// The CPU aligns the stack before it stores its words, so the stack is aligned again
/// when an entry calls its handler.
const _: () = assert!(size_of::<Frame>().is_multiple_of(16));

impl Frame {
    /// The frame with which a new thread enters ring 3 for the first time. The caller has
    /// checked the addresses. `None` before the GDT exists.
    pub(super) fn first(entry: &UserEntry) -> Option<Self> {
        let (code, data) = gdt::user_selectors()?;
        let [rdi, rsi, rdx, rcx, r8, r9] = entry.args;
        Some(Self {
            r15: 0,
            r14: 0,
            r13: 0,
            r12: 0,
            r11: 0,
            r10: 0,
            r9,
            r8,
            rbp: 0,
            rdi,
            rsi,
            rdx,
            rcx,
            rbx: 0,
            rax: 0,
            vector: 0,
            error: 0,
            instruction_pointer: entry.instruction_pointer,
            cs: u64::from(code),
            flags: INITIAL_FLAGS,
            stack_pointer: entry.stack_pointer,
            ss: u64::from(data),
        })
    }

    /// The frame with which a new foreign thread begins its first turn, before
    /// its start report is answered.
    pub(super) fn initial_foreign() -> Option<Self> {
        Self::first(&UserEntry {
            instruction_pointer: 0,
            stack_pointer: 0,
            args: [0; 6],
            thread_pointer: 0,
        })
    }

    pub(super) fn is_from_user(&self) -> bool {
        self.cs & 3 == 3
    }

    pub(super) fn vector(&self) -> u8 {
        let [vector, ..] = self.vector.to_le_bytes();
        vector
    }

    pub(super) fn error(&self) -> u64 {
        self.error
    }

    pub(super) fn instruction_pointer(&self) -> u64 {
        self.instruction_pointer
    }

    pub(super) fn stack_pointer(&self) -> u64 {
        self.stack_pointer
    }

    /// The number of a system call and its arguments.
    pub(super) fn call(&self) -> (u64, [u64; 6]) {
        let args = [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9];
        (self.rax, args)
    }

    /// Stores the status and the value of a system call.
    pub(super) fn set_result(&mut self, (status, value): (u64, u64)) {
        self.rax = status;
        self.rdx = value;
    }

    pub(super) fn registers(&self, (fs_base, gs_base): (u64, u64)) -> abi::arch::x86_64::Registers {
        abi::arch::x86_64::Registers {
            rax: self.rax,
            rbx: self.rbx,
            rcx: self.rcx,
            rdx: self.rdx,
            rsi: self.rsi,
            rdi: self.rdi,
            rbp: self.rbp,
            rsp: self.stack_pointer,
            r8: self.r8,
            r9: self.r9,
            r10: self.r10,
            r11: self.r11,
            r12: self.r12,
            r13: self.r13,
            r14: self.r14,
            r15: self.r15,
            rip: self.instruction_pointer,
            rflags: user_flags(self.flags),
            fs_base,
            gs_base,
        }
    }

    /// Applies an answer to the current user frame. The syscall has checked
    /// any supplied instruction pointer and bases before committing.
    pub(super) fn set_registers(&mut self, registers: &abi::arch::x86_64::Registers) {
        self.rax = registers.rax;
        self.rbx = registers.rbx;
        self.rcx = registers.rcx;
        self.rdx = registers.rdx;
        self.rsi = registers.rsi;
        self.rdi = registers.rdi;
        self.rbp = registers.rbp;
        self.stack_pointer = registers.rsp;
        self.r8 = registers.r8;
        self.r9 = registers.r9;
        self.r10 = registers.r10;
        self.r11 = registers.r11;
        self.r12 = registers.r12;
        self.r13 = registers.r13;
        self.r14 = registers.r14;
        self.r15 = registers.r15;
        self.instruction_pointer = registers.rip;
        self.flags = user_flags(registers.rflags);
    }

    #[cfg(feature = "test-exceptions")]
    pub(super) fn flags(&self) -> u64 {
        self.flags
    }

    #[cfg(feature = "test-exceptions")]
    pub(super) fn set_code_selector(&mut self, selector: u16) {
        self.cs = u64::from(selector);
    }

    #[cfg(feature = "test-exceptions")]
    pub(super) fn set_instruction_pointer(&mut self, address: u64) {
        self.instruction_pointer = address;
    }
}

/// The place of the frame of the running thread, at the top of its kernel stack.
fn frame_of_thread() -> *mut Frame {
    pointer_at::<Frame>(gdt::kernel_entry_stack()).wrapping_sub(1)
}

/// Defines the code of an entry. The first lines store the vector and the error, as far as
/// the CPU or the code before has not done it. The second ones run once the registers are
/// saved and the flags are the kernel's.
macro_rules! entry {
    (
        $(#[$doc:meta])*
        $name:ident [$($first:literal),*] [$($then:literal),*] [$($operand:tt)*]
        => $handler:path => $leave:path
    ) => {
        $(#[$doc])*
        #[unsafe(naked)]
        pub(super) unsafe extern "sysv64" fn $name() {
            naked_asm!(
                $($first,)*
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
                // Only the bit that is always 1, so AC and DF are clear (E2). `clac`
                // raises #UD on a CPU without SMAP.
                "push 2",
                "popfq",
                $($then,)*
                ".if {has_checks}",
                "mov rdi, rsp",
                "call {check}",
                ".endif",
                "mov rdi, rsp",
                "call {handler}",
                "jmp {leave}",
                $($operand)*
                has_checks = const HAS_CHECKS,
                check = sym check_entry,
                handler = sym $handler,
                leave = sym $leave,
            )
        }
    };
}

entry! {
    /// `int 0x80`. Only ring 3 may use it, so its way out does not ask who called.
    system_call
    [
        ".if {interrupts_calls}", "int {nmi}", ".endif",
        "push 0", "push {vector}"
    ]
    []
    [
        interrupts_calls = const INTERRUPTS_CALLS,
        nmi = const interrupts::NMI_VECTOR,
        vector = const abi::syscall::VECTOR,
    ]
    => user::system_call => leave_to_user
}

entry! {
    timer ["push 0", "push {vector}"] [] [vector = const interrupts::TIMER_VECTOR,]
    => interrupts::timer => leave
}

entry! {
    nudge ["push 0", "push {vector}"] [] [vector = const interrupts::NUDGE_VECTOR,]
    => interrupts::nudge => leave
}

entry! {
    serial ["push 0", "push {vector}"] [] [vector = const interrupts::COM1_VECTOR,]
    => interrupts::serial => leave
}

entry! {
    apic_error ["push 0", "push {vector}"] [] [vector = const interrupts::ERROR_VECTOR,]
    => interrupts::apic_error => leave
}

entry! {
    breakpoint ["push 0", "push {vector}"] [] [vector = const interrupts::BREAKPOINT_VECTOR,]
    => interrupts::breakpoint => leave
}

entry! {
    /// The CPU stores an error, so only the vector is missing.
    page_fault ["push {vector}"] [] [vector = const interrupts::PAGE_FAULT_VECTOR,]
    => interrupts::page_fault => leave
}

entry! {
    /// A debug trap has a stack of the CPU. The thread can wait or stop in its handler, and
    /// the next trap would overwrite its frame there. So the frame moves first (E10).
    debug
    ["push 0", "push {vector}"]
    ["mov rdi, rsp", "call {move_to_thread_stack}", "mov rsp, rax"]
    [
        vector = const interrupts::DEBUG_VECTOR,
        move_to_thread_stack = sym move_to_thread_stack,
    ]
    => interrupts::exception => leave
}

/// The entries whose frame stays on an emergency stack of the CPU, also from ring 3. They
/// end in [`leave_emergency_stack`].
#[cfg(any(debug_assertions, feature = "test-exceptions"))]
const ON_EMERGENCY_STACK: [u8; 3] = [
    interrupts::NMI_VECTOR,
    interrupts::DOUBLE_FAULT_VECTOR,
    interrupts::MACHINE_CHECK_VECTOR,
];

entry! {
    /// On a stack of its own.
    nmi ["push 0", "push {vector}"] [] [vector = const interrupts::NMI_VECTOR,]
    => interrupts::nmi => leave_emergency_stack
}

entry! {
    /// On a stack of its own. The CPU stores an error.
    double_fault ["push {vector}"] [] [vector = const interrupts::DOUBLE_FAULT_VECTOR,]
    => interrupts::double_fault => leave_emergency_stack
}

entry! {
    /// On the stack of the debug trap. It never returns, so the two can share it.
    machine_check ["push 0", "push {vector}"] [] [vector = const interrupts::MACHINE_CHECK_VECTOR,]
    => interrupts::machine_check => leave_emergency_stack
}

entry! {
    /// Behind [`exception`] and [`exception_with_error`].
    any_exception [] [] [] => interrupts::exception => leave
}

entry! {
    /// Behind [`message`].
    any_message [] [] [] => interrupts::message => leave
}

entry! {
    /// Behind [`takeover`].
    any_takeover [] [] [] => interrupts::takeover_interrupt => leave
}

/// Defines the short code that vectors with one handler have each.
macro_rules! vectors {
    ($($(#[$doc:meta])* $name:ident [$($first:literal),*] => $entry:path;)*) => {$(
        $(#[$doc])*
        #[unsafe(naked)]
        pub(super) unsafe extern "sysv64" fn $name<const VECTOR: u8>() {
            naked_asm!(
                $($first,)*
                "push {vector}",
                "jmp {entry}",
                vector = const VECTOR,
                entry = sym $entry,
            )
        }
    )*};
}

vectors! {
    /// A fault for which the CPU stores no error.
    exception ["push 0"] => any_exception;
    /// A fault for which the CPU stores one.
    exception_with_error [] => any_exception;
    /// An external interrupt of the final IDT, apart from those with a handler above.
    message ["push 0"] => any_message;
    /// An external interrupt while the kernel takes the controllers over.
    takeover ["push 0"] => any_takeover;
}

/// Defines a way out. The lines in front run while the frame is on the stack. The label is
/// the address of the `iretq`.
macro_rules! way_out {
    (
        $(#[$doc:meta])*
        $name:ident [$($first:literal),*] [$($operand:tt)*] $label:literal
    ) => {
        $(#[$doc])*
        #[unsafe(naked)]
        unsafe extern "sysv64" fn $name() {
            naked_asm!(
                $($first,)*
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
                // The vector and the error.
                "add rsp, 16",
                concat!(".global ", $label),
                concat!($label, ":"),
                "iretq",
                $($operand)*
            )
        }
    };
}

way_out! {
    /// Returns to the code that the entry has interrupted: here for ring 0.
    leave
    ["test byte ptr [rsp + {cs}], 3", "jnz {leave_to_user}"]
    [cs = const offset_of!(Frame, cs), leave_to_user = sym leave_to_user,]
    "axiom_return_to_kernel"
}

way_out! {
    /// The only way to ring 3 (E5). The frame is at the top of the kernel stack of the
    /// thread, and interrupts are off.
    leave_to_user
    ["mov rdi, rsp", "call {before_user}"]
    [before_user = sym before_user,]
    "axiom_return_to_user"
}

/// The way out on an emergency stack, only for ring 0. The look at the mark can switch to
/// another thread, and the next event would then overwrite this stack (E10).
#[unsafe(naked)]
unsafe extern "sysv64" fn leave_emergency_stack() {
    naked_asm!(
        "test byte ptr [rsp + {cs}], 3",
        "jz {leave}",
        "call {refuse}",
        "ud2",
        cs = const offset_of!(Frame, cs),
        leave = sym leave,
        refuse = sym refuse_return,
    )
}

extern "sysv64" fn refuse_return() -> ! {
    panic!("a return to ring 3 from an emergency stack (E10)");
}

/// The first code of a new thread, on its own stack, where its frame lies directly above.
/// It ends the switch and then leaves the kernel as every other thread does.
///
/// # Safety
///
/// Only `switch_context` may get here, with interrupts off, on a stack that
/// `prepare_user_stack` has prepared.
#[unsafe(naked)]
pub(super) unsafe extern "sysv64" fn first_turn() {
    naked_asm!(
        "call {begin_first_turn}",
        "jmp {leave_to_user}",
        begin_first_turn = sym begin_first_turn,
        leave_to_user = sym leave_to_user,
    )
}

/// The first code of a new foreign thread. It ends the switch, delivers its
/// start report before entering user mode, and then leaves through the common
/// return path (E5, ADR 0050).
///
/// # Safety
///
/// Only `switch_context` may get here, with interrupts off, on a stack that
/// `prepare_foreign_stack` has prepared.
#[unsafe(naked)]
pub(super) unsafe extern "sysv64" fn first_foreign_turn() {
    naked_asm!(
        "call {begin_first_turn}",
        "mov rdi, rsp",
        "call {foreign_start}",
        "jmp {leave_to_user}",
        begin_first_turn = sym begin_first_turn,
        foreign_start = sym user::foreign_start,
        leave_to_user = sym leave_to_user,
    )
}

extern "sysv64" fn begin_first_turn() {
    scheduler::begin_first_turn();
}

/// The last thing before the return to ring 3, with interrupts off (E12). A thread with a
/// mark does not come back from the look. After it the CPU takes no lock and answers no
/// other CPU, so nothing else may come behind it.
extern "sysv64" fn before_user(frame: &mut Frame) {
    #[cfg(debug_assertions)]
    check_return(frame);
    #[cfg(feature = "test-exceptions")]
    super::testing::exceptions::before_look(frame);

    scheduler::restore_ports_for_return();
    scheduler::stop_if_marked();

    #[cfg(feature = "test-exceptions")]
    super::testing::exceptions::after_look(frame);
    #[cfg(not(feature = "test-exceptions"))]
    let _ = frame;
}

/// Moves the frame of a program from the stack of the CPU to that of the thread, whose
/// program ran, so nothing else is there. A frame of the kernel stays.
extern "sysv64" fn move_to_thread_stack(frame: &Frame) -> *const Frame {
    if !frame.is_from_user() {
        return frame;
    }

    let own = frame_of_thread();
    // SAFETY: the kernel stack of the running thread is mapped, and it is empty while the
    // program runs. Interrupts are off, and the frame is on another stack.
    unsafe { own.write(*frame) };
    own
}

/// Looks at the frame of an entry, before its handler. A release build does not call it.
extern "sysv64" fn check_entry(frame: &Frame) {
    #[cfg(any(debug_assertions, feature = "test-exceptions"))]
    if frame.is_from_user() && !ON_EMERGENCY_STACK.contains(&frame.vector()) {
        check_place(frame);
    }
    #[cfg(feature = "test-exceptions")]
    super::testing::exceptions::at_entry(frame);
    #[cfg(not(any(debug_assertions, feature = "test-exceptions")))]
    let _ = frame;
}

/// Panics if the frame of a program is not at the top of the stack of its thread (E1).
#[cfg(any(debug_assertions, feature = "test-exceptions"))]
fn check_place(frame: &Frame) {
    let end = (&raw const *frame).wrapping_add(1) as u64;
    assert_eq!(
        end,
        scheduler::current_kernel_stack(),
        "an entry from ring 3 on another stack (E1)"
    );
}

/// Panics if a frame is about to give a program something that it cannot have. The CPU
/// stored the values, or [`Frame::first`] did, so no program can get here. An address that
/// is not canonical is not a mistake of the kernel: `iretq` refuses it.
#[cfg(debug_assertions)]
fn check_return(frame: &Frame) {
    check_place(frame);
    assert!(
        !crate::arch::interrupts_enabled(),
        "interrupts are on at the return to ring 3 (E12)"
    );
    assert_eq!(
        gdt::user_selectors().map(|(code, data)| (u64::from(code), u64::from(data))),
        Some((frame.cs, frame.ss)),
        "a return with other selectors (U4)"
    );
    assert_eq!(
        frame.flags & KERNEL_FLAGS,
        INITIAL_FLAGS & KERNEL_FLAGS,
        "a return with flags of the kernel (U4)"
    );
}

/// The address of the `iretq` to ring 3.
pub(super) fn return_to_user() -> u64 {
    unsafe extern "C" {
        static axiom_return_to_user: u8;
    }

    (&raw const axiom_return_to_user) as u64
}

/// Where the last return to ring 3 would have gone, after its `iretq` has faulted.
pub(super) fn refused_instruction_pointer() -> u64 {
    let address = frame_of_thread()
        .cast::<u64>()
        .wrapping_add(offset_of!(Frame, instruction_pointer) / size_of::<u64>());
    // SAFETY: the kernel stack of the running thread is mapped, and the thread is on it. At
    // the `iretq` the stack pointer was the address of this word, and the CPU stored the
    // frame of the fault below it. So no reference covers the word, and nothing has written
    // to it. The words before it in the old frame can be part of the new one.
    unsafe { address.read() }
}

/// Bit of `EDX` in `CPUID` leaf 1.
const HAS_SYSENTER: u32 = 1 << 11;
pub(super) const IA32_SYSENTER_CS: u32 = 0x174;
/// `DR7` without a breakpoint.
pub(super) const DEBUG_CONTROL: u64 = 1 << 10;

/// Sets the registers that decide how a program can get into the kernel, instead of
/// trusting the firmware (E7). They are equal on all CPUs. Runs once on each CPU, with
/// interrupts disabled.
///
/// `sysenter` and `syscall` then fault, no selector names a local descriptor, and no
/// address raises a debug trap.
pub(super) fn set_registers() {
    if __cpuid(1).edx & HAS_SYSENTER != 0 {
        // SAFETY: the CPU has the register. With 0 there, `sysenter` raises #GP.
        unsafe { Msr::new(IA32_SYSENTER_CS).write(0) };
    }

    if Efer::read().contains(EferFlags::SYSTEM_CALL_EXTENSIONS) {
        // SAFETY: this turns `syscall` and `sysret` off, which the kernel does not use.
        // Every other bit keeps its value.
        unsafe { Efer::update(|flags| flags.remove(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
    }

    // SAFETY: with a null selector there is no local table. The kernel uses none.
    unsafe { asm!("lldt {0:x}", in(reg) 0_u16, options(nostack, preserves_flags)) };

    // The value after a reset. The bit that is set has no meaning.
    Dr7::write_raw(DEBUG_CONTROL);
}
