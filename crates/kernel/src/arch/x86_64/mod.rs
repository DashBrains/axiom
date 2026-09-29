//! x86_64 support: port I/O, COM1 serial output, descriptor tables, exception
//! and IRQ handlers, the PIC/PIT timer, paging, interrupt control, halting,
//! and QEMU test exit.

mod gdt;
mod interrupts;
pub mod paging;
mod pic;
mod pit;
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
use core::sync::atomic::{AtomicBool, Ordering};

use x86_64::instructions::interrupts as cpu_interrupts;

pub use pit::TICK_HZ;

/// Installs the GDT/TSS and the IDT (exceptions and IRQ vectors), with
/// interrupts disabled. Call once, early in boot.
pub fn init() {
    cpu_interrupts::disable();
    gdt::init();
    interrupts::init();
}

static TIMER_STARTED: AtomicBool = AtomicBool::new(false);

/// Remaps and masks the PICs, starts the PIT, and enables interrupts. Call
/// after [`init`]; later calls do nothing.
pub fn start_timer() {
    if TIMER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: `init` disabled interrupts and nothing has enabled them yet;
    // the swap above makes this the only PIC/PIT programming ever done.
    unsafe {
        pic::init();
        pit::init();
    }
    cpu_interrupts::enable();
}

/// Masks maskable interrupts.
pub fn disable_interrupts() {
    cpu_interrupts::disable();
}

/// Unmasks maskable interrupts.
pub fn enable_interrupts() {
    cpu_interrupts::enable();
}

/// Enables interrupts and halts until the next one, atomically: `sti` takes
/// effect only after the following `hlt` begins, so an interrupt that is
/// already pending still wakes the CPU.
pub fn enable_interrupts_and_wait() {
    cpu_interrupts::enable_and_hlt();
}

/// Stops the CPU permanently.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only masks maskable interrupts and idles the CPU;
        // it touches no memory. Keeping interrupts off means timer IRQs can
        // no longer wake the CPU; the loop re-halts after an NMI.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
