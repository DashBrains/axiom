//! Exception IDT: breakpoint, page fault, and double fault.
//!
//! Handlers stay minimal and allocation-free. Breakpoint reports and returns;
//! page fault and double fault are fatal and go through the panic path.

use spin::Once;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

use super::gdt::DOUBLE_FAULT_IST_INDEX;
use crate::console;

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
