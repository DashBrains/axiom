//! IDT: breakpoint, page fault, and double fault exceptions, plus the PIC
//! timer IRQ and the spurious IRQ 7/15 vectors.
//!
//! Handlers stay minimal and allocation-free. Breakpoint reports and returns;
//! page fault and double fault are fatal and go through the panic path. IRQ
//! handlers only update atomics and acknowledge the PIC (docs/invariants.md,
//! I1).

use spin::Once;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

use super::gdt::DOUBLE_FAULT_IST_INDEX;
use super::pic;
use crate::{clock, console, task};

const TIMER_IRQ: u8 = 0;
const MASTER_SPURIOUS_IRQ: u8 = 7;
const SLAVE_SPURIOUS_IRQ: u8 = 15;
const CASCADE_IRQ: u8 = 2;

static IDT: Once<InterruptDescriptorTable> = Once::new();

pub fn init() {
    let idt = IDT.call_once(|| {
        let mut idt = InterruptDescriptorTable::new();
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);
        // SAFETY: `gdt::init` has loaded a TSS whose IST slot
        // `DOUBLE_FAULT_IST_INDEX` points at a dedicated stack used by no
        // other handler.
        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(DOUBLE_FAULT_IST_INDEX);
        }
        idt[pic::MASTER_OFFSET + TIMER_IRQ].set_handler_fn(timer_handler);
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

extern "x86-interrupt" fn page_fault_handler(
    frame: InterruptStackFrame,
    error: PageFaultErrorCode,
) {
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

extern "x86-interrupt" fn timer_handler(_frame: InterruptStackFrame) {
    clock::tick();
    task::wake();
    // SAFETY: this is the handler of IRQ 0, a genuine PIT interrupt.
    unsafe { pic::end_of_interrupt(TIMER_IRQ) };
}

/// IRQ 7 is masked, so it is almost always spurious: acknowledge it only if
/// the master really has it in service.
extern "x86-interrupt" fn master_spurious_handler(_frame: InterruptStackFrame) {
    // SAFETY: IRQ handler, interrupts disabled; the EOI is sent only for a
    // genuine IRQ 7.
    unsafe {
        if pic::in_service(MASTER_SPURIOUS_IRQ) {
            pic::end_of_interrupt(MASTER_SPURIOUS_IRQ);
        }
    }
}

/// A spurious IRQ 15 still went through the master's cascade line, so the
/// master (but not the slave) needs an EOI.
extern "x86-interrupt" fn slave_spurious_handler(_frame: InterruptStackFrame) {
    // SAFETY: IRQ handler, interrupts disabled; a genuine IRQ 15 gets a full
    // EOI, and a spurious one acknowledges only the master's cascade IRQ.
    unsafe {
        if pic::in_service(SLAVE_SPURIOUS_IRQ) {
            pic::end_of_interrupt(SLAVE_SPURIOUS_IRQ);
        } else {
            pic::end_of_interrupt(CASCADE_IRQ);
        }
    }
}
