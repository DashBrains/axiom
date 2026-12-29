//! Privileged QEMU test exit through semihosting. Normal images omit it.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use super::{disable_interrupts, force_write_fmt, halt_forever};

static EXITING: AtomicBool = AtomicBool::new(false);

pub(crate) enum ExitCode {
    #[cfg(not(feature = "test-panic"))]
    Success = 33,
    Failure = 35,
}

pub(super) fn is_exiting() -> bool {
    EXITING.load(Ordering::Relaxed)
}

pub(crate) fn exit(code: ExitCode) -> ! {
    const SYS_EXIT_EXTENDED: u64 = 0x20;
    const ADP_STOPPED_APPLICATION_EXIT: u64 = 0x2_0026;

    disable_interrupts();
    if EXITING.swap(true, Ordering::Relaxed) {
        force_write_fmt(format_args!("QEMU test exit failed\n"));
        halt_forever();
    }

    let args = [ADP_STOPPED_APPLICATION_EXIT, code as u64];

    // SAFETY: a test image uses the AArch64 semihosting ABI at EL1. The
    // argument block is valid for the call. If HLT traps, EXITING prevents
    // the exception path from attempting semihosting again.
    unsafe {
        asm!(
            "hlt #0xf000",
            inout("x0") SYS_EXIT_EXTENDED => _,
            in("x1") args.as_ptr(),
        );
    }

    halt_forever();
}
