//! Minimal polled 16550 UART driver for COM1.
//!
//! A `SerialPort` holds nothing but the port base, and every access is port
//! I/O, so two handles writing at once can only interleave bytes; they cannot
//! corrupt memory. Normal code goes through the locked `console`; exception
//! and panic paths may use [`SerialPort::unlocked`].

mod transmit;

use core::fmt;
#[cfg(feature = "test-udev-negative")]
use core::sync::atomic::AtomicU16;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use abi::device::SERIAL_PRESENT;

use x86_64::instructions::port::Port;

use self::transmit::{UART_ABSENT, emergency_ready, ordinary_ready};
use super::message_interrupts::InterruptSource;
use super::{interrupts_enabled, without_interrupts};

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
/// UART LSR bits for overrun, parity, framing and break, in ABI flag order.
const LINE_STATUS_ERRORS: u8 = 0x1e;
static INPUT_OWNED: AtomicBool = AtomicBool::new(false);
static INPUT_ERRORS: AtomicU8 = AtomicU8::new(0);
const EMERGENCY_BYTES: usize = 1024;

/// Handle to a UART's registers.
pub(crate) struct SerialPort {
    base: u16,
}

impl SerialPort {
    /// Initializes COM1 for 38400 baud, 8N1, FIFOs on (1-byte receive
    /// trigger), and the receive-data interrupt enabled. The interrupt reaches
    /// the CPU only once interrupt setup unmasks the COM1 route.
    ///
    /// # Safety
    ///
    /// Call at most once, before any other COM1 access. No other code may use
    /// COM1 while it is being reprogrammed.
    pub(crate) unsafe fn initialize() -> Self {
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

    /// Returns a COM1 handle without reinitializing the UART, for receive IRQs and
    /// emergency output without taking the console lock.
    ///
    /// # Safety
    ///
    /// COM1 port I/O cannot violate memory safety, but the caller accepts
    /// that output may interleave with another handle's, or be garbled if
    /// COM1 is still being initialized.
    pub(crate) unsafe fn unlocked() -> Self {
        Self { base: COM1_BASE }
    }

    /// Writes `text`, translating `\n` to `\r\n` for serial terminals.
    pub(crate) fn write_str(&mut self, text: &str) {
        self.write_bytes(text.as_bytes());
    }

    /// Writes raw bytes (for example, user output), translating `\n` to
    /// `\r\n`.
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "raw output is best effort when COM1 is absent"
        )]
        let _ = self.try_write_bytes(bytes);
    }

    fn try_write_bytes(&self, bytes: &[u8]) -> fmt::Result {
        for &byte in bytes {
            write_text_byte(byte, |wire_byte| self.write_byte(wire_byte))?;
        }
        Ok(())
    }

    /// Writes formatted output until it finishes, the UART is absent,
    /// or formatting returns an error.
    pub(crate) fn write_args(&mut self, args: fmt::Arguments<'_>) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a failed diagnostic has no alternate serial destination"
        )]
        let _ = fmt::Write::write_fmt(self, args);
    }

    /// Writes an emergency diagnostic with a fixed output budget.
    pub(crate) fn write_bounded_args(&mut self, args: fmt::Arguments<'_>) {
        let mut writer = EmergencyWriter {
            port: self,
            remaining: EMERGENCY_BYTES,
        };
        #[expect(
            clippy::let_underscore_must_use,
            reason = "an emergency diagnostic can be truncated"
        )]
        let _ = fmt::Write::write_fmt(&mut writer, args);
    }

    /// Reads one received byte, if any.
    pub(crate) fn try_read_byte(&mut self) -> Option<u8> {
        let status = self.read_reg(REG_LINE_STATUS);
        if status == UART_ABSENT || status & LINE_STATUS_DATA_READY == 0 {
            return None;
        }

        Some(self.read_reg(REG_DATA))
    }

    fn write_byte(&self, byte: u8) -> fmt::Result {
        if !ordinary_ready(|| {
            // A port owner cannot change while this boot-CPU kernel code runs.
            if input_owned() {
                without_interrupts(|| self.read_input_status())
            } else {
                self.read_reg(REG_LINE_STATUS)
            }
        }) {
            return Err(fmt::Error);
        }

        self.write_reg(REG_DATA, byte);
        Ok(())
    }

    /// An LSR read clears errors. A writer must keep them for the owning driver.
    /// The boot CPU does the read and the save with interrupts masked.
    fn read_input_status(&self) -> u8 {
        let status = self.read_reg(REG_LINE_STATUS);
        keep_input_errors(status);
        status
    }

    fn write_reg(&self, register: u16, value: u8) {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register write touches no
        // memory.
        unsafe { Port::<u8>::new(self.base + register).write(value) };
        #[cfg(feature = "test-udev-negative")]
        if register == REG_INTERRUPT_ENABLE {
            let trace = TEST_REARM_TRACE.load(Ordering::Relaxed);
            if trace != 0 {
                TEST_REARM_TRACE.store((trace << 2) | value, Ordering::Relaxed);
            }
        }
    }

    fn read_reg(&self, register: u16) -> u8 {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register read touches no
        // memory.
        let value = unsafe { Port::<u8>::new(self.base + register).read() };
        #[cfg(feature = "test-udev-negative")]
        if register == REG_LINE_STATUS {
            return value | TEST_STATUS_ERRORS.swap(0, Ordering::Relaxed);
        }
        value
    }
}

/// Whether the serial handler should count an edge instead of draining input.
pub(super) fn input_owned() -> bool {
    INPUT_OWNED.load(Ordering::Relaxed)
}

fn keep_input_errors(status: u8) {
    let errors = status & LINE_STATUS_ERRORS;
    if errors != 0 && status != UART_ABSENT && input_owned() {
        INPUT_ERRORS.fetch_or(errors, Ordering::Relaxed);
    }
}

/// Gives the receiver to the serial driver. Called in the publishing object hold
/// on the boot CPU, with interrupts masked.
pub(crate) fn claim_input() {
    debug_assert!(!interrupts_enabled());
    InterruptSource::open_serial();
    INPUT_ERRORS.store(0, Ordering::Relaxed);
    INPUT_OWNED.store(true, Ordering::Relaxed);

    // SAFETY: the console already initialized the port, and this only reads status.
    let port = unsafe { SerialPort::unlocked() };
    #[cfg(feature = "test-udev-negative")]
    prepare_test_claim(&port);
    let status = port.read_reg(REG_LINE_STATUS);
    if status != UART_ABSENT && status & LINE_STATUS_DATA_READY != 0 {
        keep_input_errors(status);
        // A byte can already be waiting even if its edge has been taken.
        InterruptSource::serial_delivery();
    }
}

/// Takes one byte and its saved status for the current owner. Interrupts are
/// masked on the boot CPU across the LSR and data reads.
pub(crate) fn read_input() -> u32 {
    debug_assert!(!interrupts_enabled());
    debug_assert!(input_owned());
    // SAFETY: the console already initialized the port, and these reads touch
    // only the receiver.
    let port = unsafe { SerialPort::unlocked() };
    let status = port.read_input_status();
    if status == UART_ABSENT || status & LINE_STATUS_DATA_READY == 0 {
        return 0;
    }

    let byte = port.read_reg(REG_DATA);
    let errors = INPUT_ERRORS.swap(0, Ordering::Relaxed);
    SERIAL_PRESENT | u32::from(byte) | (u32::from(errors) << 8)
}

/// Gives the receiver back and drains into the console before interrupts come
/// back on. A bounded drain can leave bytes if they kept arriving, so rearm the
/// edge in that case.
pub(crate) fn return_input() {
    debug_assert!(!interrupts_enabled());
    INPUT_OWNED.store(false, Ordering::Relaxed);
    INPUT_ERRORS.store(0, Ordering::Relaxed);
    #[cfg(feature = "test-udev-negative")]
    let short_drain = TEST_REARM.swap(false, Ordering::Relaxed);
    #[cfg(feature = "test-udev-negative")]
    if short_drain {
        crate::console::receive_one_for_test();
    } else {
        crate::console::receive_interrupt();
    }
    #[cfg(not(feature = "test-udev-negative"))]
    crate::console::receive_interrupt();

    #[cfg(feature = "test-udev-negative")]
    if CHECK_RETURN.swap(false, Ordering::Relaxed) {
        assert!(
            !receive_ready() && crate::console::input_available(),
            "the unread byte must reach the old console with interrupts still off"
        );
    }

    // SAFETY: the console already initialized the port. Only the boot CPU
    // programs the receive interrupt, and its interrupts are masked.
    let port = unsafe { SerialPort::unlocked() };
    let status = port.read_reg(REG_LINE_STATUS);
    #[cfg(feature = "test-udev-negative")]
    if short_drain {
        assert_ne!(
            status & LINE_STATUS_DATA_READY,
            0,
            "a byte remains after the short drain"
        );
        assert!(
            test_receive_irq_enabled(),
            "the UART already has receive IRQs on"
        );
        TEST_REARM_TRACE.store(INTERRUPT_RECEIVED_DATA, Ordering::Relaxed);
    }
    if status != UART_ABSENT && status & LINE_STATUS_DATA_READY != 0 {
        port.write_reg(REG_INTERRUPT_ENABLE, 0);
        port.write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA);
    }
}

/// Queues a byte through the UART's receiver with CPU interrupts masked.
#[cfg(any(feature = "test-apic", feature = "test-udev-negative"))]
pub(super) fn queue_loopback_byte(byte: u8) {
    const LOOPBACK: u8 = 1 << 4;
    const TRANSMITTER_EMPTY: u8 = 1 << 6;

    // SAFETY: the test runs on the boot CPU with interrupts disabled. No
    // other code writes to COM1 while the test temporarily enables loopback.
    let serial = unsafe { SerialPort::unlocked() };
    assert!((0..100_000).any(|_| {
        let status = serial.read_reg(REG_LINE_STATUS);
        status != UART_ABSENT && status & TRANSMITTER_EMPTY != 0
    }));

    let modem = serial.read_reg(REG_MODEM_CONTROL);
    serial.write_reg(REG_MODEM_CONTROL, modem | LOOPBACK);
    serial.write_reg(REG_DATA, byte);
    let received =
        (0..100_000).any(|_| serial.read_reg(REG_LINE_STATUS) & LINE_STATUS_DATA_READY != 0);
    serial.write_reg(REG_MODEM_CONTROL, modem);
    assert!(received, "UART loopback did not queue a byte");
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.try_write_bytes(text.as_bytes())
    }
}

struct EmergencyWriter<'a> {
    port: &'a SerialPort,
    remaining: usize,
}

impl fmt::Write for EmergencyWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            let wire_bytes = if byte == b'\n' { 2 } else { 1 };
            self.remaining = self.remaining.checked_sub(wire_bytes).ok_or(fmt::Error)?;
            write_text_byte(byte, |wire_byte| {
                if !emergency_ready(|| without_interrupts(|| self.port.read_input_status())) {
                    return Err(fmt::Error);
                }

                self.port.write_reg(REG_DATA, wire_byte);
                Ok(())
            })?;
        }
        Ok(())
    }
}

fn write_text_byte(byte: u8, mut write: impl FnMut(u8) -> fmt::Result) -> fmt::Result {
    if byte == b'\n' {
        write(b'\r')?;
    }
    write(byte)
}

#[cfg(feature = "test-udev-negative")]
pub(super) static CHECK_RETURN: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-udev-negative")]
pub(super) fn receive_ready() -> bool {
    // SAFETY: the fixture only reads the status of the initialized UART.
    let port = unsafe { SerialPort::unlocked() };
    port.read_reg(REG_LINE_STATUS) & LINE_STATUS_DATA_READY != 0
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn keep_test_errors() {
    INPUT_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
static TEST_STATUS_ERRORS: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-udev-negative")]
pub(super) static TEST_CLAIM: AtomicU16 = AtomicU16::new(0);
#[cfg(feature = "test-udev-negative")]
pub(super) static TEST_REARM: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-udev-negative")]
static TEST_REARM_TRACE: AtomicU8 = AtomicU8::new(0);

#[cfg(feature = "test-udev-negative")]
pub(super) fn test_receive_rearmed() -> bool {
    // The trace starts with IER enabled. Each actual IER write appends
    // two bits, so a full pulse is 01_00_01.
    TEST_REARM_TRACE.swap(0, Ordering::Relaxed) == 0b01_00_01 && test_receive_irq_enabled()
}

#[cfg(feature = "test-udev-negative")]
fn prepare_test_claim(port: &SerialPort) {
    let fixture = TEST_CLAIM.swap(0, Ordering::Relaxed);
    if fixture == 0 {
        return;
    }

    let [byte, queued] = fixture.to_le_bytes();
    if queued != 0 {
        // Hold off the real IRQ until the driver has checked the claim's hint.
        port.write_reg(REG_INTERRUPT_ENABLE, 0);
        queue_loopback_byte(byte);
    }
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn restore_test_receive_irq() {
    // SAFETY: the fixture runs on the boot CPU after draining the byte.
    let port = unsafe { SerialPort::unlocked() };
    port.write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA);
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn test_receive_irq_enabled() -> bool {
    // SAFETY: the receive interrupt register belongs to the initialized UART.
    let port = unsafe { SerialPort::unlocked() };
    port.read_reg(REG_INTERRUPT_ENABLE) == INTERRUPT_RECEIVED_DATA
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn with_test_status_errors(output: impl FnOnce()) {
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
    output();
    TEST_STATUS_ERRORS.store(0, Ordering::Relaxed);
}
