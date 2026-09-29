//! Axiom kernel entry point.

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

mod arch;
mod clock;
mod console;
mod memory;
#[cfg(feature = "qemu-test")]
mod qemu_tests;
mod task;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{BootInfo, entry_point};

use crate::console::println;

/// Asks the bootloader to map all physical memory, which the paging code uses
/// to reach page tables (see docs/invariants.md).
static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let boot_info: &'static BootInfo = boot_info;
    console::init();
    arch::init();
    if let Err(error) = memory::init(boot_info) {
        panic!("memory initialization failed: {error:?}");
    }
    println!("Axiom: booted");
    report_memory();
    arch::start_timer();

    #[cfg(feature = "qemu-test")]
    qemu_tests::run();
    #[cfg(not(feature = "qemu-test"))]
    {
        let mut executor: task::Executor<'_, 8> = task::Executor::new();
        executor.run()
    }
}

fn report_memory() {
    match memory::stats() {
        Ok(stats) => println!(
            "Axiom: memory {} KiB usable in {} regions, {}/{} frames allocated, heap {}/{} KiB used",
            stats.usable_bytes / 1024,
            stats.regions,
            stats.allocated_frames,
            stats.usable_frames,
            stats.heap_used / 1024,
            stats.heap_size / 1024
        ),
        Err(error) => println!("Axiom: memory statistics unavailable: {error:?}"),
    }
}

static PANICKING: AtomicBool = AtomicBool::new(false);

/// Disables interrupts, prints the panic message and location without
/// allocating, then exits QEMU with failure (test images) or halts (normal
/// images). A panic raised while reporting skips straight to the stop.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    arch::disable_interrupts();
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
