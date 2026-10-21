//! The CMOS chip's registers (index port 0x70, data port 0x71), where the
//! real-time clock lives. Decoding is the host-tested `cmos-rtc` crate's job;
//! this module only moves bytes.

use x86_64::instructions::interrupts;
use x86_64::instructions::port::Port;

const INDEX: u16 = 0x70;
const DATA: u16 = 0x71;
/// Bit 7 of the index disables NMIs; it is always written clear, so NMIs
/// stay enabled.
const REGISTER_MASK: u8 = 0x7F;

/// Reads CMOS register `register` (0–0x7F).
pub(crate) fn read(register: u8) -> u8 {
    let mut index = Port::<u8>::new(INDEX);
    let mut data = Port::<u8>::new(DATA);

    // With interrupts off nothing can select another register between the
    // index write and the data read.
    interrupts::without_interrupts(|| {
        // SAFETY: port 0x70 is the CMOS index register, driven only by this
        // function; selecting a register touches no memory.
        unsafe { index.write(register & REGISTER_MASK) };

        // SAFETY: port 0x71 is the CMOS data register, read only by this
        // function, right after the index write above.
        unsafe { data.read() }
    })
}
