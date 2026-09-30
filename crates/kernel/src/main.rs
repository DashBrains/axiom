//! Axiom kernel entry point.

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
// Each test image runs one case and leaves most services unused; dead code is
// checked on the normal image, where everything must be reachable.
#![cfg_attr(feature = "qemu-test", allow(dead_code))]

extern crate alloc;

mod arch;
mod clock;
mod console;
mod fs;
mod loader;
mod memory;
mod objects;
mod process;
#[cfg(feature = "qemu-test")]
mod qemu_tests;
mod scheduler;
mod shell;
mod task;
mod usermode;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{BootInfo, entry_point};

use crate::console::println;

/// Asks the bootloader to map all physical memory, which the paging code uses
/// to reach page tables (docs/invariants.md P1), and to place every mapping it
/// chooses (kernel image, stack, boot info, framebuffer, physical alias) in
/// the upper half below level-4 entry 510. The lower half is left for the user
/// window, and entry 510 for kernel-managed mappings (ADR 0009).
static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config.mappings.dynamic_range_start = Some(0xffff_8000_0000_0000);
    config.mappings.dynamic_range_end = Some(memory::KERNEL_MANAGED_START - 1);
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
    if let Err(error) = fs::init() {
        panic!("file system initialization failed: {error:?}");
    }
    if let Err(error) = objects::init() {
        panic!("object table initialization failed: {error:?}");
    }
    if let Err(error) = usermode::init() {
        panic!("user-mode initialization failed: {error:?}");
    }
    match memory::kernel_root() {
        Ok(root) => scheduler::init(root),
        Err(error) => panic!("scheduler initialization failed: {error:?}"),
    }
    loader::init(boot_info);
    loader::install_boot_programs();
    println!("Axiom: booted");
    report_memory();
    arch::start_timer();

    #[cfg(feature = "qemu-test")]
    qemu_tests::run();
    #[cfg(not(feature = "qemu-test"))]
    shell::run();
}

fn report_memory() {
    match memory::stats() {
        Ok(stats) => println!("Axiom: memory {stats}"),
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
