//! The CMOS chip's registers (index port 0x70, data port 0x71), where the
//! real-time clock lives (M24, ADR 0028). Decoding is the host-tested
//! `cmos-rtc` crate's job; this module only moves bytes.

use x86_64::instructions::interrupts;

use super::port;

const INDEX: u16 = 0x70;
const DATA: u16 = 0x71;
/// Bit 7 of the index disables NMIs; it is always written clear, so NMIs
/// stay enabled.
const REGISTER_MASK: u8 = 0x7F;

/// Reads CMOS register `register` (0–0x7F).
pub(crate) fn read(register: u8) -> u8 {
    interrupts::without_interrupts(|| {
        // SAFETY: ports 0x70 and 0x71 belong to the CMOS chip, and only
        // this function drives them. Selecting a register and reading it
        // touches no memory and no other device, and with interrupts off
        // nothing can select another register in between.
        unsafe {
            port::outb(INDEX, register & REGISTER_MASK);
            port::inb(DATA)
        }
    })
}
