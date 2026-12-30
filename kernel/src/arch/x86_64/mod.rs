//! x86_64 support: the bootloader adapter, COM1 serial output, descriptor
//! tables, exception and IRQ handlers, user entry, the PIC/PIT timer, paging,
//! interrupt control, halting, the CMOS registers and RDRAND, and QEMU tests.

pub(super) mod boot;
pub(crate) mod cmos;
pub(crate) mod entropy;
mod gdt;
mod interrupts;
pub(crate) mod paging;
pub(super) mod pci_config;
mod pic;
mod pit;
#[cfg(feature = "qemu-test")]
mod qemu;
pub(crate) mod serial;
#[cfg(feature = "qemu-test")]
pub(crate) mod testing;
pub(crate) mod user;

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use x86_64::VirtAddr;
use x86_64::instructions::interrupts as cpu_interrupts;
use x86_64::instructions::port::Port;
use x86_64::instructions::tables::lidt;
use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
use x86_64::structures::DescriptorTablePointer;

pub(crate) use pit::TICK_HZ;

/// Installs the GDT/TSS and the IDT (exceptions and IRQ vectors), with
/// interrupts disabled, and disables x87/SIMD. Call once, early in boot.
pub(crate) fn init() {
    cpu_interrupts::disable();
    gdt::init();
    interrupts::init();
    disable_simd();
}

/// Makes any x87 instruction raise #NM and any SSE/AVX instruction raise
/// #UD, so no thread can keep SIMD state the scheduler does not save. Faults
/// from ring 3 are contained (U8).
fn disable_simd() {
    // SAFETY: the kernel is built for x86_64-unknown-none (soft-float, no
    // SSE), so ring 0 never uses x87 or SIMD state; only ring-3 programs that
    // try to use it are affected, and their faults are contained.
    unsafe {
        Cr0::update(|flags| {
            flags.insert(Cr0Flags::EMULATE_COPROCESSOR);
            flags.remove(Cr0Flags::MONITOR_COPROCESSOR);
        });
    }

    // SAFETY: as above: clearing the SSE enables in CR4 only affects ring 3.
    unsafe {
        Cr4::update(|flags| {
            flags.remove(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE | Cr4Flags::OSXSAVE);
        });
    }
}

/// A pointer to the kernel-chosen canonical virtual address `address`.
/// Dereferencing it is up to the caller; an address in the non-canonical
/// hole is sign-extended into the nearest canonical one.
pub(crate) fn pointer_at<T>(address: u64) -> *mut T {
    VirtAddr::new_truncate(address).as_mut_ptr()
}

/// Loads `root` into CR3.
///
/// # Safety
///
/// As for [`paging::switch_root`]: a frame-aligned `root` must be the
/// kernel's own table or a live address space whose kernel half matches
/// the kernel's; any other `root` panics.
pub(crate) unsafe fn switch_address_space(root: u64) {
    // SAFETY: forwarded from this function's contract.
    unsafe { paging::switch_root(root) };
}

static TIMER_STARTED: AtomicBool = AtomicBool::new(false);

/// Remaps and masks the PICs, starts the PIT, and enables interrupts. Call
/// after [`init`]; later calls do nothing.
pub(crate) fn start_timer() {
    if TIMER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: `init` disabled interrupts and nothing has enabled them yet;
    // the swap above makes this the only PIC programming ever done.
    unsafe { pic::init() };

    // SAFETY: as above, for the PIT.
    unsafe { pit::init() };

    cpu_interrupts::enable();
}

/// Sets `RSP0`, the stack used when ring-3 code enters the kernel.
///
/// # Safety
///
/// `top` must be the 16-byte-aligned top of a mapped kernel stack used for
/// nothing else, and no ring-3 code may be running.
pub(crate) unsafe fn set_kernel_entry_stack(top: u64) {
    // SAFETY: forwarded from this function's contract.
    unsafe { gdt::set_kernel_entry_stack(top) };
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
    cpu_interrupts::disable();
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
