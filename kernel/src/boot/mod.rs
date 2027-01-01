//! Boot: the data an architecture hands over and the initialization order (A1).
//!
//! `kernel_main` brings up each subsystem once, in dependency order, then
//! hands the boot context to the test runner or the kernel shell.

use core::ops::Range;

use crate::console::boot_log;
use crate::process::{loader, usermode};
use crate::{arch, console, devices, filesystem, memory, objects, scheduler};

/// One range of physical memory, `start` inclusive and `end` exclusive.
#[derive(Clone, Copy)]
pub(crate) struct MemoryRegion {
    pub start: u64,
    pub end: u64,
    pub kind: MemoryRegionKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryRegionKind {
    /// RAM that nothing uses. The frame allocator hands it out.
    Usable,
    /// RAM that holds boot-time data the kernel keeps, such as the kernel
    /// image, page tables, stacks, and the archive. Neither the frame
    /// allocator nor a device mapping may take it.
    KernelReserved,
    /// RAM retained by firmware. Only the checked firmware copy may read it.
    FirmwareRam,
    /// Device memory reported by the firmware.
    DeviceMemory,
    /// Reserved memory whose use is unspecified.
    OtherReserved,
}

/// What the architecture hands to the common boot sequence. `memory::init`
/// relies on these guarantees for its `unsafe` calls, so every boot adapter
/// has to keep them for the life of the kernel.
pub(crate) struct BootData {
    /// The memory map. No `Usable` region holds the kernel image, a page
    /// table in use, a stack, boot data, or the archive.
    pub regions: arch::RegionMap,
    /// Where the kernel's page table maps all physical memory: physical
    /// address `p` at `offset + p`, writable and never changed. `None` if
    /// the boot environment made no such mapping, and then boot fails.
    pub physical_memory_offset: Option<u64>,
    /// The boot archive, mapped for the life of the kernel and never written.
    pub archive: Option<&'static [u8]>,
    /// Physical address of the firmware's ACPI root pointer.
    pub acpi_root: Option<u64>,
    /// Full virtual range of the loader's framebuffer mapping.
    pub framebuffer_mapping: Option<Range<u64>>,
    /// Validated display mapping, when supplied by the loader.
    pub framebuffer: Option<arch::Framebuffer>,
}

/// The common kernel entry point, called once by the architecture.
pub(crate) fn kernel_main(mut data: BootData) -> ! {
    if let Some(framebuffer) = data.framebuffer.take() {
        console::framebuffer::init(framebuffer);
    }
    console::init();
    arch::init();
    init_memory(&data);
    #[cfg(feature = "qemu-test")]
    crate::process::stack_room::init_boot_stack();
    init_filesystem();
    init_objects();
    init_usermode();
    init_scheduler();
    install_boot_programs(data.archive);
    announce_boot();
    start_interrupts_and_devices(data.acpi_root);
    mount_disk();
    run(data.acpi_root)
}

fn init_memory(data: &BootData) {
    if let Err(error) = memory::init(data) {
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

fn install_boot_programs(archive: Option<&'static [u8]>) {
    loader::init(archive);
    loader::install_boot_programs();
}

fn announce_boot() {
    boot_log!("{}", crate::BOOT_BANNER);

    match memory::stats() {
        Ok(stats) => boot_log!("Axiom: memory {stats}"),
        Err(error) => boot_log!("Axiom: memory statistics unavailable: {error:?}"),
    }
}

/// Starts interrupts and the timer before devices that use tick deadlines.
fn start_interrupts_and_devices(acpi_root: Option<u64>) {
    if let Err(error) = arch::start_interrupts(acpi_root) {
        panic!("interrupt setup failed: {error:?}");
    }
    devices::init();

    if devices::net::present()
        && let Err(error) = objects::register_net_device()
    {
        boot_log!("Axiom: net: no device object ({error:?})");
    }
}

fn mount_disk() {
    match filesystem::mount_disk() {
        Ok((volume, mode)) => boot_log!(
            "Axiom: /disk: FAT32, {} clusters of {} bytes, {}",
            volume.clusters,
            volume.cluster_bytes(),
            filesystem::mode_name(mode)
        ),
        Err(error) => boot_log!("Axiom: /disk: not mounted ({error:?})"),
    }
}

/// Hands the boot context to the test runner or the kernel shell.
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(unused_variables, reason = "only the test runner takes the ACPI root")
)]
fn run(acpi_root: Option<u64>) -> ! {
    #[cfg(feature = "qemu-test")]
    crate::tests::run(acpi_root);
    #[cfg(not(feature = "qemu-test"))]
    console::shell::run();
}
