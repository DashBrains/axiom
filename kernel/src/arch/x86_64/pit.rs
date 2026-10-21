//! 8254 PIT channel 0 as the periodic timer on IRQ 0.

use x86_64::instructions::port::Port;

const CHANNEL0_DATA: u16 = 0x40;
const COMMAND: u16 = 0x43;
/// Channel 0, low byte then high byte, mode 2 (rate generator), binary.
const CHANNEL0_RATE_GENERATOR: u8 = 0b0011_0100;
const INPUT_HZ: u32 = 1_193_182;

/// Nominal tick rate. The divisor makes the real rate 100.007 Hz.
pub(crate) const TICK_HZ: u32 = 100;

/// The channel's 16-bit reload value as (low, high) bytes.
const DIVISOR_BYTES: [u8; 2] = {
    let [low, high, upper_low, upper_high] = (INPUT_HZ / TICK_HZ).to_le_bytes();
    assert!(
        upper_low == 0 && upper_high == 0,
        "the divisor fits 16 bits"
    );
    assert!(low != 0 || high != 0, "the divisor is at least 1");
    [low, high]
};

/// Starts channel 0 at [`TICK_HZ`].
///
/// # Safety
///
/// Interrupts must be disabled, and nothing else may program the PIT
/// concurrently.
pub(super) unsafe fn init() {
    let [low, high] = DIVISOR_BYTES;

    write(COMMAND, CHANNEL0_RATE_GENERATOR);
    write(CHANNEL0_DATA, low);
    write(CHANNEL0_DATA, high);
}

/// Writes one PIT register.
fn write(register: u16, value: u8) {
    // SAFETY: ports 0x40 (channel 0 data) and 0x43 (mode/command) belong to
    // the PIT, which only this module programs, and `init`'s contract gives
    // it exclusive, interrupt-free access. The writes touch no memory.
    unsafe { Port::<u8>::new(register).write(value) };
}
