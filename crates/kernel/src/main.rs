//! Axiom kernel entry point.

#![no_std]
#![no_main]

mod arch;

use bootloader_api::{BootInfo, entry_point};
use core::panic::PanicInfo;

entry_point!(kernel_main);

fn kernel_main(_boot_info: &'static mut BootInfo) -> ! {
    // SAFETY: this is the only COM1 user; the kernel runs on one CPU with
    // interrupts disabled, so nothing else can touch the UART.
    let mut serial = unsafe { arch::serial::SerialPort::com1() };
    serial.write_str("Axiom: booted\n");

    #[cfg(feature = "qemu-test")]
    arch::qemu::exit(arch::qemu::ExitCode::Success);
    #[cfg(not(feature = "qemu-test"))]
    arch::halt_forever();
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    arch::halt_forever()
}
