//! Minimal polled, output-only 16550 UART driver for COM1.

use super::port::{inb, outb};

const COM1_BASE: u16 = 0x3F8;

const REG_DATA: u16 = 0;
const REG_INTERRUPT_ENABLE: u16 = 1;
const REG_FIFO_CONTROL: u16 = 2;
const REG_LINE_CONTROL: u16 = 3;
const REG_MODEM_CONTROL: u16 = 4;
const REG_LINE_STATUS: u16 = 5;

const LINE_CONTROL_DLAB: u8 = 0x80;
const LINE_CONTROL_8N1: u8 = 0x03;
/// Divisor for 38400 baud from the 115200 Hz base clock.
const BAUD_DIVISOR: u16 = 3;
/// Enable and clear both FIFOs, 14-byte threshold.
const FIFO_ENABLE_CLEAR: u8 = 0xC7;
/// Assert DTR and RTS; leave OUT2 (the IRQ gate) off.
const MODEM_DTR_RTS: u8 = 0x03;
const LINE_STATUS_TX_EMPTY: u8 = 1 << 5;

/// Exclusive handle to a UART's registers.
pub struct SerialPort {
    base: u16,
}

impl SerialPort {
    /// Initializes COM1 for 38400 baud, 8N1, FIFOs on, interrupts off.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no other code accesses COM1's registers
    /// while the returned value exists (at most one `SerialPort` for COM1).
    pub unsafe fn com1() -> Self {
        let port = Self { base: COM1_BASE };
        let [divisor_low, divisor_high] = BAUD_DIVISOR.to_le_bytes();
        // SAFETY: the caller grants exclusive access to COM1; these writes
        // only reconfigure the UART and leave its interrupts disabled.
        unsafe {
            port.write_reg(REG_INTERRUPT_ENABLE, 0x00);
            port.write_reg(REG_LINE_CONTROL, LINE_CONTROL_DLAB);
            port.write_reg(REG_DATA, divisor_low);
            port.write_reg(REG_INTERRUPT_ENABLE, divisor_high);
            port.write_reg(REG_LINE_CONTROL, LINE_CONTROL_8N1);
            port.write_reg(REG_FIFO_CONTROL, FIFO_ENABLE_CLEAR);
            port.write_reg(REG_MODEM_CONTROL, MODEM_DTR_RTS);
        }
        port
    }

    /// Writes `text`, translating `\n` to `\r\n` for serial terminals.
    pub fn write_str(&mut self, text: &str) {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
    }

    fn write_byte(&mut self, byte: u8) {
        // SAFETY: `self` owns this UART exclusively (see `com1`). Polling the
        // line status and writing the data register touch no memory. A
        // missing UART reads as 0xFF, so the loop cannot spin forever.
        unsafe {
            while inb(self.base + REG_LINE_STATUS) & LINE_STATUS_TX_EMPTY == 0 {
                core::hint::spin_loop();
            }
            self.write_reg(REG_DATA, byte);
        }
    }

    /// # Safety
    ///
    /// `self` must own this UART exclusively.
    unsafe fn write_reg(&self, reg: u16, value: u8) {
        // SAFETY: forwarded from this function's contract.
        unsafe { outb(self.base + reg, value) };
    }
}
