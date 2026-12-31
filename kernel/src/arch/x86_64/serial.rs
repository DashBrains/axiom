//! Minimal polled 16550 UART driver for COM1.
//!
//! COM1's receiver and the console ring's producer share one source lock.
//! The line-status register clears receive errors on read, even for output.

#[cfg(feature = "qemu-test")]
pub(crate) mod testing;
mod transmit;

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

use abi::device::SERIAL_PRESENT;

use x86_64::instructions::port::Port;

use self::transmit::{UART_ABSENT, emergency_ready, ordinary_ready};
use super::message_interrupts::InterruptSource;
use super::{interrupt_signals, interrupts, without_interrupts};
use crate::synchronization::{Lock, LockName};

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
const EMERGENCY_BYTES: usize = 1024;
const DRAIN_LIMIT: usize = 32;

struct Receiver {
    driver: Option<DriverInput>,
}

struct DriverInput {
    errors: u8,
    acknowledged: u64,
}

static RECEIVER: Lock<Receiver> = Lock::new(LockName::SerialReceiver, Receiver { driver: None });
// The scheduler reads the count without the lock. Only a receiver hold writes it.
static DELIVERIES: AtomicU64 = AtomicU64::new(0);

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

    /// Returns a lock-free writer for panic and early boot.
    ///
    /// # Safety
    ///
    /// COM1 port I/O cannot violate memory safety, but the caller accepts
    /// that output may interleave with another handle's, or be garbled if
    /// COM1 is still being initialized.
    pub(crate) unsafe fn unlocked() -> EmergencyPort {
        EmergencyPort(Self::com1())
    }

    const fn com1() -> Self {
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

    /// Starts a bounded diagnostic only while the receiver is available.
    /// After the first byte, finish using the ordinary receiver hold.
    pub(crate) fn try_write_bounded_args(&mut self, args: fmt::Arguments<'_>) -> bool {
        let mut contended = false;
        self.write_bounded(args, |started| {
            if started {
                return self.output_status();
            }

            without_interrupts(|| {
                if let Some(mut receiver) = RECEIVER.try_lock() {
                    receiver.status(self)
                } else {
                    contended = true;
                    // Stop the bounded poll without marking the transmitter stalled.
                    UART_ABSENT
                }
            })
        });
        !contended
    }

    fn write_byte(&self, byte: u8) -> fmt::Result {
        if !ordinary_ready(|| self.output_status()) {
            return Err(fmt::Error);
        }

        self.write_reg(REG_DATA, byte);
        Ok(())
    }

    fn output_status(&self) -> u8 {
        hold_receiver(|receiver| receiver.status(self))
    }

    fn write_bounded(&self, args: fmt::Arguments<'_>, status: impl FnMut(bool) -> u8) {
        let mut writer = BoundedWriter {
            port: self,
            status,
            remaining: EMERGENCY_BYTES,
            started: false,
        };
        #[expect(
            clippy::let_underscore_must_use,
            reason = "an emergency diagnostic can be truncated"
        )]
        let _ = fmt::Write::write_fmt(&mut writer, args);
    }

    fn write_reg(&self, register: u16, value: u8) {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register write touches no
        // memory.
        unsafe { Port::<u8>::new(self.base + register).write(value) };
        #[cfg(feature = "test-udev-negative")]
        testing::after_register_write(register, value);
    }

    fn read_reg(&self, register: u16) -> u8 {
        // SAFETY: `base` is COM1's register block, a UART no other driver
        // uses (the constructors' contracts). A register read touches no
        // memory.
        let value = unsafe { Port::<u8>::new(self.base + register).read() };
        #[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
        let value = testing::after_register_read(register, value);
        value
    }
}

fn hold_receiver<T>(f: impl FnOnce(&mut Receiver) -> T) -> T {
    without_interrupts(|| {
        #[cfg(feature = "test-serial-input")]
        {
            testing::with_receiver(f)
        }
        #[cfg(not(feature = "test-serial-input"))]
        {
            f(&mut RECEIVER.lock())
        }
    })
}

impl Receiver {
    fn status(&mut self, port: &SerialPort) -> u8 {
        let status = port.read_reg(REG_LINE_STATUS);
        #[cfg(feature = "test-serial-input")]
        testing::after_status_read();
        if status != UART_ABSENT
            && let Some(driver) = &mut self.driver
        {
            driver.errors |= status & LINE_STATUS_ERRORS;
        }
        status
    }

    fn drain(&mut self, port: &SerialPort, limit: usize) -> bool {
        let mut published = false;
        for _ in 0..limit {
            if !data_ready(self.status(port)) {
                break;
            }

            let byte = port.read_reg(REG_DATA);
            #[cfg(feature = "test-serial-input")]
            testing::pause(testing::Point::ByteRead);
            published |= crate::console::publish_input_byte(byte);
        }

        published
    }

    fn rearm(&mut self, port: &SerialPort) {
        if data_ready(self.status(port)) {
            port.write_reg(REG_INTERRUPT_ENABLE, 0);
            #[cfg(feature = "test-serial-input")]
            testing::during_rearm(self, port);
            port.write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA);
        }
    }
}

fn data_ready(status: u8) -> bool {
    status != UART_ABSENT && status & LINE_STATUS_DATA_READY != 0
}

fn record_delivery() {
    let count = DELIVERIES.load(Ordering::Relaxed).saturating_add(1);
    DELIVERIES.store(count, Ordering::Release);
    interrupt_signals::raise(InterruptSource::SERIAL);
}

pub(super) fn deliveries() -> u64 {
    DELIVERIES.load(Ordering::Acquire)
}

pub(super) fn unacknowledged() -> Option<u64> {
    hold_receiver(|receiver| {
        let driver = receiver.driver.as_ref()?;
        let count = DELIVERIES.load(Ordering::Relaxed);
        (count > driver.acknowledged).then_some(count)
    })
}

pub(super) fn acknowledge(seen: u64) -> u64 {
    hold_receiver(|receiver| {
        if let Some(driver) = &mut receiver.driver {
            driver.acknowledged = driver.acknowledged.max(seen);
        }
        DELIVERIES.load(Ordering::Relaxed)
    })
}

/// Gives the receiver to the serial driver in the publishing object hold.
pub(crate) fn claim_input() {
    hold_receiver(|receiver| {
        let port = SerialPort::com1();
        #[cfg(feature = "test-udev-negative")]
        testing::prepare_claim(receiver, &port);
        let status = port.read_reg(REG_LINE_STATUS);
        let pending = data_ready(status);
        receiver.driver = Some(DriverInput {
            errors: if pending {
                status & LINE_STATUS_ERRORS
            } else {
                0
            },
            acknowledged: 0,
        });
        DELIVERIES.store(0, Ordering::Release);
        #[cfg(feature = "test-serial-input")]
        testing::pause(testing::Point::CountReset);
        interrupt_signals::clear(InterruptSource::SERIAL);

        // A byte can already be waiting even if its edge has been taken.
        if pending {
            record_delivery();
        }
    });
}

/// Takes one byte and its saved status after the object hold checks ownership.
pub(crate) fn read_input() -> u32 {
    hold_receiver(|receiver| {
        let port = SerialPort::com1();
        if !data_ready(receiver.status(&port)) {
            return 0;
        }

        let Some(driver) = &mut receiver.driver else {
            panic!("mediated serial read without a driver");
        };
        let byte = port.read_reg(REG_DATA);
        let errors = core::mem::take(&mut driver.errors);
        SERIAL_PRESENT | u32::from(byte) | (u32::from(errors) << 8)
    })
}

/// Returns the receiver in the closing object hold. Wake readers after publishing
/// any bytes and releasing the receiver, even if no new edge reaches the boot CPU.
pub(crate) fn return_input() {
    let published = hold_receiver(|receiver| {
        let port = SerialPort::com1();
        receiver.driver = None;
        #[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
        let published = testing::drain_on_return(receiver, &port);
        #[cfg(not(any(feature = "test-udev-negative", feature = "test-serial-input")))]
        let published = receiver.drain(&port, DRAIN_LIMIT);

        receiver.rearm(&port);
        published
    });

    if published {
        interrupts::wake_for_device();
    }
}

/// Counts an edge or services the console ring. The source lock spans the
/// ownership check, drain, and rearm.
pub(super) fn receive_interrupt() {
    hold_receiver(|receiver| {
        #[cfg(feature = "test-serial-input")]
        testing::after_interrupt_lock();
        if receiver.driver.is_some() {
            record_delivery();
        } else {
            let port = SerialPort::com1();
            receiver.drain(&port, DRAIN_LIMIT);
            receiver.rearm(&port);
        }
    });
}

/// The recoverable kernel breakpoint can bypass the console lock. Its explicit
/// trap sites are outside rank-9 source holds. Its status reads preserve errors.
pub(super) fn write_breakpoint(args: fmt::Arguments<'_>) {
    let port = SerialPort::com1();
    port.write_bounded(args, |_| port.output_status());
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.try_write_bytes(text.as_bytes())
    }
}

/// A panic can stop a CPU that holds the receiver. Its last output polls the
/// hardware directly because no reader will resume.
pub(crate) struct EmergencyPort(SerialPort);

impl EmergencyPort {
    pub(crate) fn write_bounded_args(&mut self, args: fmt::Arguments<'_>) {
        self.0
            .write_bounded(args, |_| self.0.read_reg(REG_LINE_STATUS));
    }
}

struct BoundedWriter<'a, F> {
    port: &'a SerialPort,
    status: F,
    remaining: usize,
    started: bool,
}

impl<F: FnMut(bool) -> u8> fmt::Write for BoundedWriter<'_, F> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            let wire_bytes = if byte == b'\n' { 2 } else { 1 };
            self.remaining = self.remaining.checked_sub(wire_bytes).ok_or(fmt::Error)?;
            write_text_byte(byte, |wire_byte| {
                if !emergency_ready(|| (self.status)(self.started)) {
                    return Err(fmt::Error);
                }

                self.port.write_reg(REG_DATA, wire_byte);
                self.started = true;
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
