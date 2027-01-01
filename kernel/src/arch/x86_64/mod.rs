//! x86_64 support: the bootloader adapter, COM1 serial output, descriptor
//! tables, exception and IRQ handlers, user entry, vector state, the APIC
//! timer, paging, interrupt control, halting, the CMOS registers and RDRAND,
//! and QEMU tests.

pub(super) mod boot;
mod calibration;
pub(crate) mod cmos;
pub(super) mod cpu_start;
pub(crate) mod entropy;
mod entry;
pub(super) mod framebuffer;
mod gdt;
pub(super) mod interrupt_signals;
mod interrupts;
mod io_apic;
mod local_apic;
pub(super) mod message_interrupts;
pub(crate) mod paging;
pub(super) mod pci_config;
mod pic;
mod protection;
#[cfg(feature = "qemu-test")]
mod qemu;
pub(crate) mod serial;
#[cfg(feature = "qemu-test")]
pub(crate) mod testing;
pub(crate) mod user;
mod vector;

use core::arch::asm;

use cpu_state::CpuIndex;
use x86_64::VirtAddr;
use x86_64::instructions::interrupts as cpu_interrupts;
pub(crate) use x86_64::instructions::interrupts::without_interrupts;
use x86_64::instructions::port::Port;
use x86_64::instructions::tables::lidt;
use x86_64::structures::DescriptorTablePointer;

pub(crate) use calibration::TICK_HZ;
pub(crate) use cpu_start::stop_for_panic;
pub(crate) use entry::{answer_kernel_entry, confirm_kernel_entry};
pub(crate) use gdt::{
    PortRange, PortRanges, cpu_index, invalidate_ports, mark_ports_dirty, port_refresh_pending,
    ports_enabled, ports_need_refresh, restore_ports,
};
pub(crate) use interrupts::{firmware_ranges, start_interrupts};
pub(crate) use vector::SaveArea;

/// The accesses of devices see the caches of the CPU, so memory that a device
/// reads or writes needs no maintenance.
pub(crate) const HAS_COHERENT_DEVICES: bool = true;

/// Installs the GDT/TSS and the IDT (exceptions and IRQ vectors), with
/// interrupts disabled, sets write protection, the memory types, machine checks, and the
/// registers for entries, and enables x87 and SSE for programs. Call once, early in boot.
pub(crate) fn init() {
    cpu_interrupts::disable();
    #[cfg(feature = "test-cpu-data")]
    testing::cpu_data::before_init();
    #[cfg(feature = "test-exceptions")]
    testing::exceptions::before_init();
    #[cfg(feature = "test-cpu-start")]
    cpu_start::testing::seed_controls();
    gdt::init();
    interrupts::init();
    protection::init();
    vector::init();
}

/// A pointer to the kernel-chosen canonical virtual address `address`.
/// Dereferencing it is up to the caller; an address in the non-canonical
/// hole is sign-extended into the nearest canonical one.
pub(crate) fn pointer_at<T>(address: u64) -> *mut T {
    VirtAddr::new_truncate(address).as_mut_ptr()
}

/// Loads `root` into CR3 of `cpu`, the running one, and publishes it.
///
/// # Safety
///
/// As for [`paging::switch_root`]: a frame-aligned `root` must be the
/// kernel's own table or a live address space whose kernel half matches
/// the kernel's; any other `root` panics. `cpu` must be the CPU that runs this.
pub(crate) unsafe fn switch_address_space(cpu: CpuIndex, root: u64) {
    // SAFETY: forwarded from this function's contract.
    unsafe { paging::switch_root(cpu, root) };
}

/// Sets `RSP0` and the `syscall` entry stack of `cpu`, the running one: the
/// stack used when ring-3 code enters the kernel.
///
/// # Safety
///
/// `top` must be the 16-byte-aligned top of a mapped kernel stack used for
/// nothing else, `cpu` must be the CPU that runs this and may not be running
/// ring-3 code, and interrupts must be masked.
pub(crate) unsafe fn set_kernel_entry_stack(cpu: CpuIndex, top: u64) {
    // SAFETY: forwarded from this function's contract.
    unsafe { gdt::set_kernel_entry_stack(cpu, top) };
    // SAFETY: forwarded from this function's contract.
    unsafe { entry::set_syscall_stack(cpu, top) };
}

/// Masks maskable interrupts.
pub(crate) fn disable_interrupts() {
    cpu_interrupts::disable();
}

/// Whether maskable interrupts are unmasked.
pub(crate) fn interrupts_enabled() -> bool {
    cpu_interrupts::are_enabled()
}

/// Unmasks maskable interrupts.
pub(crate) fn enable_interrupts() {
    cpu_interrupts::enable();
}

/// Enables interrupts and halts until the next one, atomically: `sti` takes
/// effect only after the following `hlt` begins, so an interrupt that is
/// already pending still wakes the CPU.
pub(crate) fn enable_interrupts_and_wait() {
    cpu_interrupts::enable_and_hlt();
}

const I8042_STATUS_COMMAND: u16 = 0x64;
const I8042_INPUT_BUFFER_FULL: u8 = 1 << 1;
const I8042_PULSE_RESET: u8 = 0xFE;

/// Resets the machine: pulses the 8042 reset line, then falls back to a
/// deliberate triple fault. Under QEMU's `-no-reboot`, either makes QEMU exit
/// with status 0.
pub(crate) fn reboot() -> ! {
    cpu_start::stop_for_reboot();
    #[cfg(feature = "test-udev-restart")]
    crate::tests::load_reboot_port_probe();
    gdt::disable_port_bitmap();
    crate::devices::registry::quiet_assigned_for_reboot();
    #[cfg(any(feature = "test-udev-restart", feature = "test-cpu-start"))]
    crate::tests::before_reset();
    #[cfg(feature = "qemu-test")]
    crate::process::stack_room::finish_direct();
    pulse_reset_line();
    triple_fault()
}

/// Asks the 8042 controller to pulse the CPU reset line, then gives the
/// reset time to take effect.
fn pulse_reset_line() {
    let mut controller = Port::<u8>::new(I8042_STATUS_COMMAND);

    // The wait is bounded in case the controller is absent (reads as 0xFF).
    for _ in 0..0x1_0000 {
        // SAFETY: port 0x64 is the 8042's status register, driven only by
        // `reboot`; reading it touches no memory.
        let status = unsafe { controller.read() };
        if status & I8042_INPUT_BUFFER_FULL == 0 {
            break;
        }
    }

    // SAFETY: port 0x64 is the 8042's command register, and the pulse-reset
    // command only resets the CPU; it touches no memory.
    unsafe { controller.write(I8042_PULSE_RESET) };

    for _ in 0..0x10_0000 {
        core::hint::spin_loop();
    }
}

/// Resets the CPU with an empty IDT and a breakpoint, which has no handler
/// and escalates to a triple fault.
fn triple_fault() -> ! {
    let empty = DescriptorTablePointer {
        limit: 0,
        base: VirtAddr::zero(),
    };

    // SAFETY: interrupts are off and this path never returns; the empty
    // table is only ever consulted to find the (missing) handler, so no
    // memory is accessed through it.
    unsafe { lidt(&empty) };
    cpu_interrupts::int3();

    halt_forever()
}

/// Stops the CPU permanently.
pub(crate) fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only masks maskable interrupts and idles the CPU;
        // it touches no memory. Keeping interrupts off means timer IRQs can
        // no longer wake the CPU; the loop re-halts after an NMI.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) };
    }
}
