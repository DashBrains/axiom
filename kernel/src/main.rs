//! Axiom kernel: the crate root. Boot starts in `boot::kernel_main`.

#![no_std]
#![expect(
    unsafe_code,
    reason = "page tables, port and MMIO access, context switches, and user memory"
)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]
#![no_main]
#![feature(abi_x86_interrupt)]
// Each test image runs one case and leaves most services unused. Dead code is
// checked on the normal image, where everything must be reachable, and on
// `lint-all-cases`, where every case is, so test code no case uses is found.
#![cfg_attr(
    all(feature = "qemu-test", not(feature = "lint-all-cases")),
    expect(
        dead_code,
        reason = "a test image runs one case and leaves most code unused"
    )
)]

extern crate alloc;

// See "Source layout" in docs/ARCHITECTURE.md for subsystem ownership.
mod arch;
mod boot;
mod console;
mod devices;
mod filesystem;
mod ipc;
mod memory;
mod objects;
mod process;
mod scheduler;
mod syscall;
#[cfg(feature = "qemu-test")]
mod tests;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

use bootloader_api::entry_point;

entry_point!(boot::kernel_main, config = &boot::BOOTLOADER_CONFIG);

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
