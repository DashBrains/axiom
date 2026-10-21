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
/// window, and entry 510 for kernel-managed mappings.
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
    init_memory(boot_info);
    init_filesystem();
    init_objects();
    init_usermode();
    init_scheduler();
    install_boot_programs(boot_info);
    announce_boot();
    start_timer_and_devices();
    mount_disk();
    run()
}

fn init_memory(boot_info: &'static BootInfo) {
    if let Err(error) = memory::init(boot_info) {
        panic!("boot order (A1): memory initialization failed: {error:?}");
    }
}

fn init_filesystem() {
    if let Err(error) = filesystem::init() {
        panic!("boot order (A1): file system initialization failed: {error:?}");
    }
}

fn init_objects() {
    if let Err(error) = objects::init() {
        panic!("boot order (A1): object table initialization failed: {error:?}");
    }
}

fn init_usermode() {
    if let Err(error) = usermode::init() {
        panic!("boot order (A1): user-mode initialization failed: {error:?}");
    }
}

fn init_scheduler() {
    match memory::kernel_root() {
        Ok(root) => scheduler::init(root),
        Err(error) => panic!("boot order (A1): scheduler initialization failed: {error:?}"),
    }
}

fn install_boot_programs(boot_info: &'static BootInfo) {
    loader::init(boot_info);
    loader::install_boot_programs();
}

fn announce_boot() {
    println!("Axiom: booted");

    match memory::stats() {
        Ok(stats) => println!("Axiom: memory {stats}"),
        Err(error) => println!("Axiom: memory statistics unavailable: {error:?}"),
    }
}

/// Starts the timer, then the devices: their requests are bounded by timer
/// ticks.
fn start_timer_and_devices() {
    arch::start_timer();
    devices::init();

    if devices::net::present()
        && let Err(error) = objects::register_net_device()
    {
        println!("Axiom: net: no device object ({error:?})");
    }
}

fn mount_disk() {
    match filesystem::mount_disk() {
        Ok((volume, mode)) => println!(
            "Axiom: /disk: FAT32, {} clusters of {} bytes, {}",
            volume.clusters,
            volume.cluster_bytes(),
            filesystem::mode_name(mode)
        ),
        Err(error) => println!("Axiom: /disk: not mounted ({error:?})"),
    }
}

/// Hands the boot context to the test runner or the kernel shell.
fn run() -> ! {
    #[cfg(feature = "qemu-test")]
    crate::tests::run();
    #[cfg(not(feature = "qemu-test"))]
    console::shell::run();
}
