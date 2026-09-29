//! x86_64 support: port I/O, COM1 serial output, descriptor tables, exception
//! handlers, paging, halting, and QEMU test exit.

mod gdt;
mod interrupts;
pub mod paging;
mod port;
#[cfg(feature = "qemu-test")]
pub mod qemu;
pub mod serial;
#[cfg(any(
    feature = "test-breakpoint",
    feature = "test-page-fault",
    feature = "test-double-fault"
))]
pub mod testing;

use core::arch::asm;

/// Installs the GDT/TSS and the exception IDT. Call once, early in boot.
pub fn init() {
    gdt::init();
    interrupts::init();
}

/// Stops the CPU permanently.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only masks maskable interrupts and idles the CPU;
        // it touches no memory. No hardware IRQs are routed yet, so interrupts
        // stay disabled. The loop re-halts if an NMI wakes the CPU.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
