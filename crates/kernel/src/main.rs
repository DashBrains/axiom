//! Axiom kernel entry point.

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

mod arch;
mod console;
#[cfg(feature = "qemu-test")]
mod qemu_tests;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use bootloader_api::{BootInfo, entry_point};

use crate::console::println;

entry_point!(kernel_main);

fn kernel_main(_boot_info: &'static mut BootInfo) -> ! {
    console::init();
    arch::init();
    println!("Axiom: booted");

    #[cfg(feature = "qemu-test")]
    qemu_tests::run();
    #[cfg(not(feature = "qemu-test"))]
    arch::halt_forever();
}

static PANICKING: AtomicBool = AtomicBool::new(false);

/// Prints the panic message and location without allocating, then exits
/// QEMU with failure (test images) or halts (normal images). A panic raised
/// while reporting skips straight to the stop.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    if !PANICKING.swap(true, Ordering::SeqCst) {
        match info.location() {
            Some(location) => console::force_write_fmt(format_args!(
                "\nKERNEL PANIC at {location}: {}\n",
                info.message()
            )),
            None => console::force_write_fmt(format_args!("\nKERNEL PANIC: {}\n", info.message())),
        }
    }

    #[cfg(feature = "qemu-test")]
    arch::qemu::exit(arch::qemu::ExitCode::Failure);
    #[cfg(not(feature = "qemu-test"))]
    arch::halt_forever();
}
