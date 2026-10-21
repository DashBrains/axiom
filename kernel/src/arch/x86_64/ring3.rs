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

/// User `RFLAGS`: IF=1 and the reserved bit 1; IOPL=0; AC, NT, TF, DF clear.
const USER_RFLAGS: u64 = 0x202;

/// Register state for entering user code.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UserEntry {
    pub rip: u64,
    pub rsp: u64,
    /// Initial `rdi`, `rsi`, `rdx`, `rcx`, `r8`, `r9`; every other register
    /// starts at 0.
    pub args: [u64; 6],
}

/// A CPU exception taken while running user code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaultKind {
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
    /// The exception's vector number.
    pub(crate) const fn vector(self) -> u8 {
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
    pub(crate) const fn name(self) -> &'static str {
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
    Faulted {
        kind: FaultKind,
        rip: u64,
        /// Faulting address (`CR2`) for page faults, otherwise 0.
        address: u64,
        error: u64,
    },
}

impl UserReturn {
    /// The ABI record `wait` reports.
    pub(crate) const fn status(self) -> abi::process::ExitStatus {
        match self {
            Self::Exited(code) => abi::process::ExitStatus::Exited(code),
            Self::Faulted { kind, .. } => abi::process::ExitStatus::Faulted(kind.vector()),
        }
    }
}

/// Registers saved by `syscall_entry`, followed by the CPU's interrupt frame.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct SyscallFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl SyscallFrame {
    /// Whether the syscall came from ring 3.
    pub(crate) fn is_from_user(&self) -> bool {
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
    user::range(entry.rip, 1)?;
    user::range(entry.rsp.wrapping_sub(8), 8)?;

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
        entry.rip,
        u64::from(code_selector),
        USER_RFLAGS,
        entry.rsp,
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
    /// Faulting address (`CR2`) for page faults, otherwise 0.
    pub(super) address: u64,
    pub(super) error: u64,
}

/// Terminates the running user thread after a CPU exception taken at CPL 3.
/// No kernel code can hold a lock while ring 3 runs, so the scheduler lock is
/// free here (invariant S2); nothing is allocated (U8).
pub(super) fn contain_fault(kind: FaultKind, site: FaultSite) -> ! {
    crate::scheduler::finish_current(UserReturn::Faulted {
        kind,
        rip: site.rip,
        address: site.address,
        error: site.error,
    })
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

/// Selector of the not-present ring-3 data segment (see `gdt`).
#[cfg(feature = "test-user-negative")]
pub(crate) fn not_present_user_data() -> Option<u16> {
    gdt::not_present_user_data()
}

/// Address of the `int 0x80` entry stub, for the IDT.
pub(crate) fn syscall_entry_address() -> u64 {
    syscall_entry as unsafe extern "sysv64" fn() as usize as u64
}

extern "sysv64" fn syscall_trampoline(frame: &mut SyscallFrame) {
    crate::syscall::handle(frame);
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

/// Test programs, assembled into test kernels only and copied into a user
/// code page. Real programs are ELF images loaded from the ramdisk.
/// Position-independent; each entry is a symbol.
#[cfg(feature = "qemu-test")]
pub(crate) mod programs {
    use abi::syscall::{CLOSE, DUPLICATE, EXIT, READ, SLEEP, WRITE, YIELD};

    core::arch::global_asm!(
        ".pushsection .rodata.axiom_user_code, \"a\"",
        ".balign 16",
        ".global axiom_user_start",
        "axiom_user_start:",
        "axiom_user_hello_msg:",
        ".ascii \"hello from ring 3\\n\"",
        "axiom_user_hello_msg_end:",
        "axiom_user_got:",
        ".ascii \"got: \"",
        ".balign 16",
        // hello(console): write the message, exit(7), or exit(100 + status).
        ".global axiom_user_hello",
        "axiom_user_hello:",
        "lea rsi, [rip + axiom_user_hello_msg]",
        "lea rdx, [rip + axiom_user_hello_msg_end]",
        "sub rdx, rsi",
        "mov eax, {write}",
        "int 0x80",
        "test rax, rax",
        "jnz 2f",
        "mov edi, 7",
        "jmp 3f",
        "2:",
        "lea rdi, [rax + 100]",
        "3:",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // probe(number, a0, a1, a2): make one syscall, exit(status).
        ".global axiom_user_probe",
        "axiom_user_probe:",
        "mov rax, rdi",
        "mov rdi, rsi",
        "mov rsi, rdx",
        "mov rdx, rcx",
        "int 0x80",
        "mov rdi, rax",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // spin(iterations >= 1): busy loop in ring 3, then exit(0).
        ".global axiom_user_spin",
        "axiom_user_spin:",
        "4:",
        "dec rdi",
        "jnz 4b",
        "xor edi, edi",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        ".global axiom_user_invalid_opcode",
        "axiom_user_invalid_opcode:",
        "ud2",
        ".global axiom_user_privileged",
        "axiom_user_privileged:",
        "hlt",
        "ud2",
        ".global axiom_user_divide_by_zero",
        "axiom_user_divide_by_zero:",
        "xor ecx, ecx",
        "xor edx, edx",
        "mov eax, 1",
        "div ecx",
        "ud2",
        ".global axiom_user_bad_stack",
        "axiom_user_bad_stack:",
        "movabs rsp, 0x8000000000000000",
        "push rax",
        "ud2",
        // load_ss(selector): loads SS from `di`.
        ".global axiom_user_load_ss",
        "axiom_user_load_ss:",
        "mov ss, di",
        "ud2",
        // load(address) / store(address) / jump(address), then exit(0xdead)
        // if no fault happened.
        ".global axiom_user_load",
        "axiom_user_load:",
        "mov rax, qword ptr [rdi]",
        "jmp 5f",
        ".global axiom_user_store",
        "axiom_user_store:",
        "mov qword ptr [rdi], rax",
        "jmp 5f",
        ".global axiom_user_jump",
        "axiom_user_jump:",
        "jmp rdi",
        "5:",
        "mov edi, 0xdead",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // dup_write(console, rights): duplicate(console, rights), then write
        // the hello message through the copy; exit(write status), or
        // exit(100 + duplicate status) if duplicate failed.
        ".global axiom_user_dup_write",
        "axiom_user_dup_write:",
        "mov eax, {duplicate}",
        "int 0x80",
        "test rax, rax",
        "jnz 6f",
        "mov rdi, rdx",
        "lea rsi, [rip + axiom_user_hello_msg]",
        "lea rdx, [rip + axiom_user_hello_msg_end]",
        "sub rdx, rsi",
        "mov eax, {write}",
        "int 0x80",
        "mov rdi, rax",
        "jmp 7f",
        "6:",
        "lea rdi, [rax + 100]",
        "7:",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // close_twice(handle): close it twice, then write through it; exit
        // with the three statuses packed as first | second << 8 | write << 16.
        ".global axiom_user_close_twice",
        "axiom_user_close_twice:",
        "mov rbx, rdi",
        "mov eax, {close}",
        "int 0x80",
        "mov r12, rax",
        "mov rdi, rbx",
        "mov eax, {close}",
        "int 0x80",
        "mov r13, rax",
        "mov rdi, rbx",
        "lea rsi, [rip + axiom_user_hello_msg]",
        "mov edx, 5",
        "mov eax, {write}",
        "int 0x80",
        "mov r14, rax",
        "mov rdi, r12",
        "shl r13, 8",
        "or rdi, r13",
        "shl r14, 16",
        "or rdi, r14",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // reader(console): read until a newline (or 64 bytes), then write
        // "got: " and the bytes back; exit(byte count), or exit(100 + status).
        ".global axiom_user_reader",
        "axiom_user_reader:",
        "mov rbx, rdi",
        "sub rsp, 64",
        "xor r12d, r12d",
        "8:",
        "mov rdi, rbx",
        "lea rsi, [rsp + r12]",
        "mov edx, 64",
        "sub rdx, r12",
        "mov eax, {read}",
        "int 0x80",
        "test rax, rax",
        "jnz 9f",
        "add r12, rdx",
        "cmp r12, 64",
        "jae 10f",
        "cmp byte ptr [rsp + r12 - 1], 10",
        "jne 8b",
        "10:",
        "mov rdi, rbx",
        "lea rsi, [rip + axiom_user_got]",
        "mov edx, 5",
        "mov eax, {write}",
        "int 0x80",
        "mov rdi, rbx",
        "mov rsi, rsp",
        "mov rdx, r12",
        "mov eax, {write}",
        "int 0x80",
        "mov rdi, r12",
        "jmp 11f",
        "9:",
        "lea rdi, [rax + 100]",
        "11:",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // sleeper(ticks): sleep, then exit(sleep status).
        ".global axiom_user_sleeper",
        "axiom_user_sleeper:",
        "mov eax, {sleep}",
        "int 0x80",
        "mov rdi, rax",
        "mov eax, {exit}",
        "int 0x80",
        "ud2",
        // SIMD and x87 use: #UD and #NM while disabled for ring 3.
        ".global axiom_user_simd",
        "axiom_user_simd:",
        "xorps xmm0, xmm0",
        "ud2",
        ".global axiom_user_x87",
        "axiom_user_x87:",
        "fninit",
        "ud2",
        // proxy(mailbox): runs syscalls on request (test kernels drive it).
        // Mailbox words: 0 request sequence (written by the kernel), 1 done
        // sequence, 2 number, 3-7 rdi, rsi, rdx, r10, r8, 8 rax, 9 rdx.
        // With nothing requested, it yields.
        ".global axiom_user_proxy",
        "axiom_user_proxy:",
        "mov rbx, rdi",
        "12:",
        "mov rax, [rbx]",
        "cmp rax, [rbx + 8]",
        "jne 13f",
        "mov eax, {yield_}",
        "int 0x80",
        "jmp 12b",
        "13:",
        "mov rax, [rbx + 16]",
        "mov rdi, [rbx + 24]",
        "mov rsi, [rbx + 32]",
        "mov rdx, [rbx + 40]",
        "mov r10, [rbx + 48]",
        "mov r8, [rbx + 56]",
        "int 0x80",
        "mov [rbx + 64], rax",
        "mov [rbx + 72], rdx",
        "mov rax, [rbx]",
        "mov [rbx + 8], rax",
        "jmp 12b",
        ".global axiom_user_end",
        "axiom_user_end:",
        ".popsection",
        write = const WRITE,
        exit = const EXIT,
        close = const CLOSE,
        duplicate = const DUPLICATE,
        read = const READ,
        sleep = const SLEEP,
        yield_ = const YIELD,
    );

    unsafe extern "C" {
        static axiom_user_start: u8;
        static axiom_user_end: u8;
        static axiom_user_hello: u8;
        static axiom_user_probe: u8;
        static axiom_user_spin: u8;
        static axiom_user_invalid_opcode: u8;
        static axiom_user_privileged: u8;
        static axiom_user_divide_by_zero: u8;
        static axiom_user_bad_stack: u8;
        static axiom_user_load_ss: u8;
        static axiom_user_dup_write: u8;
        static axiom_user_close_twice: u8;
        static axiom_user_reader: u8;
        static axiom_user_sleeper: u8;
        static axiom_user_simd: u8;
        static axiom_user_x87: u8;
        static axiom_user_proxy: u8;
        static axiom_user_load: u8;
        static axiom_user_store: u8;
        static axiom_user_jump: u8;
    }

    /// An entry point in the program image.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Program {
        /// `hello(console)`: writes "hello from ring 3", exits 7.
        Hello,
        /// `probe(number, a0, a1, a2)`: one syscall, exits with its status.
        Probe,
        /// `spin(iterations)`: loops in ring 3, exits 0.
        Spin,
        InvalidOpcode,
        /// Executes `hlt` (#GP in ring 3).
        Privileged,
        DivideByZero,
        /// Pushes onto a non-canonical stack: #SS on hardware, #GP under
        /// QEMU TCG.
        BadStack,
        /// Loads SS with the selector in `rdi`.
        LoadSs,
        /// `dup_write(console, rights)`: duplicate, then write through the copy.
        DupWrite,
        /// `close_twice(handle)`: close twice, then write; packed statuses.
        CloseTwice,
        /// `reader(console)`: read a line, echo it as "got: …", exit(count).
        Reader,
        /// `sleeper(ticks)`: sleep, then exit(status).
        Sleeper,
        /// Executes an SSE instruction (#UD while SIMD is disabled).
        Simd,
        /// Executes an x87 instruction (#NM while SIMD is disabled).
        X87,
        /// `proxy(mailbox)`: makes the syscalls the kernel posts to the
        /// mailbox page, forever.
        Proxy,
        /// Reads 8 bytes at the address in `rdi`.
        Load,
        /// Writes 8 bytes at the address in `rdi`.
        Store,
        /// Jumps to the address in `rdi`.
        Jump,
    }

    /// The whole program image.
    pub(crate) fn image() -> &'static [u8] {
        let start = &raw const axiom_user_start;
        let end = &raw const axiom_user_end;
        // SAFETY: the two symbols delimit the bytes emitted by the
        // `global_asm!` block above, in this binary's read-only data.
        unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
    }

    /// Offset of `program`'s entry point from the start of the image.
    pub(crate) fn offset(program: Program) -> u64 {
        let symbol = match program {
            Program::Hello => &raw const axiom_user_hello,
            Program::Probe => &raw const axiom_user_probe,
            Program::Spin => &raw const axiom_user_spin,
            Program::InvalidOpcode => &raw const axiom_user_invalid_opcode,
            Program::Privileged => &raw const axiom_user_privileged,
            Program::DivideByZero => &raw const axiom_user_divide_by_zero,
            Program::BadStack => &raw const axiom_user_bad_stack,
            Program::LoadSs => &raw const axiom_user_load_ss,
            Program::DupWrite => &raw const axiom_user_dup_write,
            Program::CloseTwice => &raw const axiom_user_close_twice,
            Program::Reader => &raw const axiom_user_reader,
            Program::Sleeper => &raw const axiom_user_sleeper,
            Program::Simd => &raw const axiom_user_simd,
            Program::X87 => &raw const axiom_user_x87,
            Program::Proxy => &raw const axiom_user_proxy,
            Program::Load => &raw const axiom_user_load,
            Program::Store => &raw const axiom_user_store,
            Program::Jump => &raw const axiom_user_jump,
        };
        (symbol as usize - &raw const axiom_user_start as usize) as u64
    }
}
