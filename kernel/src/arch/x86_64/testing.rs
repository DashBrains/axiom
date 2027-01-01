//! Platform fixtures and termination for QEMU test images.

#[cfg(feature = "test-cpu-data")]
pub(crate) mod cpu_data;
#[cfg(feature = "test-exceptions")]
pub(crate) mod exceptions;
pub(crate) mod programs;
#[cfg(feature = "test-tickets-stop")]
pub(crate) mod tickets_stop;
#[cfg(feature = "test-fpu-preempt")]
pub(crate) mod vector;

#[cfg(feature = "test-performance")]
pub(super) fn tag_performance_cpu(cpu: cpu_state::CpuIndex) {
    use core::arch::x86_64::__cpuid;
    use x86_64::registers::model_specific::Msr;

    const IA32_TSC_AUX: u32 = 0xc000_0103;
    if __cpuid(0x8000_0000).eax >= 0x8000_0001 && __cpuid(0x8000_0001).edx & (1 << 27) != 0 {
        // SAFETY: RDTSCP support includes IA32_TSC_AUX. This writes the current
        // CPU's index before the test image schedules any user program here.
        unsafe { Msr::new(IA32_TSC_AUX).write(cpu.get() as u64) };
    }
}

#[cfg(feature = "test-performance")]
pub(crate) fn performance_cpus() -> usize {
    1 + cpu_state::CpuIndex::all()
        .skip(1)
        .filter(|&cpu| super::cpu_start::test_cpu_is_up(cpu))
        .count()
}

#[cfg(any(
    feature = "test-limits",
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-smp-files",
    feature = "test-udev-negative"
))]
pub(crate) fn apic_id(cpu: cpu_state::CpuIndex) -> Option<u8> {
    super::cpu_start::test_apic_id(cpu)
}

#[cfg(any(feature = "test-smp-unmap", feature = "test-udev-negative"))]
pub(crate) fn enable_test_scheduling() {
    super::cpu_start::enable_test_scheduling();
}

#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
pub(crate) fn verify_interrupt_timer() {
    super::interrupts::verify_timer();
}

/// The access that a page fault of a program needed, by its raw error code. `None` if it
/// ends the program without a look at the page tables.
#[cfg(feature = "test-smp-unmap")]
pub(crate) const fn needed_access(error: u64) -> Option<abi::memory::Permissions> {
    super::interrupts::needed_access(error)
}

/// Lets every interrupt handler that returns run once, on this CPU. Returns their
/// vectors.
#[cfg(all(feature = "test-smp-lock", debug_assertions))]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(crate) fn enter_each_handler() -> [u8; 6] {
    let binding = super::message_interrupts::message_interrupt().expect("a free vector");
    let device = u8::try_from(binding.message().data).expect("a vector");
    super::interrupts::enter_each_handler(device)
}

/// Sends a message on a vector that no device has had, and waits until this CPU has
/// taken it.
#[cfg(feature = "test-smp-lock")]
pub(crate) fn take_message_without_owner() {
    super::interrupts::enter_handler_of(super::message_interrupts::LAST);
}

/// Sends a message of a device source to this CPU, as its device would. The handler runs
/// once interrupts are on.
#[cfg(feature = "device-hooks")]
pub(crate) fn send_message(source: super::message_interrupts::InterruptSource) {
    super::interrupts::send_to_self(source.vector());
}

/// Counts a message of a device source, as the handler of another CPU would. It wakes
/// nobody.
#[cfg(any(
    feature = "test-smp-ipc",
    feature = "test-udev-driver",
    feature = "test-udev-set"
))]
pub(crate) fn count_message(source: super::message_interrupts::InterruptSource) {
    let had_interrupts = super::interrupts_enabled();
    super::disable_interrupts();
    let is_known = super::message_interrupts::deliver(source.vector());
    if had_interrupts {
        super::enable_interrupts();
    }
    assert!(is_known, "a device has the vector");
}

/// The time stamp counter, which programs can read too.
#[cfg(feature = "test-udev-driver")]
pub(crate) fn time_stamp() -> u64 {
    // SAFETY: every x86-64 CPU has the counter.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// An interrupt that ends a halt, and whose handler wakes nobody.
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn interrupt_self() {
    super::interrupts::send_to_self(super::interrupts::ERROR_VECTOR);
}

/// The interrupt of the serial port, without a byte in the port.
#[cfg(any(feature = "test-smp-ipc", feature = "test-serial-input"))]
pub(crate) fn serial_interrupt() {
    super::interrupts::send_to_self(super::interrupts::COM1_VECTOR);
}

/// Runs `work` without timer interrupts. The one before it can be pending no more.
#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-files",
    feature = "test-smp-ipc",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
pub(crate) fn with_timer_stopped<R>(work: impl FnOnce() -> R) -> R {
    super::interrupts::stop_timer();
    let result = work();
    super::interrupts::resume_timer();
    result
}

#[cfg(feature = "test-smp-unmap")]
pub(crate) fn stop_test_timer() {
    super::interrupts::stop_timer();
}

#[cfg(feature = "test-smp-unmap")]
pub(crate) fn resume_test_timer() {
    super::interrupts::resume_timer();
}

/// Address outside the user window for buffer and ELF validation cases.
#[cfg(any(
    feature = "test-clock",
    feature = "test-elf-malformed",
    feature = "test-fs-negative",
    feature = "test-ipc",
    feature = "test-mem-negative",
    feature = "test-sched",
    feature = "test-spawn"
))]
pub(crate) const KERNEL_TEST_ADDRESS: u64 = 0xffff_8000_0000_0000;

/// HPET register range on the QEMU q35 machine.
#[cfg(feature = "test-memory")]
pub(crate) const DEVICE_TEST_ADDRESS: u64 = 0xfed0_0000;

pub(crate) use super::qemu::{ExitCode, exit};
#[cfg(feature = "test-user-negative")]
use super::user::FaultKind;
#[cfg(feature = "test-user-negative")]
use crate::process::UserReturn;
#[cfg(any(
    feature = "test-fpu-preempt",
    feature = "test-exceptions",
    feature = "test-sched",
    feature = "test-user-negative"
))]
use programs::Program;

/// Programs that calculate with SSE2 and with x87, and their results.
#[cfg(feature = "test-sched")]
pub(crate) const VECTOR_PROGRAMS: [(Program, u64); 2] = [(Program::Simd, 7), (Program::X87, 2)];

/// Programs with an instruction that the kernel keeps off for all of them.
#[cfg(any(feature = "test-fpu-preempt", feature = "test-sched"))]
pub(crate) const REFUSED_VECTOR_PROGRAMS: [Program; 3] =
    [Program::Avx, Program::Xgetbv, Program::ReadBase];

#[cfg(feature = "test-user-negative")]
pub(crate) const INVALID_STACK: Program = Program::BadStack;

#[cfg(feature = "test-user-negative")]
pub(crate) struct InstructionFault {
    pub program: Program,
    pub argument: u64,
    pub label: &'static str,
    expected: FaultKind,
}

#[cfg(feature = "test-user-negative")]
impl InstructionFault {
    pub(crate) fn check(&self, result: Result<UserReturn, abi::AxiomError>) {
        match result {
            Ok(UserReturn::Fault(fault)) => assert_eq!(fault.machine_kind(), self.expected),
            other => panic!("expected {:?}, got {other:?}", self.expected),
        }
    }
}

#[cfg(feature = "test-user-negative")]
#[expect(
    clippy::expect_used,
    reason = "the not-present test segment is required for this case"
)]
pub(crate) fn instruction_faults() -> [InstructionFault; 4] {
    let selector = super::gdt::not_present_user_data().expect("test segment");
    [
        InstructionFault {
            program: Program::InvalidInstruction,
            argument: 0,
            label: "#UD contained",
            expected: FaultKind::InvalidOpcode,
        },
        InstructionFault {
            program: Program::Privileged,
            argument: 0,
            label: "#GP (privileged instruction) contained",
            expected: FaultKind::GeneralProtection,
        },
        InstructionFault {
            program: Program::DivideByZero,
            argument: 0,
            label: "#DE contained",
            expected: FaultKind::DivideError,
        },
        InstructionFault {
            program: Program::LoadSs,
            argument: u64::from(selector),
            label: "#SS (not-present stack segment) contained",
            expected: FaultKind::StackSegment,
        },
    ]
}

/// Executes `int3`; the breakpoint handler reports it and returns here.
#[cfg(any(feature = "test-breakpoint", feature = "test-serial-input"))]
pub(crate) fn breakpoint() {
    x86_64::instructions::interrupts::int3();
}

/// Reads from an unmapped virtual address. Never returns: the page-fault
/// handler is fatal.
#[cfg(feature = "test-page-fault")]
pub(crate) fn page_fault() -> ! {
    let addr = 0xdeadbeef000_u64;

    // SAFETY: the load targets an unmapped page, so it faults before any
    // memory is read; the page-fault handler never returns, so execution does
    // not continue past this point with an undefined destination register.
    unsafe {
        core::arch::asm!(
            "mov {tmp}, qword ptr [{addr}]",
            addr = in(reg) addr,
            tmp = out(reg) _,
            options(nostack, readonly)
        );
    }
    unreachable!("read of unmapped address {addr:#x} did not fault");
}

/// Recurses until the kernel stack runs into its guard page. The CPU cannot
/// push the page-fault frame on the exhausted stack, so this raises a double
/// fault, which runs on its IST stack.
#[cfg(feature = "test-double-fault")]
pub(crate) fn overflow_stack() -> ! {
    #[expect(unconditional_recursion, reason = "the test is the stack overflow")]
    fn recurse(depth: u64) -> u64 {
        let frame = core::hint::black_box([depth; 32]);
        recurse(depth + 1) + frame[0]
    }
    recurse(0);
    unreachable!("stack overflow did not fault");
}

/// Asks the scheduler's switch for a root that is not frame-aligned. Never
/// returns: `switch_root` panics on it (P7).
#[cfg(feature = "test-bad-root")]
pub(crate) fn activate_bad_root() -> ! {
    // SAFETY: the root is not frame-aligned, so `switch_root` refuses it
    // before writing CR3.
    unsafe { super::switch_address_space(super::cpu_index(), 0x1001) };
    unreachable!("switch_root returned from a root that is not a frame");
}

#[cfg(any(feature = "test-udev-negative", feature = "test-udev-restart"))]
pub(crate) use super::gdt::bitmap_layout;

#[cfg(feature = "test-udev-negative")]
pub(crate) fn shared_bitmap_byte() -> [u8; 2] {
    super::gdt::probe_shared_bitmap_byte()
}

#[cfg(feature = "test-udev-restart")]
pub(crate) fn load_reboot_bitmap(range: super::PortRange) {
    let ranges = core::array::from_fn(|index| (index == 0).then_some(range));
    super::restore_ports(super::cpu_index(), ranges);
}

#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
pub(crate) fn serial_loopback(byte: u8) {
    super::serial::testing::queue_loopback_byte(byte);
}

#[cfg(feature = "test-serial-input")]
pub(crate) use super::serial::testing as serial_test;

#[cfg(any(
    feature = "test-delegate-smp",
    feature = "test-futex",
    feature = "test-linux-stop",
    feature = "test-tickets-stop",
    feature = "test-timers",
    feature = "test-udev-set"
))]
pub(crate) fn cpu_is_up(cpu: cpu_state::CpuIndex) -> bool {
    super::cpu_start::test_cpu_is_up(cpu)
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn serial_panic_boot() -> bool {
    cpu_state::CpuIndex::new(2).is_some_and(super::cpu_start::test_cpu_is_up)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_ready() -> bool {
    super::without_interrupts(super::serial::testing::receive_ready)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_error() {
    super::serial::testing::keep_test_errors();
}

#[cfg(feature = "test-udev-negative")]
pub(crate) use super::gdt::test_port_open;

#[cfg(feature = "test-udev-negative")]
pub(crate) fn read_disk_port(port: u16) -> u32 {
    // SAFETY: the fixture supplies the allocated BAR of the running test disk.
    unsafe { x86_64::instructions::port::Port::<u32>::new(port).read() }
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn check_serial_return() {
    super::serial::testing::CHECK_RETURN.store(true, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn is_port_fault(fault: super::user::UserFault) -> bool {
    fault.class == crate::arch::FaultClass::Protection
        && fault.wait_status() == abi::process::ExitStatus::Faulted(13)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_claim_fixture(byte: Option<u8>) {
    let fixture = byte.map_or(1, |byte| u16::from_le_bytes([byte, 1]));
    super::serial::testing::TEST_CLAIM.store(fixture, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_rearm_fixture(first: u8, second: u8) {
    super::without_interrupts(|| {
        assert!(super::serial::testing::test_receive_irq_enabled());
        super::serial::testing::queue_loopback_byte(first);
        super::serial::testing::queue_loopback_byte(second);
        super::serial::testing::TEST_REARM.store(true, core::sync::atomic::Ordering::Relaxed);
    });
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_restore_irq() {
    super::without_interrupts(super::serial::testing::restore_test_receive_irq);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_rearmed() -> bool {
    super::without_interrupts(super::serial::testing::test_receive_rearmed)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_output_with_errors(output: impl FnOnce()) {
    super::serial::testing::with_test_status_errors(output);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn is_follow_port_fault(fault: super::user::UserFault) -> bool {
    is_port_fault(fault)
        && fault.instruction_pointer
            == crate::process::usermode::CODE_BASE + programs::follow_port_offset()
}

#[cfg(feature = "test-exceptions")]
pub(crate) fn invalid_fault_registers(
    saved: super::user::Registers,
    end: u64,
) -> [super::user::Registers; 3] {
    use super::user::Registers;

    [
        resume_at(saved, end + 1),
        Registers {
            fs_base: end,
            ..saved
        },
        Registers {
            gs_base: end,
            ..saved
        },
    ]
}

#[cfg(feature = "test-exceptions")]
pub(crate) const fn resume_at(
    saved: super::user::Registers,
    address: u64,
) -> super::user::Registers {
    super::user::Registers {
        rip: address,
        ..saved
    }
}

#[cfg(feature = "test-exceptions")]
pub(crate) fn fault_exit(saved: super::user::Registers, code: u64) -> super::user::Registers {
    super::user::Registers {
        rip: crate::process::usermode::CODE_BASE + programs::offset(Program::Probe),
        rdi: abi::syscall::EXIT,
        rsi: code,
        ..saved
    }
}

#[cfg(feature = "test-exceptions")]
const SINGLE_STEP_AND_ID: u64 = (1 << 8) | (1 << 21);

#[cfg(feature = "test-exceptions")]
pub(crate) fn fault_single_step(
    saved: super::user::Registers,
    code: u64,
) -> super::user::Registers {
    let mut exit = fault_exit(saved, code);
    exit.rflags |= SINGLE_STEP_AND_ID;
    exit
}

#[cfg(feature = "test-exceptions")]
pub(crate) const fn has_single_step_flags(saved: &super::user::Registers) -> bool {
    saved.rflags & SINGLE_STEP_AND_ID == SINGLE_STEP_AND_ID
}

#[cfg(feature = "test-exceptions")]
pub(crate) fn fault_exit_with_stack(
    saved: super::user::Registers,
    code: u64,
    stack: u64,
) -> super::user::Registers {
    let mut exit = fault_exit(saved, code);
    exit.rflags &= !(1 << 8);
    exit.rsp = stack;
    exit
}

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const fn foreign_registers(entry: u64, stack: u64) -> super::user::Registers {
    super::user::Registers {
        rax: 0,
        rbx: 0,
        rcx: 0,
        rdx: 0,
        rsi: 0,
        rdi: 0,
        rbp: 0,
        rsp: stack,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        rip: entry,
        rflags: 0x202,
        fs_base: 0,
        gs_base: 0,
    }
}

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const fn instruction_pointer(saved: &super::user::Registers) -> u64 {
    saved.rip
}

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const fn with_instruction_pointer(
    saved: super::user::Registers,
    address: u64,
) -> super::user::Registers {
    super::user::Registers {
        rip: address,
        ..saved
    }
}

/// Loops on `int 0x80` (`int 0x80; jmp -4`).
#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const FOREIGN_SYSCALL_LOOP: &[u8] = &[0xcd, 0x80, 0xeb, 0xfc];

/// Loops on `syscall` (`syscall; jmp -4`).
#[cfg(feature = "test-tickets")]
pub(crate) const FOREIGN_SYSCALL_INSTR_LOOP: &[u8] = &[0x0f, 0x05, 0xeb, 0xfc];

#[cfg(feature = "test-tickets")]
pub(crate) fn entry_stack_counts() -> (u64, u64) {
    super::entry::entry_stack_counts()
}

/// Expected state of one foreign thread taking a `syscall` turn.
#[cfg(feature = "test-tickets")]
#[derive(Clone, Copy)]
pub(crate) struct ForeignSyscallTurn {
    pub(crate) entry: u64,
    pub(crate) stack: u64,
    pub(crate) tag: u64,
    pub(crate) bases: (u64, u64),
}

/// Builds distinct per-thread registers with `AC` and `DF` set for alternating
/// foreign `syscall` turns.
#[cfg(feature = "test-tickets")]
pub(crate) const fn thread_syscall_registers(turn: ForeignSyscallTurn) -> super::user::Registers {
    // IF (0x200) | always-1 (0x2) | DF (0x400) | AC (0x40000)
    const FLAGS: u64 = 0x4_0602;
    let ForeignSyscallTurn {
        entry,
        stack,
        tag,
        bases,
    } = turn;
    super::user::Registers {
        rax: tag,
        rbx: tag ^ 0x1111_0000_0000_0001,
        rcx: 0,
        rdx: tag ^ 0x2222_0000_0000_0002,
        rsi: tag ^ 0x3333_0000_0000_0003,
        rdi: tag ^ 0x4444_0000_0000_0004,
        rbp: tag ^ 0x5555_0000_0000_0005,
        rsp: stack,
        r8: tag ^ 0x6666_0000_0000_0006,
        r9: tag ^ 0x7777_0000_0000_0007,
        r10: tag ^ 0x8888_0000_0000_0008,
        r11: 0,
        r12: tag ^ 0x9999_0000_0000_0009,
        r13: tag ^ 0xaaaa_0000_0000_000a,
        r14: tag ^ 0xbbbb_0000_0000_000b,
        r15: tag ^ 0xcccc_0000_0000_000c,
        rip: entry,
        rflags: FLAGS,
        fs_base: bases.0,
        gs_base: bases.1,
    }
}

#[cfg(feature = "test-tickets")]
pub(crate) fn verify_thread_syscall_registers(
    saved: &super::user::Registers,
    expected_rip: u64,
    turn: ForeignSyscallTurn,
) {
    const FLAGS: u64 = 0x4_0602;
    let ForeignSyscallTurn {
        stack, tag, bases, ..
    } = turn;
    assert_eq!(saved.rip, expected_rip);
    assert_eq!(saved.rcx, expected_rip);
    assert_eq!(saved.rsp, stack);
    assert_eq!(saved.r11 & FLAGS, FLAGS);
    assert_eq!(saved.rflags & FLAGS, FLAGS);
    assert_eq!((saved.fs_base, saved.gs_base), bases);
    assert_eq!(saved.rax, tag);
    assert_eq!(saved.rbx, tag ^ 0x1111_0000_0000_0001);
    assert_eq!(saved.rdx, tag ^ 0x2222_0000_0000_0002);
    assert_eq!(saved.rsi, tag ^ 0x3333_0000_0000_0003);
    assert_eq!(saved.rdi, tag ^ 0x4444_0000_0000_0004);
    assert_eq!(saved.rbp, tag ^ 0x5555_0000_0000_0005);
    assert_eq!(saved.r8, tag ^ 0x6666_0000_0000_0006);
    assert_eq!(saved.r9, tag ^ 0x7777_0000_0000_0007);
    assert_eq!(saved.r10, tag ^ 0x8888_0000_0000_0008);
    assert_eq!(saved.r12, tag ^ 0x9999_0000_0000_0009);
    assert_eq!(saved.r13, tag ^ 0xaaaa_0000_0000_000a);
    assert_eq!(saved.r14, tag ^ 0xbbbb_0000_0000_000b);
    assert_eq!(saved.r15, tag ^ 0xcccc_0000_0000_000c);
}

/// Jumps to the address in `rax` (`jmp rax`).
#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const FOREIGN_JUMP_TARGET: &[u8] = &[0xff, 0xe0];

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) const fn with_jump_target(
    saved: super::user::Registers,
    entry: u64,
    target: u64,
) -> super::user::Registers {
    super::user::Registers {
        rip: entry,
        rax: target,
        ..saved
    }
}

#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn invalid_bases(
    saved: super::user::Registers,
    end: u64,
) -> [super::user::Registers; 2] {
    [
        super::user::Registers {
            fs_base: end,
            ..saved
        },
        super::user::Registers {
            gs_base: end,
            ..saved
        },
    ]
}

#[cfg(feature = "test-tickets-negative")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrapKind {
    Syscall,
    Int80,
    Sysenter,
    Int3,
    Int1,
    OtherInt,
    FarCall,
}

#[cfg(feature = "test-tickets-negative")]
impl TrapKind {
    pub(crate) const ALL: [Self; 7] = [
        Self::Syscall,
        Self::Int80,
        Self::Sysenter,
        Self::Int3,
        Self::Int1,
        Self::OtherInt,
        Self::FarCall,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Syscall => "syscall",
            Self::Int80 => "int 0x80",
            Self::Sysenter => "sysenter",
            Self::Int3 => "int3",
            Self::Int1 => "int1",
            Self::OtherInt => "int 0x81",
            Self::FarCall => "far call",
        }
    }

    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Syscall => &[0x0f, 0x05],
            Self::Int80 => &[0xcd, 0x80],
            Self::Sysenter => &[0x0f, 0x34],
            Self::Int3 => &[0xcc],
            Self::Int1 => &[0xf1],
            Self::OtherInt => &[0xcd, 0x81],
            // `call far [rip - 16]` -> reads 10-byte far pointer 10 bytes before the instruction.
            Self::FarCall => &[0xff, 0x1d, 0xf0, 0xff, 0xff, 0xff],
        }
    }
}

#[cfg(feature = "test-tickets-negative")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrapMode {
    Flags,
    MovSs,
    LastBytes,
}

/// Builds a 4 KiB code page for `kind` in `mode` mapped ending at `page_end`.
/// Returns `(page, entry_address, trap_address, next_address)`.
#[cfg(feature = "test-tickets-negative")]
#[expect(
    clippy::indexing_slicing,
    reason = "QEMU test helper builds a fixed 4 KiB code page"
)]
pub(crate) fn build_trap_page(
    kind: TrapKind,
    mode: TrapMode,
    page_end: u64,
) -> ([u8; 4096], u64, u64, u64) {
    // 10-byte far pointer: offset 0x1000, selector 0x0028 (invalid ring-3 selector).
    const FAR_PTR: [u8; 10] = [0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x28, 0x00];
    // `pushfq; or qword ptr [rsp], 0x4100; popfq`
    // Sets TF | NT in ring 3 directly (including NT, which `fault_answer` strips
    // as kernel-owned) while preserving the nine other user-owned flags loaded by
    // `fault_answer` and `rax` (the native call number).
    const SET_FLAGS_PREFIX: &[u8] = &[
        0x9c, // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x41, 0x00, 0x00, // or qword ptr [rsp], 0x4100
        0x9d, // popfq
    ];
    // `mov ecx, ss; pushfq; or qword ptr [rsp], 0x244dd5; popfq; mov ss, cx`
    // Sets every user-owned flag (CF, PF, AF, ZF, SF, TF, DF, OF, AC, ID) plus NT,
    // preserving `rax` (the native call number).
    const MOV_SS_PREFIX: &[u8] = &[
        0x8c, 0xd1, // mov ecx, ss
        0x9c, // pushfq
        0x48, 0x81, 0x0c, 0x24, 0xd5, 0x4d, 0x24, 0x00, // or qword ptr [rsp], 0x244dd5
        0x9d, // popfq
        0x8e, 0xd1, // mov ss, cx
    ];
    const UD2: [u8; 2] = [0x0f, 0x0b];
    // `nop; pushfq; pop rbx; ud2` for checking post-`syscall` TF single-step,
    // answered `rcx`/`r11`, and preserved `AC`/`DF` with `NT` cleared.
    const SYSCALL_FLAGS_TAIL: [u8; 5] = [0x90, 0x9c, 0x5b, 0x0f, 0x0b];

    let page_start = page_end - 4096;
    let mut page = [0x90u8; 4096];
    page[0..10].copy_from_slice(&FAR_PTR);
    let instr = kind.bytes();
    let (entry_off, trap_off) = match mode {
        TrapMode::Flags => {
            let entry_off = 32;
            let trap_off = entry_off + SET_FLAGS_PREFIX.len();
            page[entry_off..trap_off].copy_from_slice(SET_FLAGS_PREFIX);
            if kind == TrapKind::Syscall {
                page[trap_off + instr.len()..trap_off + instr.len() + SYSCALL_FLAGS_TAIL.len()]
                    .copy_from_slice(&SYSCALL_FLAGS_TAIL);
            } else {
                page[trap_off + instr.len()..trap_off + instr.len() + 2].copy_from_slice(&UD2);
            }
            (entry_off, trap_off)
        }
        TrapMode::MovSs => {
            let entry_off = 32;
            let trap_off = entry_off + MOV_SS_PREFIX.len();
            page[entry_off..trap_off].copy_from_slice(MOV_SS_PREFIX);
            page[trap_off + instr.len()..trap_off + instr.len() + 2].copy_from_slice(&UD2);
            (entry_off, trap_off)
        }
        TrapMode::LastBytes => {
            let trap_off = 4096 - instr.len();
            let entry_off = trap_off - SET_FLAGS_PREFIX.len();
            page[entry_off..trap_off].copy_from_slice(SET_FLAGS_PREFIX);
            (entry_off, trap_off)
        }
    };
    if kind == TrapKind::FarCall {
        let disp = -i32::try_from(trap_off + 6).unwrap_or(0);
        let mut far_call = [0xff, 0x1d, 0, 0, 0, 0];
        far_call[2..6].copy_from_slice(&disp.to_le_bytes());
        page[trap_off..trap_off + 6].copy_from_slice(&far_call);
    } else {
        page[trap_off..trap_off + instr.len()].copy_from_slice(instr);
    }
    let entry_addr = page_start + entry_off as u64;
    let trap_addr = page_start + trap_off as u64;
    let next_addr = trap_addr + instr.len() as u64;
    (page, entry_addr, trap_addr, next_addr)
}

/// Expected saved `rflags` for every cell of the trap matrix: all ten
/// user-owned flags (`0x24_0dd5`) plus fixed kernel bits (`0x202`).
#[cfg(feature = "test-tickets-negative")]
pub(crate) const EXPECTED_TRAP_RFLAGS: u64 = 0x24_0fd7;

#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn saved_flags(saved: &super::user::Registers) -> u64 {
    saved.rflags
}

#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn trap_registers(
    (entry, stack): (u64, u64),
    (call_number, arg0): (u64, u64),
    mode: TrapMode,
) -> super::user::Registers {
    // All nine non-TF user-owned flags (0x24_0cd5) plus kernel-owned IOPL=3 and
    // NT=1 with IF=0 so `fault_answer` must keep every user bit and supply the
    // fixed kernel bits before `SET_FLAGS_PREFIX` sets TF and NT in ring 3.
    const TRAP_FLAGS_NO_TF: u64 = 0x24_7cd5;
    let rflags = match mode {
        TrapMode::MovSs => 0x202,
        TrapMode::Flags | TrapMode::LastBytes => TRAP_FLAGS_NO_TF,
    };
    super::user::Registers {
        rax: call_number,
        rbx: 0,
        rcx: 0,
        rdx: 0,
        rsi: 0,
        rdi: arg0,
        rbp: 0,
        rsp: stack,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        rip: entry,
        rflags,
        fs_base: 0,
        gs_base: 0,
    }
}

#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn syscall_result(saved: &super::user::Registers) -> (u64, u64) {
    (saved.rax, saved.rdx)
}

/// Whether the ring-3 `NT` bit is expected to still be set in `r11` on `syscall`.
#[cfg(feature = "test-tickets-negative")]
#[derive(Clone, Copy)]
pub(crate) enum NestedTask {
    Expected,
    Cleared,
}

#[cfg(feature = "test-tickets-negative")]
pub(crate) fn check_syscall_trap_registers(
    saved: &super::user::Registers,
    (expected_rip, expected_rcx): (u64, u64),
    nested_task: NestedTask,
) {
    const NT_BIT: u64 = 1 << 14;
    let expected_r11 = match nested_task {
        NestedTask::Expected => EXPECTED_TRAP_RFLAGS | NT_BIT,
        NestedTask::Cleared => EXPECTED_TRAP_RFLAGS,
    };
    assert_eq!(saved.rip, expected_rip);
    assert_eq!(saved.rcx, expected_rcx);
    assert_eq!(
        saved.r11, expected_r11,
        "r11 keeps every pre-syscall ring-3 flag"
    );
    assert_eq!(
        saved.rflags, EXPECTED_TRAP_RFLAGS,
        "reported rflags keeps all ten user flags and fixed kernel bits"
    );
}

#[cfg(feature = "test-tickets-negative")]
const ANSWERED_RCX: u64 = 0x1234_5678_9abc_def0;
#[cfg(feature = "test-tickets-negative")]
const ANSWERED_R11: u64 = 0x0fed_cba9_8765_4321;

#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn syscall_answer_clear_tf(
    mut saved: super::user::Registers,
) -> super::user::Registers {
    // Clear TF while requesting kernel-owned IOPL=3 and NT=1 with IF=0 so the
    // return must strip kernel-owned bits and preserve the nine other user flags.
    saved.rflags = (saved.rflags & !(1 << 8) & !(1 << 9)) | (3 << 12) | (1 << 14);
    saved.rcx = ANSWERED_RCX;
    saved.r11 = ANSWERED_R11;
    saved
}

#[cfg(feature = "test-tickets-negative")]
pub(crate) fn check_syscall_answered_state(saved: &super::user::Registers) {
    // `pushfq; pop rbx` ran after `syscall_answer_clear_tf`: all nine remaining
    // user-owned flags plus fixed kernel bits (IF=1, bit 1), with TF, NT, IOPL,
    // RF, and VM clear.
    const EXPECTED_RFLAGS_NO_TF: u64 = EXPECTED_TRAP_RFLAGS & !(1 << 8);
    assert_eq!(saved.rbx, EXPECTED_RFLAGS_NO_TF);
    assert_eq!(saved.rcx, ANSWERED_RCX);
    assert_eq!(saved.r11, ANSWERED_R11);
}

/// Builds a 4 KiB code page with `SET_FLAGS_PREFIX` followed by `48 0f 05`
/// (`rex.w syscall`) and `ud2`. Returns `(page, entry, opcode_addr, next_addr)`
/// where `opcode_addr` points at the `0f 05` bytes (`next_addr - 2`), one byte
/// past the REX prefix.
#[cfg(feature = "test-tickets-negative")]
#[expect(
    clippy::indexing_slicing,
    reason = "QEMU test helper builds a fixed 4 KiB code page"
)]
pub(crate) fn build_prefixed_syscall_page(page_end: u64) -> ([u8; 4096], u64, u64, u64) {
    const SET_FLAGS_PREFIX: &[u8] = &[
        0x9c, // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x41, 0x00, 0x00, // or qword ptr [rsp], 0x4100
        0x9d, // popfq
    ];
    const REX_SYSCALL: [u8; 3] = [0x48, 0x0f, 0x05];
    const UD2: [u8; 2] = [0x0f, 0x0b];

    let page_start = page_end - 4096;
    let mut page = [0x90u8; 4096];
    let entry_off = 32;
    let prefix_off = entry_off + SET_FLAGS_PREFIX.len();
    let opcode_off = prefix_off + 1;
    let next_off = prefix_off + REX_SYSCALL.len();
    page[entry_off..prefix_off].copy_from_slice(SET_FLAGS_PREFIX);
    page[prefix_off..next_off].copy_from_slice(&REX_SYSCALL);
    page[next_off..next_off + UD2.len()].copy_from_slice(&UD2);
    (
        page,
        page_start + entry_off as u64,
        page_start + opcode_off as u64,
        page_start + next_off as u64,
    )
}

/// Builds a 4 KiB code page with `SET_FLAGS_PREFIX`, `syscall`, and immediately
/// at the return address `pushfq; pop rbx; ud2` so the very first user
/// instruction after a direct `syscall` answer records live ring-3 `RFLAGS`.
#[cfg(feature = "test-tickets-negative")]
#[expect(
    clippy::indexing_slicing,
    reason = "QEMU test helper builds a fixed 4 KiB code page"
)]
pub(crate) fn build_direct_syscall_flags_page(page_end: u64) -> ([u8; 4096], u64, u64) {
    const SET_FLAGS_PREFIX: &[u8] = &[
        0x9c, // pushfq
        0x48, 0x81, 0x0c, 0x24, 0x00, 0x41, 0x00, 0x00, // or qword ptr [rsp], 0x4100
        0x9d, // popfq
    ];
    const SYSCALL_AND_READBACK: [u8; 6] = [
        0x0f, 0x05, // syscall
        0x9c, // pushfq (first user instruction after direct answer)
        0x5b, // pop rbx
        0x0f, 0x0b, // ud2
    ];

    let page_start = page_end - 4096;
    let mut page = [0x90u8; 4096];
    let entry_off = 32;
    let trap_off = entry_off + SET_FLAGS_PREFIX.len();
    let next_off = trap_off + 2;
    page[entry_off..trap_off].copy_from_slice(SET_FLAGS_PREFIX);
    page[trap_off..trap_off + SYSCALL_AND_READBACK.len()].copy_from_slice(&SYSCALL_AND_READBACK);
    (
        page,
        page_start + entry_off as u64,
        page_start + next_off as u64,
    )
}

/// Builds replacement registers for a direct `syscall` answer that changes
/// user-owned flags (clearing `TF`, `DF`, and `CF`) while requesting forbidden
/// kernel-owned bits (`IOPL = 3`, `NT = 1`, `VM = 1`, `IF = 0`).
#[cfg(feature = "test-tickets-negative")]
pub(crate) const fn syscall_direct_answer_flags(
    mut saved: super::user::Registers,
) -> super::user::Registers {
    const CLEARED_USER: u64 = (1 << 0) | (1 << 8) | (1 << 10);
    const FORBIDDEN_KERNEL: u64 = (3 << 12) | (1 << 14) | (1 << 17);
    saved.rflags = (saved.rflags & !CLEARED_USER & !(1 << 9)) | FORBIDDEN_KERNEL;
    saved.rcx = ANSWERED_RCX;
    saved.r11 = ANSWERED_R11;
    saved
}

/// Verifies the live ring-3 `RFLAGS` captured by the first instruction after
/// [`syscall_direct_answer_flags`], without any intermediate single-step `#DB`.
#[cfg(feature = "test-tickets-negative")]
pub(crate) fn check_syscall_direct_answer_flags(saved: &super::user::Registers) {
    const EXPECTED: u64 = EXPECTED_TRAP_RFLAGS & !((1 << 0) | (1 << 8) | (1 << 10));
    assert_eq!(
        saved.rbx, EXPECTED,
        "direct syscall answer must apply changed user flags and mask kernel bits"
    );
    assert_eq!(saved.rcx, ANSWERED_RCX);
    assert_eq!(saved.r11, ANSWERED_R11);
}

/// Reads the clock after older instructions and before younger ones.
#[cfg(feature = "lock-study-counters")]
pub(crate) fn performance_stamp() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the probe checks RDTSCP support before enabling the counters.
    unsafe {
        core::arch::asm!(
            "rdtscp", "mfence",
            out("eax") low, out("edx") high, out("ecx") _,
            options(nostack, preserves_flags),
        );
    }
    (u64::from(high) << 32) | u64::from(low)
}
