//! x86_64 support: port I/O, COM1 serial output, descriptor tables, exception
//! and IRQ handlers, the PIC/PIT timer, paging, interrupt control, halting,
//! the CMOS registers and RDRAND, and QEMU test exit.

pub(crate) mod cmos;
mod gdt;
mod interrupts;
pub(crate) mod paging;
pub(super) mod pci_config;
mod pic;
mod pit;
mod port;
#[cfg(feature = "qemu-test")]
pub(crate) mod qemu;
pub(crate) mod rdrand;
pub(crate) mod ring3;
pub(crate) mod serial;
#[cfg(any(
    feature = "test-breakpoint",
    feature = "test-page-fault",
    feature = "test-double-fault"
))]
pub(crate) mod testing;

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use x86_64::VirtAddr;
use x86_64::instructions::interrupts as cpu_interrupts;
use x86_64::instructions::tables::lidt;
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
/// #UD, so no thread can keep SIMD state the scheduler does not save (ADR
/// 0012). Faults from ring 3 are contained (U8).
fn disable_simd() {
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
    // SAFETY: the kernel is built for x86_64-unknown-none (soft-float, no
    // SSE), so ring 0 never uses x87 or SIMD state; only ring-3 programs that
    // try to use it are affected, and their faults are contained.
    unsafe {
        Cr0::update(|flags| {
            flags.insert(Cr0Flags::EMULATE_COPROCESSOR);
            flags.remove(Cr0Flags::MONITOR_COPROCESSOR);
        });
        Cr4::update(|flags| {
            flags.remove(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE | Cr4Flags::OSXSAVE);
        });
    }
}

/// Loads `root` into CR3.
///
/// # Safety
///
/// `root` must be the kernel's own table or a live address space whose
/// kernel half matches the kernel's.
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
    // the swap above makes this the only PIC/PIT programming ever done.
    unsafe {
        pic::init();
        pit::init();
    }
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
    // SAFETY: nothing else in the kernel drives the 8042 controller. Polling
    // its status and writing the reset command touch no memory; the wait is
    // bounded in case the controller is absent (reads as 0xFF).
    unsafe {
        for _ in 0..0x1_0000 {
            if port::inb(I8042_STATUS_COMMAND) & I8042_INPUT_BUFFER_FULL == 0 {
                break;
            }
        }
        port::outb(I8042_STATUS_COMMAND, I8042_PULSE_RESET);
    }
    for _ in 0..0x10_0000 {
        core::hint::spin_loop();
    }

    let empty = DescriptorTablePointer {
        limit: 0,
        base: VirtAddr::zero(),
    };
    // SAFETY: interrupts are off and this path never returns. With an empty
    // IDT, the breakpoint cannot be delivered, which escalates to a triple
    // fault, which resets the CPU; no memory is accessed through the table.
    unsafe {
        lidt(&empty);
        asm!("int3", options(nomem, nostack));
    }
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
