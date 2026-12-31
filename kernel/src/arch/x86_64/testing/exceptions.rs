//! What the `exceptions` case sees and changes at the entries from ring 3 and at the
//! returns to it.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use abi::process::ExitStatus;
use spin::Once;
use x86_64::instructions::tables::sidt;
use x86_64::registers::control::{Efer, EferFlags};
use x86_64::registers::debug::Dr7;
use x86_64::registers::model_specific::Msr;
use x86_64::registers::rflags;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable};

use super::super::entry::{DEBUG_CONTROL, Frame, IA32_SYSENTER_CS};
use super::super::interrupts::{COM1_VECTOR, ERROR_VECTOR, TIMER_VECTOR, send_to_self};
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
    // SAFETY: as above, for `syscall`.
    unsafe { Efer::update(|flags| flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
    // A breakpoint for an instruction at the address in `DR0`, which is 0 after a reset.
    Dr7::write_raw(DEBUG_CONTROL | 1 << 1);

    assert_ne!(registers(), Registers::WANTED, "the kernel has to set them");
}

/// The registers that decide how a program can enter the kernel.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Registers {
    sysenter_code: u64,
    has_syscall: bool,
    local_table: u16,
    debug_control: u64,
}

impl Registers {
    pub(crate) const WANTED: Self = Self {
        sysenter_code: 0,
        has_syscall: false,
        local_table: 0,
        debug_control: DEBUG_CONTROL,
    };
}

pub(crate) fn registers() -> Registers {
    let local_table: u16;
    // SAFETY: `sldt` only reads the register.
    unsafe {
        asm!("sldt {0:x}", out(reg) local_table, options(nomem, nostack, preserves_flags));
    }
    Registers {
        // SAFETY: the CPUs of the case have the register.
        sysenter_code: unsafe { Msr::new(IA32_SYSENTER_CS).read() },
        has_syscall: Efer::read().contains(EferFlags::SYSTEM_CALL_EXTENSIONS),
        local_table,
        debug_control: Dr7::read_raw(),
    }
}

/// Bytes and bits of a gate in the table of the CPU.
const GATE_BYTES: u64 = 16;
const INTERRUPT_GATE: u8 = 0xe;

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

pub(crate) fn gates() -> Gates {
    let table = sidt();
    assert_eq!(table.limit, 0xfff, "a gate for each vector");
    let mut gates = Gates {
        present: 0,
        others: 0,
        for_programs: [0; 2],
        own_stacks: [(0, 0); 4],
    };
    let mut for_programs = gates.for_programs.iter_mut();
    let mut own_stacks = gates.own_stacks.iter_mut();

    for vector in 0..=u8::MAX {
        let place = (table.base + GATE_BYTES * u64::from(vector)).as_ptr::<u64>();
        // SAFETY: the CPU uses this table, whose limit covers every vector, and nothing
        // writes to it any more.
        let [_, _, _, _, stack, kind, _, _] = unsafe { place.read() }.to_le_bytes();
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

/// The vector that the CPU gave for `fault`, and the error that it stored.
pub(crate) fn detail(fault: UserFault) -> (u8, u64) {
    fault.machine_detail()
}

/// The detail of the fault when a return finds the selector of [`Event::BadSelector`].
pub(crate) const REFUSED_SELECTOR: (u8, u64) = (13, BAD_SELECTOR as u64);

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

    /// The record that `fault` has to have.
    pub(crate) fn record(&self, fault: UserFault) -> Record {
        let program = CODE_BASE + programs::offset(Program::Flagged(self.program));
        let (class, vector) = match (self.program, fault.machine_detail()) {
            // To a CPU of AMD the instruction is invalid, and one of Intel refuses the call.
            (Flagged::Sysenter, (6, _)) => (FaultClass::InvalidInstruction, 6),
            _ => (self.class, self.vector),
        };
        Record {
            class,
            vector,
            error: self.error,
            instruction_pointer: if self.program == Flagged::Jump {
                NOTHING
            } else {
                program + Flagged::FLAGS_BYTES + self.behind
            },
            address: self.address,
            status: ExitStatus::Faulted(if self.program == Flagged::Sysenter {
                vector
            } else {
                self.status
            }),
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
            // The gate of vector 0x21 in the interrupt table.
            error: 0x21 << 3 | 2,
            ..ExpectedFault::new(Flagged::Interrupt, Protection, 13)
        },
        ExpectedFault::new(Flagged::Syscall, InvalidInstruction, 6),
        ExpectedFault::new(Flagged::Sysenter, Protection, 13),
        ExpectedFault::page(Flagged::Load, 0b0_0100),
        ExpectedFault::page(Flagged::Store, 0b0_0110),
        ExpectedFault::page(Flagged::Jump, 0b1_0100),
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

pub(crate) fn early_nmis() -> u32 {
    EARLY_NMIS.load(Ordering::Relaxed)
}

/// Called by the handler of an NMI, which the first instruction of a system call raises.
/// Whether it has: the interrupted code was in the kernel, with interrupts off.
pub(in crate::arch::x86_64) fn takes_nmi(frame: &Frame) -> bool {
    const INTERRUPTS: u64 = 1 << 9;
    if frame.is_from_user() || frame.flags() & INTERRUPTS != 0 {
        return false;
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
    /// The frame gets [`BAD_ADDRESS`] for the next instruction.
    BadAddress,
}

/// An address that is not canonical.
pub(crate) const BAD_ADDRESS: u64 = 0x1234_0000_0000_0000;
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
