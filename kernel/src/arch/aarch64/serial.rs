//! Emergency output on the PL011 that QEMU virt firmware has initialized.

use core::fmt::{self, Write};
use core::mem::offset_of;

#[repr(C)]
struct Registers {
    data: u32,
    _reserved: [u32; 5],
    flags: u32,
}

struct Pl011;

impl Pl011 {
    const BASE: usize = 0x0900_0000;
    const DATA: *mut u32 = (Self::BASE + offset_of!(Registers, data)) as *mut u32;
    const FLAGS: *const u32 = (Self::BASE + offset_of!(Registers, flags)) as *const u32;
    const TX_FULL: u32 = 1 << 5;

    fn put(byte: u8) -> fmt::Result {
        for _ in 0..4096 {
            // SAFETY: virt-8.2 firmware maps the PL011 registers at this
            // address as device memory. UARTFR supports 32-bit reads.
            let flags = unsafe { Self::FLAGS.read_volatile() };
            if flags & Self::TX_FULL == 0 {
                // SAFETY: UARTDR in the same PL011 mapping accepts 32-bit
                // writes. The transmit FIFO has room.
                unsafe { Self::DATA.write_volatile(u32::from(byte)) };
                return Ok(());
            }
        }
        Err(fmt::Error)
    }
}

struct EmergencyWriter {
    remaining: usize,
}

impl Write for EmergencyWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.remaining = self.remaining.checked_sub(1).ok_or(fmt::Error)?;
            if byte == b'\n' {
                Pl011::put(b'\r')?;
            }
            Pl011::put(byte)?;
        }
        Ok(())
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "emergency serial is best effort"
)]
pub(crate) fn force_write_fmt(args: fmt::Arguments<'_>) {
    let _ = EmergencyWriter { remaining: 1024 }.write_fmt(args);
}
