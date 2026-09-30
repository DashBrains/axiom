//! Ring-3 entry and exit, the `int 0x80` entry stub, and contained user
//! faults (ADR 0009; invariants U4, U5, U8).
//!
//! `enter` saves the kernel's callee-saved registers, `RFLAGS`, and stack
//! pointer, then `iretq`s to user code. Leaving ring 3 for good (`exit`, or a
//! fault) runs `resume_kernel` from the ring-0 entry stack, which restores
//! that saved state and returns from `enter`. Syscalls that do not end the
//! program return to user code through the entry stub's `iretq`.

use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use abi::AxiomError;
use abi::user;
use x86_64::registers::control::{Cr4, Cr4Flags};

use super::gdt;

/// User `RFLAGS`: IF=1 and the reserved bit 1; IOPL=0; AC, NT, TF, DF clear.
const USER_RFLAGS: u64 = 0x202;

/// Register state for entering user code.
#[derive(Debug, Clone, Copy)]
pub struct UserEntry {
    pub rip: u64,
    pub rsp: u64,
    /// Initial `rdi`, `rsi`, `rdx`, `rcx`; every other register starts at 0.
    pub args: [u64; 4],
}

/// A CPU exception taken while running user code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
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
    const ALL: [Self; 14] = [
        Self::DivideError,
        Self::Debug,
        Self::Overflow,
        Self::BoundRange,
        Self::InvalidOpcode,
        Self::DeviceNotAvailable,
        Self::InvalidTss,
        Self::SegmentNotPresent,
        Self::StackSegment,
        Self::GeneralProtection,
        Self::PageFault,
        Self::X87FloatingPoint,
        Self::AlignmentCheck,
        Self::SimdFloatingPoint,
    ];
}

/// How a user program left ring 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserReturn {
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

/// Registers saved by `syscall_entry`, followed by the CPU's interrupt frame.
#[repr(C)]
#[derive(Debug)]
pub struct SyscallFrame {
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
    pub fn is_from_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

/// Layout read by `enter_user_asm`; field offsets are fixed below.
#[repr(C)]
struct EntryFrame {
    rip: u64,    // 0
    rsp: u64,    // 8
    cs: u64,     // 16
    ss: u64,     // 24
    rflags: u64, // 32
    rdi: u64,    // 40
    rsi: u64,    // 48
    rdx: u64,    // 56
    rcx: u64,    // 64
}

/// Kernel stack pointer saved by `enter_user_asm`, restored by
/// `resume_kernel`. Accessed only from assembly.
static mut RESUME_RSP: u64 = 0;

/// Set while a user program runs (one at a time; invariant U5).
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// 0 = exited; otherwise 1 + index into `FaultKind::ALL`.
static RESULT_KIND: AtomicU64 = AtomicU64::new(0);
static RESULT_VALUE: AtomicU64 = AtomicU64::new(0);
static RESULT_RIP: AtomicU64 = AtomicU64::new(0);
static RESULT_ADDRESS: AtomicU64 = AtomicU64::new(0);

/// Runs user code until it exits or faults.
///
/// The caller must hold no lock (invariant U5): user code, and the syscalls
/// and faults it causes, run while the caller is suspended.
pub fn enter(entry: &UserEntry) -> Result<UserReturn, AxiomError> {
    let (code_selector, data_selector) = gdt::user_selectors().ok_or(AxiomError::Busy)?;
    user::range(entry.rip, 1)?;
    user::range(entry.rsp.wrapping_sub(8), 8)?;
    if ACTIVE.swap(true, Ordering::AcqRel) {
        return Err(AxiomError::Busy);
    }
    RESULT_KIND.store(0, Ordering::Relaxed);
    RESULT_VALUE.store(0, Ordering::Relaxed);
    RESULT_RIP.store(0, Ordering::Relaxed);
    RESULT_ADDRESS.store(0, Ordering::Relaxed);

    let frame = EntryFrame {
        rip: entry.rip,
        rsp: entry.rsp,
        cs: u64::from(code_selector),
        ss: u64::from(data_selector),
        rflags: USER_RFLAGS,
        rdi: entry.args[0],
        rsi: entry.args[1],
        rdx: entry.args[2],
        rcx: entry.args[3],
    };
    // SAFETY: the selectors are the GDT's ring-3 segments and `rip`/`rsp`
    // lie in the user window, so the `iretq` enters ring 3 without granting
    // privilege (U4). `RSP0` was set by `usermode::init` before any entry.
    // The stub saves this stack and callee-saved registers, and control
    // comes back here only through `resume_kernel`, which restores them.
    unsafe { enter_user_asm(&frame) };
    ACTIVE.store(false, Ordering::Release);

    let kind = RESULT_KIND.load(Ordering::Acquire);
    let value = RESULT_VALUE.load(Ordering::Relaxed);
    Ok(match kind.checked_sub(1) {
        None => UserReturn::Exited(value),
        Some(index) => UserReturn::Faulted {
            kind: FaultKind::ALL
                .get(index as usize)
                .copied()
                .unwrap_or(FaultKind::GeneralProtection),
            rip: RESULT_RIP.load(Ordering::Relaxed),
            address: RESULT_ADDRESS.load(Ordering::Relaxed),
            error: value,
        },
    })
}

/// Ends the running user program with `code` and returns from `enter`.
/// Called by the `exit` syscall.
pub fn exit_to_kernel(code: u64) -> ! {
    RESULT_VALUE.store(code, Ordering::Relaxed);
    RESULT_KIND.store(0, Ordering::Release);
    resume()
}

/// Terminates the running user program after a CPU exception taken at
/// CPL 3. Lock-free and allocation-free (invariant U8).
pub fn contain_fault(kind: FaultKind, rip: u64, address: u64, error: u64) -> ! {
    let index = FaultKind::ALL
        .iter()
        .position(|candidate| *candidate == kind)
        .unwrap_or(0);
    RESULT_RIP.store(rip, Ordering::Relaxed);
    RESULT_ADDRESS.store(address, Ordering::Relaxed);
    RESULT_VALUE.store(error, Ordering::Relaxed);
    RESULT_KIND.store(index as u64 + 1, Ordering::Release);
    resume()
}

fn resume() -> ! {
    if !ACTIVE.load(Ordering::Acquire) {
        panic!("ring-3 exit with no user program running");
    }
    // SAFETY: a user program is running, so `enter` saved `RESUME_RSP` and
    // its frame is still live on the suspended kernel stack; nothing on the
    // ring-0 entry stack we abandon is referenced afterwards.
    unsafe { resume_kernel() }
}

/// Copies validated user memory into `destination`.
///
/// # Safety
///
/// `[source, source + destination.len())` must lie in the user window and be
/// mapped user-readable, and stay mapped for the duration (U6, U7).
pub unsafe fn copy_from_user(source: u64, destination: &mut [u8]) {
    let smap = Cr4::read().contains(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION);
    // SAFETY: `stac`/`clac` only toggle RFLAGS.AC, and exist when SMAP is
    // enabled; the copy reads the validated user range (caller contract) into
    // a disjoint kernel buffer.
    unsafe {
        if smap {
            core::arch::asm!("stac", options(nomem, nostack));
        }
        core::ptr::copy_nonoverlapping(
            core::ptr::with_exposed_provenance::<u8>(source as usize),
            destination.as_mut_ptr(),
            destination.len(),
        );
        if smap {
            core::arch::asm!("clac", options(nomem, nostack));
        }
    }
}

/// Selector of the not-present ring-3 data segment (see `gdt`).
#[cfg(feature = "test-user-negative")]
pub fn not_present_user_data() -> Option<u16> {
    gdt::not_present_user_data()
}

/// Address of the `int 0x80` entry stub, for the IDT.
pub fn syscall_entry_address() -> u64 {
    syscall_entry as unsafe extern "sysv64" fn() as usize as u64
}

extern "sysv64" fn syscall_trampoline(frame: &mut SyscallFrame) {
    crate::usermode::syscall(frame);
}

/// Saves the kernel context and `iretq`s into ring 3 using `EntryFrame`.
#[unsafe(naked)]
unsafe extern "sysv64" fn enter_user_asm(frame: *const EntryFrame) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "pushfq",
        "mov [rip + {resume}], rsp",
        "push qword ptr [rdi + 24]",
        "push qword ptr [rdi + 8]",
        "push qword ptr [rdi + 32]",
        "push qword ptr [rdi + 16]",
        "push qword ptr [rdi + 0]",
        "mov rsi, [rdi + 48]",
        "mov rdx, [rdi + 56]",
        "mov rcx, [rdi + 64]",
        "mov rdi, [rdi + 40]",
        "xor eax, eax",
        "xor ebx, ebx",
        "xor ebp, ebp",
        "xor r8d, r8d",
        "xor r9d, r9d",
        "xor r10d, r10d",
        "xor r11d, r11d",
        "xor r12d, r12d",
        "xor r13d, r13d",
        "xor r14d, r14d",
        "xor r15d, r15d",
        "iretq",
        resume = sym RESUME_RSP,
    )
}

/// Restores the context saved by `enter_user_asm` and returns from it.
#[unsafe(naked)]
unsafe extern "sysv64" fn resume_kernel() -> ! {
    naked_asm!(
        "mov rsp, [rip + {resume}]",
        "popfq",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        resume = sym RESUME_RSP,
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
/// code page. Real programs are ELF images loaded from the ramdisk (M8).
/// Position-independent; each entry is a symbol.
#[cfg(feature = "qemu-test")]
pub mod programs {
    use abi::syscall::{CLOSE, DUPLICATE, EXIT, WRITE};

    core::arch::global_asm!(
        ".pushsection .rodata.axiom_user_code, \"a\"",
        ".balign 16",
        ".global axiom_user_start",
        "axiom_user_start:",
        "axiom_user_hello_msg:",
        ".ascii \"hello from ring 3\\n\"",
        "axiom_user_hello_msg_end:",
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
        ".global axiom_user_end",
        "axiom_user_end:",
        ".popsection",
        write = const WRITE,
        exit = const EXIT,
        close = const CLOSE,
        duplicate = const DUPLICATE,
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
        static axiom_user_load: u8;
        static axiom_user_store: u8;
        static axiom_user_jump: u8;
    }

    /// An entry point in the program image.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Program {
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
        /// Reads 8 bytes at the address in `rdi`.
        Load,
        /// Writes 8 bytes at the address in `rdi`.
        Store,
        /// Jumps to the address in `rdi`.
        Jump,
    }

    /// The whole program image.
    pub fn image() -> &'static [u8] {
        let start = &raw const axiom_user_start;
        let end = &raw const axiom_user_end;
        // SAFETY: the two symbols delimit the bytes emitted by the
        // `global_asm!` block above, in this binary's read-only data.
        unsafe { core::slice::from_raw_parts(start, end as usize - start as usize) }
    }

    /// Offset of `program`'s entry point from the start of the image.
    pub fn offset(program: Program) -> u64 {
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
            Program::Load => &raw const axiom_user_load,
            Program::Store => &raw const axiom_user_store,
            Program::Jump => &raw const axiom_user_jump,
        };
        (symbol as usize - &raw const axiom_user_start as usize) as u64
    }
}
