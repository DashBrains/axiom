//! IDT: CPU exceptions, the PIC timer IRQ, the spurious IRQ 7/15 vectors, and
//! the `int 0x80` syscall gate.
//!
//! Handlers stay minimal and allocation-free. Breakpoint reports and returns.
//! Every exception a ring-3 program can raise is contained when the saved CS
//! is at CPL 3: the program is terminated and control returns to the kernel
//! (invariant U8). The same exceptions from CPL 0 are fatal and go through
//! the panic path, and a double fault is always fatal. IRQ handlers only
//! update atomics and acknowledge the PIC (invariant I1).

use spin::Once;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use x86_64::{PrivilegeLevel, VirtAddr};

use super::gdt::DOUBLE_FAULT_IST_INDEX;
use super::pic;
use super::ring3::{self, FaultKind, FaultSite, SyscallFrame};
use crate::console;
use crate::scheduler::clock;
use crate::scheduler::task;

const TIMER_IRQ: u8 = 0;
const COM1_IRQ: u8 = 4;
const MASTER_SPURIOUS_IRQ: u8 = 7;
const SLAVE_SPURIOUS_IRQ: u8 = 15;
const CASCADE_IRQ: u8 = 2;

static IDT: Once<InterruptDescriptorTable> = Once::new();

pub(super) fn init() {
    let idt = IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.divide_error.set_handler_fn(divide_error_handler);
        idt.debug.set_handler_fn(debug_handler);
        idt.overflow.set_handler_fn(overflow_handler);
        idt.bound_range_exceeded.set_handler_fn(bound_range_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.device_not_available
            .set_handler_fn(device_not_available_handler);
        idt.invalid_tss.set_handler_fn(invalid_tss_handler);
        idt.segment_not_present
            .set_handler_fn(segment_not_present_handler);
        idt.stack_segment_fault
            .set_handler_fn(stack_segment_handler);
        idt.general_protection_fault
            .set_handler_fn(general_protection_handler);
        idt.x87_floating_point
            .set_handler_fn(x87_floating_point_handler);
        idt.alignment_check.set_handler_fn(alignment_check_handler);
        idt.simd_floating_point
            .set_handler_fn(simd_floating_point_handler);

        // SAFETY: `syscall_entry` is a naked stub written to be entered only
        // through an interrupt gate: it saves every register, calls the
        // dispatcher, restores them, and `iretq`s. DPL 3 lets ring 3 invoke
        // it; a trap gate keeps interrupts enabled during syscalls.
        let syscall_gate = unsafe {
            idt[abi::syscall::VECTOR]
                .set_handler_addr(VirtAddr::new(ring3::syscall_entry_address()))
        };
        syscall_gate
            .set_privilege_level(PrivilegeLevel::Ring3)
            .disable_interrupts(false);

        // SAFETY: `gdt::init` has loaded a TSS whose IST slot
        // `DOUBLE_FAULT_IST_INDEX` points at a dedicated stack used by no
        // other handler.
        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(DOUBLE_FAULT_IST_INDEX);
        }

        // SAFETY: `timer_entry` is a naked stub written to be entered only
        // through an interrupt gate: it saves every register, calls the
        // handler, restores them, and `iretq`s. The gate keeps interrupts
        // disabled while it runs.
        unsafe {
            idt[pic::MASTER_OFFSET + TIMER_IRQ].set_handler_addr(VirtAddr::new(
                timer_entry as unsafe extern "sysv64" fn() as usize as u64,
            ));
        }

        idt[pic::MASTER_OFFSET + COM1_IRQ].set_handler_fn(com1_handler);
        idt[pic::MASTER_OFFSET + MASTER_SPURIOUS_IRQ].set_handler_fn(master_spurious_handler);
        idt[pic::SLAVE_OFFSET + (SLAVE_SPURIOUS_IRQ - 8)].set_handler_fn(slave_spurious_handler);
        idt
    });
    idt.load();
}

extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    console::force_write_fmt(format_args!(
        "EXCEPTION: BREAKPOINT at {:#x}\n",
        frame.instruction_pointer.as_u64()
    ));
}

fn from_user(frame: &InterruptStackFrame) -> bool {
    frame.code_segment.rpl() == PrivilegeLevel::Ring3
}

/// Contains an exception taken at CPL 3; otherwise reports it fatally.
fn exception(frame: &InterruptStackFrame, kind: FaultKind, error: u64) {
    if from_user(frame) {
        let site = FaultSite {
            rip: frame.instruction_pointer.as_u64(),
            address: 0,
            error,
        };
        ring3::contain_fault(kind, site);
    }

    panic!(
        "EXCEPTION: {}, error {error:#x}, ip {:#x}, sp {:#x}",
        kind.name(),
        frame.instruction_pointer.as_u64(),
        frame.stack_pointer.as_u64()
    );
}

macro_rules! exception_handlers {
    ($($handler:ident => $kind:ident;)*) => {$(
        extern "x86-interrupt" fn $handler(frame: InterruptStackFrame) {
            exception(&frame, FaultKind::$kind, 0);
        }
    )*};
}

macro_rules! exception_handlers_with_error {
    ($($handler:ident => $kind:ident;)*) => {$(
        extern "x86-interrupt" fn $handler(frame: InterruptStackFrame, error: u64) {
            exception(&frame, FaultKind::$kind, error);
        }
    )*};
}

exception_handlers! {
    divide_error_handler => DivideError;
    debug_handler => Debug;
    overflow_handler => Overflow;
    bound_range_handler => BoundRange;
    invalid_opcode_handler => InvalidOpcode;
    device_not_available_handler => DeviceNotAvailable;
    x87_floating_point_handler => X87FloatingPoint;
    simd_floating_point_handler => SimdFloatingPoint;
}

exception_handlers_with_error! {
    invalid_tss_handler => InvalidTss;
    segment_not_present_handler => SegmentNotPresent;
    stack_segment_handler => StackSegment;
    general_protection_handler => GeneralProtection;
    alignment_check_handler => AlignmentCheck;
}

extern "x86-interrupt" fn page_fault_handler(
    frame: InterruptStackFrame,
    error: PageFaultErrorCode,
) {
    if from_user(&frame) {
        let site = FaultSite {
            rip: frame.instruction_pointer.as_u64(),
            address: Cr2::read_raw(),
            error: error.bits(),
        };
        ring3::contain_fault(FaultKind::PageFault, site);
    }

    match Cr2::read() {
        Ok(addr) => panic!(
            "EXCEPTION: PAGE FAULT accessing {:#x}, error {:?}, ip {:#x}, sp {:#x}",
            addr.as_u64(),
            error,
            frame.instruction_pointer.as_u64(),
            frame.stack_pointer.as_u64()
        ),
        Err(_) => panic!(
            "EXCEPTION: PAGE FAULT at non-canonical address, error {:?}, ip {:#x}",
            error,
            frame.instruction_pointer.as_u64()
        ),
    }
}

extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _error: u64) -> ! {
    panic!(
        "EXCEPTION: DOUBLE FAULT, ip {:#x}, sp {:#x}",
        frame.instruction_pointer.as_u64(),
        frame.stack_pointer.as_u64()
    );
}

/// Timer interrupt entry: saves every general register (the same layout as
/// a syscall frame), calls `timer_interrupt`, restores, and returns. Entered
/// on a 16-byte-aligned stack: the CPU pushes 5 qwords and the stub 15, so
/// the `call` is aligned.
#[unsafe(naked)]
unsafe extern "sysv64" fn timer_entry() {
    core::arch::naked_asm!(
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
        "call {handler}",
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
        handler = sym timer_interrupt,
    )
}

/// The timer's work (I1): count the tick, request an executor round,
/// acknowledge the PIC, and, only if the tick interrupted ring 3, let the
/// scheduler preempt the running thread (S1). Interrupts are disabled here.
extern "sysv64" fn timer_interrupt(frame: &SyscallFrame) {
    clock::tick();
    task::wake();

    // SAFETY: this is the handler of IRQ 0, a genuine PIT interrupt; the EOI
    // is sent before any thread switch, so the PIC keeps delivering ticks.
    unsafe { pic::end_of_interrupt(TIMER_IRQ) };

    if frame.is_from_user() {
        crate::scheduler::charge_tick();
        crate::scheduler::preempt();
    }
}

/// COM1 receive interrupt (I1, C1): moves received bytes into the console's
/// lock-free input ring and requests an executor round.
extern "x86-interrupt" fn com1_handler(_frame: InterruptStackFrame) {
    console::receive_interrupt();
    task::wake();
    // SAFETY: this is the handler of IRQ 4, a genuine COM1 interrupt.
    unsafe { pic::end_of_interrupt(COM1_IRQ) };
}

/// IRQ 7 is masked, so it is almost always spurious: acknowledge it only if
/// the master really has it in service.
extern "x86-interrupt" fn master_spurious_handler(_frame: InterruptStackFrame) {
    // SAFETY: IRQ handler, interrupts disabled.
    let in_service = unsafe { pic::in_service(MASTER_SPURIOUS_IRQ) };
    if !in_service {
        return;
    }

    // SAFETY: IRQ 7 is in service, so it is genuine.
    unsafe { pic::end_of_interrupt(MASTER_SPURIOUS_IRQ) };
}

/// A spurious IRQ 15 still went through the master's cascade line, so the
/// master (but not the slave) needs an EOI.
extern "x86-interrupt" fn slave_spurious_handler(_frame: InterruptStackFrame) {
    // SAFETY: IRQ handler, interrupts disabled.
    let in_service = unsafe { pic::in_service(SLAVE_SPURIOUS_IRQ) };

    // A genuine IRQ 15 gets a full EOI; a spurious one acknowledges only the
    // master's cascade IRQ.
    let acknowledged = if in_service {
        SLAVE_SPURIOUS_IRQ
    } else {
        CASCADE_IRQ
    };

    // SAFETY: IRQ handler, interrupts disabled; `acknowledged` is the IRQ the
    // PICs really delivered.
    unsafe { pic::end_of_interrupt(acknowledged) };
}
