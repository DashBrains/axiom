//! Boot: the bootloader configuration and the initialization order (A1).
//!
//! `kernel_main` brings up each subsystem once, in dependency order, then
//! hands the boot context to the test runner or the kernel shell.

use bootloader_api::BootInfo;
use bootloader_api::config::{BootloaderConfig, Mapping};

use crate::console::println;
use crate::process::{loader, usermode};
use crate::{arch, console, devices, filesystem, memory, objects, scheduler};

/// Asks the bootloader to map all physical memory, which the paging code uses
/// to reach page tables (docs/invariants.md P1), and to place every mapping it
/// chooses (kernel image, stack, boot info, framebuffer, physical alias) in
/// the upper half below level-4 entry 510. The lower half is left for the user
/// window, and entry 510 for kernel-managed mappings (ADR 0009).
pub(crate) static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config.mappings.dynamic_range_start = Some(0xffff_8000_0000_0000);
    config.mappings.dynamic_range_end = Some(memory::KERNEL_MANAGED_START - 1);
    config
};

/// The kernel entry point, called once by the bootloader.
pub(crate) fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    let boot_info: &'static BootInfo = boot_info;
    console::init();
    arch::init();
    if let Err(error) = memory::init(boot_info) {
        panic!("memory initialization failed: {error:?}");
    }
    if let Err(error) = filesystem::init() {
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
    // Device requests are bounded by timer ticks, so this follows the timer.
    devices::init();
    if devices::net::present()
        && let Err(error) = objects::register_net_device()
    {
        println!("Axiom: net: no device object ({error:?})");
    }
    match filesystem::mount_disk() {
        Ok((volume, mode)) => println!(
            "Axiom: /disk: FAT32, {} clusters of {} bytes, {}",
            volume.clusters,
            volume.cluster_bytes(),
            filesystem::mode_name(mode)
        ),
        Err(error) => println!("Axiom: /disk: not mounted ({error:?})"),
    }

    #[cfg(feature = "qemu-test")]
    crate::tests::run();
    #[cfg(not(feature = "qemu-test"))]
    console::shell::run();
}

fn report_memory() {
    match memory::stats() {
        Ok(stats) => println!("Axiom: memory {stats}"),
        Err(error) => println!("Axiom: memory statistics unavailable: {error:?}"),
    }
}
