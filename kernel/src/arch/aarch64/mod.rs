//! EL1 boot canary for QEMU virt. See ADR 0054 for the interim handoff.

mod serial;
#[cfg(feature = "qemu-test")]
pub(crate) mod testing;

pub(crate) use serial::force_write_fmt;

use boot_handoff::BootHandoff;
use core::arch::{asm, global_asm};

// Include the linker script in rustc dep-info so editing it triggers a relink.
const _: &[u8] = include_bytes!("link.ld");

global_asm!(
    include_str!("entry.S"),
    boot = sym boot,
    sync = sym synchronous_exception,
    fatal = sym fatal_exception,
);

extern "C" fn boot(record: *const BootHandoff) -> ! {
    if record.is_null() || !record.addr().is_multiple_of(8) {
        panic!("invalid boot handoff address");
    }

    // SAFETY: the loader supplies a mapped loader-data page containing an
    // initialized BootHandoff at its start. The kernel never retains it.
    if !unsafe { record.read() }.is_supported() {
        panic!("unsupported boot handoff header");
    }

    force_write_fmt(format_args!("{}\n", crate::BOOT_BANNER));

    #[cfg(feature = "test-panic")]
    panic!("intentional test panic");

    #[cfg(all(feature = "test-breakpoint", not(feature = "test-panic")))]
    {
        // SAFETY: boot installed the EL1 vectors. The synchronous handler
        // advances ELR past this instruction and preserves the registers.
        unsafe { asm!("brk #0", options(preserves_flags)) };
        force_write_fmt(format_args!("test breakpoint: returned\n"));
    }

    #[cfg(all(feature = "qemu-test", not(feature = "test-panic")))]
    testing::exit(testing::ExitCode::Success);
    #[cfg(not(feature = "qemu-test"))]
    halt_forever();
}

extern "C" fn synchronous_exception(syndrome: u64, pc: u64) -> u64 {
    const BRK_AARCH64: u64 = 0x3c;
    if (syndrome >> 26) & 0x3f == BRK_AARCH64 {
        force_write_fmt(format_args!("EXCEPTION: BREAKPOINT at {pc:#x}\n"));
        return pc + 4;
    }

    fatal_exception(4, syndrome, pc);
}

extern "C" fn fatal_exception(vector: u64, syndrome: u64, pc: u64) -> ! {
    #[cfg(feature = "qemu-test")]
    if testing::is_exiting() {
        testing::exit(testing::ExitCode::Failure);
    }

    panic!("EXCEPTION: ARM64 vector {vector}, ESR {syndrome:#x} at {pc:#x}");
}

/// Claims the single CPU's emergency console for a panic report.
pub(crate) fn stop_for_panic() -> bool {
    use core::sync::atomic::{AtomicBool, Ordering};

    static PANICKING: AtomicBool = AtomicBool::new(false);
    !PANICKING.swap(true, Ordering::SeqCst)
}

pub(crate) fn disable_interrupts() {
    // SAFETY: kernel code runs at EL1 and owns the local interrupt state.
    unsafe {
        asm!(
            "msr daifset, #0xf",
            options(nomem, nostack, preserves_flags)
        )
    };
}

pub(crate) fn halt_forever() -> ! {
    disable_interrupts();
    loop {
        // SAFETY: WFI leaves memory and registers intact. The CPU has
        // interrupts masked, and wakeups only return to the stop loop.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
}
