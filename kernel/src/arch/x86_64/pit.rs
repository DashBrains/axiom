//! 8254 PIT channel 0 as the periodic timer on IRQ 0.

use super::port::outb;

const CHANNEL0_DATA: u16 = 0x40;
const COMMAND: u16 = 0x43;
/// Channel 0, low byte then high byte, mode 2 (rate generator), binary.
const CHANNEL0_RATE_GENERATOR: u8 = 0b0011_0100;
const INPUT_HZ: u32 = 1_193_182;

/// Nominal tick rate. The divisor makes the real rate 100.007 Hz.
pub(crate) const TICK_HZ: u32 = 100;
const DIVISOR: u32 = INPUT_HZ / TICK_HZ;
const _: () = assert!(DIVISOR >= 1 && DIVISOR <= u16::MAX as u32);

/// Starts channel 0 at [`TICK_HZ`].
///
/// # Safety
///
/// Interrupts must be disabled, and nothing else may program the PIT
/// concurrently.
pub(super) unsafe fn init() {
    let [low, high] = (DIVISOR as u16).to_le_bytes();
    // SAFETY: the caller guarantees exclusive, interrupt-free access to the
    // PIT; the command selects channel 0, and the two data writes load its
    // divisor.
    unsafe {
        outb(COMMAND, CHANNEL0_RATE_GENERATOR);
        outb(CHANNEL0_DATA, low);
        outb(CHANNEL0_DATA, high);
    }
}
