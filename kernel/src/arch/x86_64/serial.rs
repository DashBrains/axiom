//! Minimal polled 16550 UART driver for COM1.
//!
//! A `SerialPort` holds nothing but the port base, and every access is port
//! I/O, so two handles writing at once can only interleave bytes; they cannot
//! corrupt memory. Normal code goes through the locked `console`; exception
//! and panic paths may use [`SerialPort::com1_emergency`].

use core::fmt;

use x86_64::instructions::port::Port;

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
/// Enable and clear both FIFOs, 1-byte receive trigger (every byte raises
/// the receive interrupt promptly).
const FIFO_ENABLE_CLEAR: u8 = 0x07;
/// Assert DTR and RTS, and OUT2, which gates the UART's IRQ line.
const MODEM_DTR_RTS_OUT2: u8 = 0x0B;
/// Interrupt on received data only.
const INTERRUPT_RECEIVED_DATA: u8 = 0x01;
const LINE_STATUS_DATA_READY: u8 = 1 << 0;
const LINE_STATUS_TX_EMPTY: u8 = 1 << 5;

/// Handle to a UART's registers.
pub(crate) struct SerialPort {
    base: u16,
}

impl SerialPort {
    /// Initializes COM1 for 38400 baud, 8N1, FIFOs on (1-byte receive
    /// trigger), and the receive-data interrupt enabled. The interrupt reaches
    /// the CPU only once the PIC unmasks IRQ 4.
    ///
    /// # Safety
    ///
    /// Call at most once, before any other COM1 access. No other code may use
    /// COM1 while it is being reprogrammed.
    pub(crate) unsafe fn com1() -> Self {
        let port = Self { base: COM1_BASE };
        let [divisor_low, divisor_high] = BAUD_DIVISOR.to_le_bytes();

        port.write_reg(REG_INTERRUPT_ENABLE, 0x00);
        port.write_reg(REG_LINE_CONTROL, LINE_CONTROL_DLAB);
        port.write_reg(REG_DATA, divisor_low);
        port.write_reg(REG_INTERRUPT_ENABLE, divisor_high);
        port.write_reg(REG_LINE_CONTROL, LINE_CONTROL_8N1);
        port.write_reg(REG_FIFO_CONTROL, FIFO_ENABLE_CLEAR);
        port.write_reg(REG_MODEM_CONTROL, MODEM_DTR_RTS_OUT2);
        port.write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA);

        port
    }

    /// Returns a COM1 handle without reinitializing the UART, for exception
    /// and panic paths that must not wait for the console lock.
    ///
    /// # Safety
    ///
    /// COM1 port I/O cannot violate memory safety, but the caller accepts
    /// that output may interleave with another handle's, or be garbled if
    /// COM1 is still being initialized.
    pub(crate) unsafe fn com1_emergency() -> Self {
        Self { base: COM1_BASE }
    }

    /// Writes `text`, translating `\n` to `\r\n` for serial terminals.
    pub(crate) fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// Writes raw bytes (for example, user output), translating `\n` to
    /// `\r\n`.
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.write_byte(b'\r');
            }
            self.write_byte(byte);
        }
    }

    /// Writes formatted output. The UART cannot fail, so the only error
    /// formatting can raise is a `Display` implementation's own, which
    /// truncates the text and leaves nothing to recover.
    pub(crate) fn write_args(&mut self, args: fmt::Arguments<'_>) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the UART cannot fail; only a Display impl can, and it only truncates"
        )]
        let _ = fmt::Write::write_fmt(self, args);
    }

    /// Reads one received byte, if any. A missing UART reads as 0xFF (always
    /// "ready"), so callers must bound how many bytes they take per poll.
    pub(crate) fn try_read_byte(&mut self) -> Option<u8> {
        if self.read_reg(REG_LINE_STATUS) & LINE_STATUS_DATA_READY == 0 {
            return None;
        }

        Some(self.read_reg(REG_DATA))
    }

    /// Waits for the transmitter to empty, then sends `byte`. A missing UART
    /// reads as 0xFF, so the wait cannot spin forever.
    fn write_byte(&mut self, byte: u8) {
        while self.read_reg(REG_LINE_STATUS) & LINE_STATUS_TX_EMPTY == 0 {
            core::hint::spin_loop();
        }
        self.write_reg(REG_DATA, byte);
    }

    fn write_reg(&self, register: u16, value: u8) {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register write touches no
        // memory.
        unsafe { Port::<u8>::new(self.base + register).write(value) };
    }

    fn read_reg(&self, register: u16) -> u8 {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register read touches no
        // memory.
        unsafe { Port::<u8>::new(self.base + register).read() }
    }
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        SerialPort::write_str(self, text);
        Ok(())
    }
}
