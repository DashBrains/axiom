//! Axiom kernel: the crate root. The architecture selects the entry.

#![no_std]
#![expect(
    unsafe_code,
    reason = "page tables, port and MMIO access, context switches, and user memory"
)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]
// A lock without a rank is refused (`clippy.toml`, A6).
#![warn(clippy::disallowed_types)]
#![no_main]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
// Each test image runs one case and leaves most services unused. Dead code is
// checked on the normal image, where everything must be reachable, and on
// `lint-all-cases`, where every case is, so test code no case uses is found.
#![cfg_attr(
    all(
        target_arch = "x86_64",
        feature = "qemu-test",
        not(feature = "lint-all-cases")
    ),
    expect(
        dead_code,
        reason = "a test image runs one case and leaves most code unused"
    )
)]

#[cfg(target_arch = "x86_64")]
extern crate alloc;

// See "Source layout" in docs/ARCHITECTURE.md for subsystem ownership.
mod arch;
#[cfg(target_arch = "x86_64")]
mod boot;
#[cfg(target_arch = "x86_64")]
mod console;
#[cfg(target_arch = "x86_64")]
mod devices;
#[cfg(target_arch = "x86_64")]
mod filesystem;
#[cfg(target_arch = "x86_64")]
mod ipc;
#[cfg(target_arch = "x86_64")]
mod memory;
#[cfg(target_arch = "x86_64")]
mod objects;
#[cfg(target_arch = "x86_64")]
mod process;
#[cfg(target_arch = "x86_64")]
mod scheduler;
#[cfg(target_arch = "x86_64")]
mod synchronization;
#[cfg(target_arch = "x86_64")]
mod syscall;
#[cfg(all(target_arch = "x86_64", feature = "qemu-test"))]
mod tests;

use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_arch = "aarch64")]
use arch::force_write_fmt;
#[cfg(target_arch = "x86_64")]
use console::force_write_fmt;

const BOOT_BANNER: &str = "Axiom: booted";

static PANICKING: AtomicBool = AtomicBool::new(false);

/// Disables interrupts, prints the panic message and location without
/// allocating, then exits QEMU with failure (test images) or halts (normal
/// images). A panic raised while reporting skips straight to the stop.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    arch::disable_interrupts();
    if !PANICKING.swap(true, Ordering::SeqCst) {
        match info.location() {
            Some(location) => force_write_fmt(format_args!(
                "\nKERNEL PANIC at {location}: {}\n",
                info.message()
            )),
            None => force_write_fmt(format_args!("\nKERNEL PANIC: {}\n", info.message())),
        }
        arch::draw_panic(info);
    }

    #[cfg(feature = "qemu-test")]
    arch::testing::exit(arch::testing::ExitCode::Failure);
    #[cfg(not(feature = "qemu-test"))]
    arch::halt_forever();
}
