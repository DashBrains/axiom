//! Platform fixtures and termination for QEMU test images.

#[cfg(feature = "test-cpu-data")]
pub(crate) mod cpu_data;
#[cfg(feature = "test-exceptions")]
pub(crate) mod exceptions;
pub(crate) mod programs;
#[cfg(feature = "test-fpu-preempt")]
pub(crate) mod vector;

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
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn serial_interrupt() {
    super::interrupts::send_to_self(super::interrupts::COM1_VECTOR);
}

/// Runs `work` without timer interrupts. The one before it can be pending no more.
#[cfg(any(
    feature = "test-smp-files",
    feature = "test-smp-ipc",
    feature = "test-udev-negative"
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
#[cfg(feature = "test-breakpoint")]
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

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_loopback(byte: u8) {
    super::without_interrupts(|| super::serial::queue_loopback_byte(byte));
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_ready() -> bool {
    super::without_interrupts(super::serial::receive_ready)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_error() {
    super::serial::keep_test_errors();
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
    super::serial::CHECK_RETURN.store(true, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn is_port_fault(fault: super::user::UserFault) -> bool {
    fault.class == crate::arch::FaultClass::Protection
        && fault.wait_status() == abi::process::ExitStatus::Faulted(13)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_claim_fixture(byte: Option<u8>) {
    let fixture = byte.map_or(1, |byte| u16::from_le_bytes([byte, 1]));
    super::serial::TEST_CLAIM.store(fixture, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_rearm_fixture(first: u8, second: u8) {
    super::without_interrupts(|| {
        assert!(super::serial::test_receive_irq_enabled());
        super::serial::queue_loopback_byte(first);
        super::serial::queue_loopback_byte(second);
        super::serial::TEST_REARM.store(true, core::sync::atomic::Ordering::Relaxed);
    });
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_restore_irq() {
    super::without_interrupts(super::serial::restore_test_receive_irq);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_rearmed() -> bool {
    super::without_interrupts(super::serial::test_receive_rearmed)
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn serial_output_with_errors(output: impl FnOnce()) {
    super::serial::with_test_status_errors(output);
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
