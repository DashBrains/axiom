//! QEMU `isa-debug-exit` device for deterministic test termination.
//!
//! Compiled only with the `qemu-test` feature, so normal images never write
//! to this port. `tools/test-serial.sh` attaches the device at
//! `iobase=0xf4,iosize=0x04`.

use x86_64::instructions::port::Port;

use super::halt_forever;

const ISA_DEBUG_EXIT_PORT: u16 = 0xF4;

/// Value written to the exit device. QEMU exits with host status
/// `(value << 1) | 1`.
#[derive(Clone, Copy)]
#[repr(u32)]
pub(crate) enum ExitCode {
    /// Host status 33.
    Success = 0x10,
    /// Host status 35.
    Failure = 0x11,
}

/// Terminates QEMU with `code`. If the device is absent, the write is
/// ignored and the CPU halts instead.
pub(crate) fn exit(code: ExitCode) -> ! {
    // SAFETY: test images run only under tools/test-serial.sh, which maps
    // isa-debug-exit at this port; the write terminates the VM and touches no
    // guest memory. Without the device, x86 ignores writes to unused ports.
    unsafe { Port::<u32>::new(ISA_DEBUG_EXIT_PORT).write(code as u32) };

    halt_forever()
}
