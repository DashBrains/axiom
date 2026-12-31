//! What the `exceptions` case sees and changes at the entries from ring 3 and at the
//! returns to it.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use abi::process::ExitStatus;
use cpu_state::CpuIndex;
use spin::Once;
use x86_64::instructions::tables::{sgdt, sidt};
use x86_64::registers::control::{Efer, EferFlags};
use x86_64::registers::debug::{DebugAddressRegister, Dr0, Dr7};
use x86_64::registers::model_specific::Msr;
use x86_64::registers::rflags;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable};

use super::super::entry::{
    self, DEBUG_CONTROL, Frame, IA32_FMASK, IA32_LSTAR, IA32_STAR, IA32_SYSENTER_CS,
};
/// Independent copy of the E3 `IA32_FMASK` (TF, IF, DF, IOPL, NT, RF, AC) so a
/// wrong kernel constant cannot pass the register check.
const WANTED_SYSCALL_MASK: u64 =
    (1 << 8) | (1 << 9) | (1 << 10) | (3 << 12) | (1 << 14) | (1 << 16) | (1 << 18);
use super::super::gdt;
use super::super::interrupts::{
    COM1_VECTOR, ERROR_VECTOR, MACHINE_CHECK_VECTOR, NMI_VECTOR, PAGE_FAULT_VECTOR, TIMER_VECTOR,
    send_to_self,
};
use super::super::message_interrupts;
use super::super::user::UserFault;
use super::programs::{self, Flagged, Program};
use crate::arch::FaultClass;
use crate::process::usermode::CODE_BASE;
use crate::{process, scheduler};

const NOBODY: usize = usize::MAX;
/// Bits of the flags that every handler starts without: AC, NT, IOPL, DF, IF, and TF.
const FOREIGN_FLAGS: u64 = 1 << 18 | 1 << 14 | 3 << 12 | 1 << 10 | 1 << 9 | 1 << 8;
/// The bits that `steady` sets and that no gate clears: AC and DF.
const KEPT_FLAGS: u64 = 1 << 18 | 1 << 10;

/// `DR7` with a breakpoint for the instruction at the address in `DR0`.
const BREAK_AT_DR0: u64 = DEBUG_CONTROL | 1 << 1;

/// Called before the kernel sets up the CPU. It sets each register that decides how a
/// program can enter the kernel to a value that a firmware could leave.
pub(in crate::arch::x86_64) fn before_init() {
    /// The null descriptor, and one with two places.
    type Table = GlobalDescriptorTable<3>;
    static TABLE: Once<Table> = Once::new();
    /// A present local table at address 0, with room for two descriptors.
    const LOCAL_TABLE: Descriptor = Descriptor::SystemSegment(0x0000_8200_0000_000f, 0);

    let mut selector = 0;
    let table = TABLE.call_once(|| {
        let mut table = Table::empty();
        selector = table.append(LOCAL_TABLE).0;
        table
    });
    table.load();
    // SAFETY: the selector names the descriptor of the table that was just loaded. No code
    // uses a selector of the local table.
    unsafe { asm!("lldt {0:x}", in(reg) selector, options(nostack, preserves_flags)) };

    // SAFETY: only `sysenter` reads the register, and nothing executes that before `init`.
    unsafe { Msr::new(IA32_SYSENTER_CS).write(8) };
    if entry::has_syscall() {
        // SAFETY: no program runs before `init`; leave `syscall` off with wrong MSRs so
        // `entry::set_registers` must program all four registers itself.
        unsafe { Efer::update(|flags| flags.remove(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
        // SAFETY: CPUID confirmed SYSCALL support; wrong kernel CS and nonzero sysretq field.
        unsafe { Msr::new(IA32_STAR).write(0x001b_0010_0000_0000) };
        // SAFETY: CPUID confirmed SYSCALL support; clear mask so `init` must set it.
        unsafe { Msr::new(IA32_FMASK).write(0) };
        // SAFETY: CPUID confirmed SYSCALL support; zero stub address so `init` must set it.
        unsafe { Msr::new(IA32_LSTAR).write(0) };
    }
    // A breakpoint for an instruction, at an address where the kernel has none.
    Dr0::write(0);
    Dr7::write_raw(BREAK_AT_DR0);

    assert_ne!(
        registers(),
        Registers::wanted(),
        "the kernel has to set them"
    );
}

/// The registers that decide how a program can enter the kernel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Registers {
    sysenter_code: u64,
    has_syscall: bool,
    star: Option<u64>,
    fmask: Option<u64>,
    lstar: Option<u64>,
    local_table: u16,
    debug_control: u64,
}

impl Registers {
    pub(crate) fn wanted() -> Self {
        let has_syscall = entry::has_syscall();
        Self {
            sysenter_code: 0,
            has_syscall,
            star: has_syscall.then_some(entry::expected_star()),
            fmask: has_syscall.then_some(WANTED_SYSCALL_MASK),
            lstar: has_syscall.then(|| entry::syscall_stub_address(CpuIndex::BOOT)),
            local_table: 0,
            debug_control: DEBUG_CONTROL,
        }
    }
}

pub(crate) fn has_syscall() -> bool {
    entry::has_syscall()
}

pub(crate) fn registers() -> Registers {
    let local_table: u16;
    // SAFETY: `sldt` only reads the register.
    unsafe {
        asm!("sldt {0:x}", out(reg) local_table, options(nomem, nostack, preserves_flags));
    }
    let has_syscall_cpuid = entry::has_syscall();
    Registers {
        // SAFETY: the CPUs of the case have the register.
        sysenter_code: unsafe { Msr::new(IA32_SYSENTER_CS).read() },
        has_syscall: Efer::read().contains(EferFlags::SYSTEM_CALL_EXTENSIONS),
        star: has_syscall_cpuid.then(|| {
            // SAFETY: CPUID confirmed SYSCALL support; reading IA32_STAR has no side effect.
            unsafe { Msr::new(IA32_STAR).read() }
        }),
        fmask: has_syscall_cpuid.then(|| {
            // SAFETY: CPUID confirmed SYSCALL support; reading IA32_FMASK has no side effect.
            unsafe { Msr::new(IA32_FMASK).read() }
        }),
        lstar: has_syscall_cpuid.then(|| {
            // SAFETY: CPUID confirmed SYSCALL support; reading IA32_LSTAR has no side effect.
            unsafe { Msr::new(IA32_LSTAR).read() }
        }),
        local_table,
        debug_control: Dr7::read_raw(),
    }
}

/// Bytes and bits of a gate in the table of the CPU.
const GATE_BYTES: u64 = 16;
const INTERRUPT_GATE: u8 = 0xe;
/// Bits of a descriptor, and of the first word of a gate: that it is there, and that ring 3
/// may use it.
const PRESENT: u64 = 1 << 47;
const FOR_PROGRAMS: u64 = 3 << 45;

/// The exceptions 0 to 8, 10 to 14, and 16 to 19, and every vector from 32.
const PRESENT_GATES: usize = 9 + 5 + 4 + 224;

/// Of the table that the CPU uses: how many gates there are, how many of them are no
/// interrupt gates, which ones ring 3 may use, and which have a stack of their own, with
/// its number from 1.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Gates {
    present: usize,
    others: usize,
    for_programs: [u8; 2],
    own_stacks: [(u8, u8); 4],
}

impl Gates {
    pub(crate) const WANTED: Self = Self {
        present: PRESENT_GATES,
        others: 0,
        for_programs: [3, abi::syscall::VECTOR],
        // A debug trap, an NMI, a double fault, and a machine check.
        own_stacks: [(1, 3), (2, 2), (8, 1), (18, 3)],
    };
}

/// The place of a gate in the table that the CPU uses.
fn gate(vector: u8) -> *mut [u64; 2] {
    (sidt().base + GATE_BYTES * u64::from(vector)).as_mut_ptr()
}

pub(crate) fn gates() -> Gates {
    assert_eq!(sidt().limit, 0xfff, "a gate for each vector");
    let mut gates = Gates {
        present: 0,
        others: 0,
        for_programs: [0; 2],
        own_stacks: [(0, 0); 4],
    };
    let mut for_programs = gates.for_programs.iter_mut();
    let mut own_stacks = gates.own_stacks.iter_mut();

    for vector in 0..=u8::MAX {
        // SAFETY: the CPU uses this table, whose limit covers every vector, and nothing
        // writes to it meanwhile.
        let [word, _] = unsafe { gate(vector).read() };
        let [_, _, _, _, stack, kind, _, _] = word.to_le_bytes();
        if kind & 0x80 == 0 {
            continue;
        }

        gates.present += 1;
        if kind & 0xf != INTERRUPT_GATE {
            gates.others += 1;
        }
        if kind & 0x60 != 0 {
            *for_programs.next().expect("one gate too many for programs") = vector;
        }
        if stack != 0 {
            *own_stacks.next().expect("one stack too many") = (vector, stack);
        }
    }
    gates
}

fn user_code() -> u16 {
    let (code, _) = gdt::user_selectors().expect("the descriptors exist");
    code
}

/// Changes the descriptor for the code of programs.
fn change_user_segment(change: impl FnOnce(u64) -> u64) {
    let place = (sgdt().base + u64::from(user_code() & !7)).as_mut_ptr::<u64>();
    // SAFETY: the selector names a descriptor of the table that the CPU uses.
    let descriptor = unsafe { place.read_volatile() };
    // SAFETY: the table is a static with interior mutability, so it is writable. Interrupts
    // are off or no program runs, so only the return that the test means reads it.
    unsafe { place.write_volatile(change(descriptor)) };
}

/// All that the kernel keeps of a fault, and the value that `wait` shows for it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Record {
    class: FaultClass,
    vector: u8,
    error: u64,
    instruction_pointer: u64,
    address: Option<u64>,
    status: ExitStatus,
}

impl Record {
    pub(crate) fn of(fault: UserFault) -> Self {
        let (vector, error) = fault.machine_detail();
        Self {
            class: fault.class,
            vector,
            error,
            instruction_pointer: fault.instruction_pointer,
            address: fault.address,
            status: fault.wait_status(),
        }
    }
}

/// The record of the fault that ends a program after `event`. Only the test knows the
/// address where its thread would have gone on, unless the event has changed it.
pub(crate) fn refusal(event: Event, fault: UserFault) -> Record {
    let (class, (vector, error)) = match event {
        Event::BadSelector => (FaultClass::Protection, (13, u64::from(BAD_SELECTOR))),
        Event::NoSegment => (FaultClass::Protection, (11, u64::from(user_code() & !3))),
        // Older versions of QEMU load the address and find no page there.
        Event::BadAddress if fault.machine_detail().0 == 14 => {
            (FaultClass::MemoryAccess, (14, FETCH_WITHOUT_PAGE))
        }
        Event::BadAddress => (FaultClass::Protection, (13, 0)),
        Event::End => unreachable!("the CPU takes that frame"),
    };
    let instruction_pointer = if event == Event::BadAddress {
        BAD_ADDRESS
    } else {
        fault.instruction_pointer
    };
    Record {
        class,
        vector,
        error,
        instruction_pointer,
        address: (vector == 14).then_some(instruction_pointer),
        status: ExitStatus::Faulted(vector),
    }
}

/// The error of a page fault when a program jumps to an address without a page.
const FETCH_WITHOUT_PAGE: u64 = 0b1_0100;

/// An address without a page.
const NOTHING: u64 = abi::user::WINDOW_START + 0x70_0000;

/// A program that faults, and what the kernel has to record.
pub(crate) struct ExpectedFault {
    pub(crate) program: Flagged,
    pub(crate) argument: u64,
    class: FaultClass,
    vector: u8,
    error: u64,
    /// The bytes from the faulting instruction to the reported one.
    behind: u64,
    address: Option<u64>,
    status: u8,
}

impl ExpectedFault {
    /// A fault that reports its own instruction, without an error or an address.
    const fn new(program: Flagged, class: FaultClass, vector: u8) -> Self {
        Self {
            program,
            argument: 0,
            class,
            vector,
            error: 0,
            behind: 0,
            address: None,
            status: vector,
        }
    }

    /// A debug trap, which reports the next instruction. Each of these has one byte.
    const fn trap(program: Flagged, vector: u8) -> Self {
        Self {
            behind: 1,
            ..Self::new(program, FaultClass::Debug, vector)
        }
    }

    /// A page fault at [`NOTHING`].
    const fn page(program: Flagged, error: u64) -> Self {
        Self {
            argument: NOTHING,
            error,
            address: Some(NOTHING),
            ..Self::new(program, FaultClass::MemoryAccess, 14)
        }
    }

    /// The record that `fault` has to have. Two instructions are invalid to some CPUs, which
    /// report that as for any other one: vector 6, and the address of the instruction.
    pub(crate) fn record(&self, fault: UserFault) -> Record {
        // In 64-bit mode only a CPU of Intel has `sysenter`. Every CPU has `int1`, but older
        // versions of QEMU do not.
        let is_invalid = [Flagged::Sysenter, Flagged::Icebp].contains(&self.program)
            && fault.machine_detail().0 == 6;
        let invalid = Self::new(self.program, FaultClass::InvalidInstruction, 6);
        let expected = if is_invalid { &invalid } else { self };

        let program = CODE_BASE + programs::offset(Program::Flagged(self.program));
        Record {
            class: expected.class,
            vector: expected.vector,
            error: expected.error,
            instruction_pointer: if self.program == Flagged::Jump {
                NOTHING
            } else {
                program + Flagged::FLAGS_BYTES + expected.behind
            },
            address: expected.address,
            status: ExitStatus::Faulted(expected.status),
        }
    }
}

pub(crate) fn faults() -> [ExpectedFault; 12] {
    use FaultClass::{Arithmetic, InvalidInstruction, Protection};

    [
        ExpectedFault::trap(Flagged::Step, 1),
        ExpectedFault::trap(Flagged::Icebp, 1),
        ExpectedFault {
            status: 13,
            ..ExpectedFault::trap(Flagged::Breakpoint, 3)
        },
        ExpectedFault::new(Flagged::Divide, Arithmetic, 0),
        ExpectedFault::new(Flagged::Invalid, InvalidInstruction, 6),
        ExpectedFault::new(Flagged::Privileged, Protection, 13),
        ExpectedFault {
            // The gate of the vector in the interrupt table.
            error: u64::from(Flagged::INTERRUPT_VECTOR) << 3 | 2,
            ..ExpectedFault::new(Flagged::Interrupt, Protection, 13)
        },
        ExpectedFault::new(Flagged::Syscall, InvalidInstruction, 6),
        ExpectedFault::new(Flagged::Sysenter, Protection, 13),
        ExpectedFault::page(Flagged::Load, 0b0_0100),
        ExpectedFault::page(Flagged::Store, 0b0_0110),
        ExpectedFault::page(Flagged::Jump, FETCH_WITHOUT_PAGE),
    ]
}

/// Entries from ring 0 and from ring 3 for each vector.
static ENTRIES: [[AtomicU32; 2]; 256] = [const { [const { AtomicU32::new(0) }; 2] }; 256];

/// How often `vector` has interrupted the kernel, and a program.
pub(crate) fn entries(vector: u8) -> [u32; 2] {
    ENTRIES
        .get(usize::from(vector))
        .expect("a counter for each vector")
        .each_ref()
        .map(|count| count.load(Ordering::Relaxed))
}

/// Called by every entry before its handler.
pub(in crate::arch::x86_64) fn at_entry(frame: &Frame) {
    assert_eq!(
        rflags::read_raw() & FOREIGN_FLAGS,
        0,
        "vector {} starts with flags of the interrupted code (E2)",
        frame.vector()
    );

    let [from_kernel, from_user] = ENTRIES
        .get(usize::from(frame.vector()))
        .expect("a counter for each vector");
    let count = if frame.is_from_user() {
        from_user
    } else {
        from_kernel
    };
    count.fetch_add(1, Ordering::Relaxed);
}

/// NMIs before the first instruction of a system call whose program had set AC and DF.
static EARLY_NMIS: AtomicU32 = AtomicU32::new(0);
/// NMIs at the first instruction of the `syscall` stub, before it switches stacks.
static SYSCALL_EARLY_NMIS: AtomicU32 = AtomicU32::new(0);

pub(crate) fn early_nmis() -> u32 {
    EARLY_NMIS.load(Ordering::Relaxed)
}

pub(crate) fn syscall_early_nmis() -> u32 {
    SYSCALL_EARLY_NMIS.load(Ordering::Relaxed)
}

/// Whether the handler of an NMI returns also to a program, as it must not.
static RETURNS_TO_PROGRAM: AtomicBool = AtomicBool::new(false);

/// Called by the handler of an NMI, which the first instruction of a system call raises.
/// Whether it has: the interrupted code was in the kernel, with interrupts off.
pub(in crate::arch::x86_64) fn takes_nmi(frame: &Frame) -> bool {
    const INTERRUPTS: u64 = 1 << 9;
    if frame.is_from_user() {
        return RETURNS_TO_PROGRAM.load(Ordering::Relaxed);
    }
    if frame.flags() & INTERRUPTS != 0 {
        return false;
    }

    if entry::is_in_boot_syscall_stub(frame.instruction_pointer()) {
        assert_eq!(
            frame.flags() & WANTED_SYSCALL_MASK,
            0,
            "syscall stub entered with unmasked flags (E3)"
        );
        SYSCALL_EARLY_NMIS.fetch_add(1, Ordering::Relaxed);
        return true;
    }

    if frame.flags() & KEPT_FLAGS == KEPT_FLAGS {
        EARLY_NMIS.fetch_add(1, Ordering::Relaxed);
    }
    true
}

/// The vectors of the interrupts that devices and the CPU send, without the timer: the
/// serial port, the error of the APIC, and a message of a device. The last one is bound at
/// the first call.
pub(crate) fn device_vectors() -> [u8; 3] {
    static MESSAGE: Once<u8> = Once::new();
    let message = MESSAGE.call_once(|| {
        let binding = message_interrupts::message_interrupt().expect("a free vector");
        u8::try_from(binding.message().data).expect("a vector")
    });
    [COM1_VECTOR, ERROR_VECTOR, *message]
}

pub(crate) const TIMER: u8 = TIMER_VECTOR;

/// The number of device interrupts sent so far, if the case has asked for them.
static SENT: AtomicUsize = AtomicUsize::new(0);
static ARE_SENT: AtomicBool = AtomicBool::new(false);

/// During `work` a device interrupt waits at each return to ring 3 after a system call or
/// a tick, so it comes while the program runs.
pub(crate) fn with_device_interrupts<R>(work: impl FnOnce() -> R) -> R {
    device_vectors();
    ARE_SENT.store(true, Ordering::Relaxed);
    let result = work();
    ARE_SENT.store(false, Ordering::Relaxed);
    result
}

/// What happens at a return of the thread in [`TARGET`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Event {
    /// Another thread ends the process directly before the look.
    End,
    /// The frame gets a code selector behind the end of the table.
    BadSelector,
    /// The descriptor for the code of programs says that there is no segment.
    NoSegment,
    /// The frame gets [`BAD_ADDRESS`] for the next instruction.
    BadAddress,
}

/// An address that is not canonical.
const BAD_ADDRESS: u64 = 0x1234_0000_0000_0000;
/// The code that a process ends with at [`Event::End`].
pub(crate) const ENDED: u64 = 9;
/// Behind the last descriptor, for ring 0.
const BAD_SELECTOR: u16 = 0xfff8;

/// The slot of the thread with an event, and what it is, once the vector of its frame is
/// [`AT_VECTOR`]. That is 0 for a thread that has not been in ring 3.
static TARGET: AtomicUsize = AtomicUsize::new(NOBODY);
static AT_VECTOR: AtomicU8 = AtomicU8::new(0);
static EVENT: AtomicU8 = AtomicU8::new(0);
/// Whether it has happened, and the returns to ring 3 since then.
static HAS_HAPPENED: AtomicBool = AtomicBool::new(false);
static LATER_RETURNS: AtomicU32 = AtomicU32::new(0);

pub(crate) fn arm(slot: usize, vector: u8, event: Event) {
    HAS_HAPPENED.store(false, Ordering::Relaxed);
    LATER_RETURNS.store(0, Ordering::Relaxed);
    AT_VECTOR.store(vector, Ordering::Relaxed);
    EVENT.store(event as u8, Ordering::Relaxed);
    TARGET.store(slot, Ordering::Relaxed);
}

/// Whether the event has happened, and how often the thread has returned to ring 3 after
/// it. Nothing happens any more then.
pub(crate) fn disarm() -> (bool, u32) {
    TARGET.store(NOBODY, Ordering::Relaxed);
    change_user_segment(|descriptor| descriptor | PRESENT);
    (
        HAS_HAPPENED.load(Ordering::Relaxed),
        LATER_RETURNS.load(Ordering::Relaxed),
    )
}

fn is_target() -> bool {
    TARGET.load(Ordering::Relaxed) == scheduler::current_slot()
}

/// Whether one of `events` is due at the return with `frame`. It happens only once.
fn is_due(frame: &Frame, events: &[Event]) -> bool {
    let event = EVENT.load(Ordering::Relaxed);
    is_target()
        && frame.vector() == AT_VECTOR.load(Ordering::Relaxed)
        && events.iter().any(|&other| other as u8 == event)
        && !HAS_HAPPENED.swap(true, Ordering::Relaxed)
}

/// Called directly before a thread looks at its mark.
pub(in crate::arch::x86_64) fn before_look(frame: &Frame) {
    if ARE_SENT.load(Ordering::Relaxed)
        && [TIMER_VECTOR, abi::syscall::VECTOR].contains(&frame.vector())
    {
        let vectors = device_vectors();
        let next = SENT.fetch_add(1, Ordering::Relaxed) % vectors.len();
        send_to_self(*vectors.get(next).expect("one of them"));
    }

    if is_due(frame, &[Event::End]) {
        let id = scheduler::cpu::running_process().expect("a program runs");
        process::exit(id, ENDED);
    }
}

/// Called directly after the look, so the thread returns to ring 3.
pub(in crate::arch::x86_64) fn after_look(frame: &mut Frame) {
    if is_target() && HAS_HAPPENED.load(Ordering::Relaxed) {
        LATER_RETURNS.fetch_add(1, Ordering::Relaxed);
    }

    if is_due(frame, &[Event::BadSelector]) {
        frame.set_code_selector(BAD_SELECTOR | 3);
    }
    if is_due(frame, &[Event::NoSegment]) {
        change_user_segment(|descriptor| descriptor & !PRESENT);
    }
    if is_due(frame, &[Event::BadAddress]) {
        frame.set_instruction_pointer(BAD_ADDRESS);
    }
}

/// Whether the next return from a breakpoint of the kernel has a bad frame.
static DAMAGES_KERNEL_FRAME: AtomicBool = AtomicBool::new(false);

/// Called by the handler of a breakpoint in the kernel.
pub(in crate::arch::x86_64) fn after_breakpoint(frame: &mut Frame) {
    if DAMAGES_KERNEL_FRAME.load(Ordering::Relaxed) {
        frame.set_code_selector(BAD_SELECTOR);
    }
}

/// Returns to the kernel with a code selector that does not exist. Never comes back.
pub(crate) fn damaged_return_to_kernel() -> ! {
    DAMAGES_KERNEL_FRAME.store(true, Ordering::Relaxed);
    x86_64::instructions::interrupts::int3();
    unreachable!("the CPU took a bad selector");
}

/// An address where nothing is mapped.
const NOWHERE: u64 = 0x0dea_dbee_f000;

/// Raises a debug trap while the stack pointer leads nowhere. Never returns.
pub(crate) fn debug_without_stack() -> ! {
    // SAFETY: the code uses no stack after the change, and no handler returns to it.
    unsafe { asm!("mov rsp, {0}", "int 1", "ud2", in(reg) NOWHERE, options(noreturn)) };
}

/// The same for a machine check.
pub(crate) fn machine_check_without_stack() -> ! {
    // SAFETY: as in `debug_without_stack`.
    unsafe { asm!("mov rsp, {0}", "int 18", "ud2", in(reg) NOWHERE, options(noreturn)) };
}

/// How the kernel gets on an emergency stack because of a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Emergency {
    Nmi,
    /// An NMI whose handler goes back to the program.
    ReturningNmi,
    MachineCheck,
    DoubleFault,
    /// A debug trap at the `iretq` to the program.
    DebugAtReturn,
}

/// Prepares `emergency`, and returns the program that causes it, with its argument. The CPU
/// stores the same frame as for the real event, which no program can cause by itself.
pub(crate) fn emergency_program(emergency: Emergency) -> (Program, u64) {
    let vector = match emergency {
        // The page fault finds no gate. That is a second fault, which the CPU reports as a
        // double fault, with the frame of the program.
        Emergency::DoubleFault => {
            // SAFETY: as in `gates`.
            let [word, address] = unsafe { gate(PAGE_FAULT_VECTOR).read() };
            // SAFETY: the table is a static with interior mutability, so it is writable, and
            // the kernel itself takes no page fault before its end.
            unsafe { gate(PAGE_FAULT_VECTOR).write([word & !PRESENT, address]) };
            return (Program::Load, NOTHING);
        }
        Emergency::DebugAtReturn => {
            Dr0::write(entry::return_to_user());
            Dr7::write_raw(BREAK_AT_DR0);
            return (Program::Steady, 0);
        }
        Emergency::MachineCheck => MACHINE_CHECK_VECTOR,
        Emergency::Nmi => NMI_VECTOR,
        Emergency::ReturningNmi => {
            RETURNS_TO_PROGRAM.store(true, Ordering::Relaxed);
            NMI_VECTOR
        }
    };

    // SAFETY: as in `gates`.
    let [word, address] = unsafe { gate(vector).read() };
    // SAFETY: the table is writable, as above, and no device has the vector in these boots.
    unsafe { gate(Flagged::INTERRUPT_VECTOR).write([word | FOR_PROGRAMS, address]) };
    (Program::Flagged(Flagged::Interrupt), 0)
}
