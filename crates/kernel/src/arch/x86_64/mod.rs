//! x86_64 support: port I/O, COM1 serial output, halting, and QEMU test exit.

mod port;
#[cfg(feature = "qemu-test")]
pub mod qemu;
pub mod serial;

use core::arch::asm;

/// Stops the CPU permanently.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only masks maskable interrupts and idles the CPU;
        // it touches no memory. No IDT is installed yet, so interrupts must
        // stay disabled. The loop re-halts if an NMI wakes the CPU.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
