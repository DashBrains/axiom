//! Minimal polled 16550 UART driver for COM1.
//!
//! COM1's receiver and the console ring's producer share one source lock.
//! The line-status register clears receive errors on read, even for output.

#[cfg(feature = "test-serial-input")]
pub(crate) mod testing;
mod transmit;

use core::fmt;
#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
use core::sync::atomic::AtomicU8;
#[cfg(feature = "test-udev-negative")]
use core::sync::atomic::{AtomicBool, AtomicU16};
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

    /// Writes an emergency diagnostic with a fixed output budget.
    pub(crate) fn write_bounded_args(&mut self, args: fmt::Arguments<'_>) {
        self.write_bounded(args, || self.output_status());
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

    fn write_bounded(&self, args: fmt::Arguments<'_>, status: impl FnMut() -> u8) {
        let mut writer = BoundedWriter {
            port: self,
            status,
            remaining: EMERGENCY_BYTES,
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
        #[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
        if register == REG_LINE_STATUS {
            return value | TEST_STATUS_ERRORS.swap(0, Ordering::Relaxed);
        }
        value
    }
}

fn hold_receiver<T>(f: impl FnOnce(&mut Receiver) -> T) -> T {
    without_interrupts(|| {
        #[cfg(feature = "test-serial-input")]
        if testing::probe_on_boot() {
            // A contender that gets in leaves the peer paused until the
            // test finishes its boot CPU operations.
            if let Some(mut receiver) = RECEIVER.try_lock() {
                let result = f(&mut receiver);
                testing::attempted();
                return result;
            }
            testing::attempted();
            testing::release();
        }
        f(&mut RECEIVER.lock())
    })
}

impl Receiver {
    fn status(&mut self, port: &SerialPort) -> u8 {
        let status = port.read_reg(REG_LINE_STATUS);
        #[cfg(feature = "test-serial-input")]
        {
            testing::pause(testing::Point::StatusRead);
            testing::pause(testing::Point::StatusOwner);
        }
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
            if testing::at(testing::Point::PulseLow) {
                self.loopback(port, b'c');
                testing::pause(testing::Point::PulseLow);
            }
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
        prepare_test_claim(receiver, &port);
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
        #[cfg(feature = "test-udev-negative")]
        let trace_rearm = TEST_REARM.swap(false, Ordering::Relaxed);
        #[cfg(feature = "test-udev-negative")]
        let short_drain = trace_rearm;
        #[cfg(not(feature = "test-udev-negative"))]
        let short_drain = false;
        #[cfg(feature = "test-serial-input")]
        let short_drain = short_drain || testing::at(testing::Point::PulseLow);
        let published = receiver.drain(&port, if short_drain { 1 } else { DRAIN_LIMIT });

        #[cfg(feature = "test-udev-negative")]
        {
            if CHECK_RETURN.swap(false, Ordering::Relaxed) {
                assert!(
                    !data_ready(receiver.status(&port)) && crate::console::input_available(),
                    "the unread byte must reach the old console with interrupts still off"
                );
            }
            if trace_rearm {
                assert!(
                    data_ready(receiver.status(&port)),
                    "a byte remains after the short drain"
                );
                assert!(
                    receive_irq_enabled(&port),
                    "the UART already has receive IRQs on"
                );
                TEST_REARM_TRACE.store(INTERRUPT_RECEIVED_DATA, Ordering::Relaxed);
            }
        }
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

/// Adds test input through the same producer that publishes UART bytes.
#[cfg(any(
    feature = "test-sched",
    feature = "test-spawn",
    feature = "test-edit",
    feature = "test-user-copy",
    feature = "test-stop",
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-threads",
    feature = "test-smp-files",
    feature = "test-smp-holds",
    feature = "test-cpu-start",
    feature = "test-smp-ipc"
))]
pub(crate) fn inject_input(bytes: &[u8]) {
    hold_receiver(|_| {
        for &byte in bytes {
            crate::console::publish_input_byte(byte);
        }
    });
}

/// The recoverable kernel breakpoint can bypass the console lock. Its explicit
/// trap sites are outside receiver holds, so its status reads still preserve errors.
pub(super) fn write_breakpoint(args: fmt::Arguments<'_>) {
    SerialPort::com1().write_bounded_args(args);
}

#[cfg(any(
    feature = "test-apic",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
impl Receiver {
    fn loopback(&mut self, port: &SerialPort, byte: u8) {
        const LOOPBACK: u8 = 1 << 4;
        const TRANSMITTER_EMPTY: u8 = 1 << 6;

        assert!((0..100_000).any(|_| {
            let status = self.status(port);
            status != UART_ABSENT && status & TRANSMITTER_EMPTY != 0
        }));

        let modem = port.read_reg(REG_MODEM_CONTROL);
        port.write_reg(REG_MODEM_CONTROL, modem | LOOPBACK);
        port.write_reg(REG_DATA, byte);
        let received = (0..100_000).any(|_| data_ready(self.status(port)));
        port.write_reg(REG_MODEM_CONTROL, modem);
        assert!(received, "UART loopback did not queue a byte");
    }
}

/// Queues a byte through the UART while the test keeps other writers away.
#[cfg(any(
    feature = "test-apic",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
pub(super) fn queue_loopback_byte(byte: u8) {
    hold_receiver(|receiver| receiver.loopback(&SerialPort::com1(), byte));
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
            .write_bounded(args, || self.0.read_reg(REG_LINE_STATUS));
    }
}

struct BoundedWriter<'a, F> {
    port: &'a SerialPort,
    status: F,
    remaining: usize,
}

impl<F: FnMut() -> u8> fmt::Write for BoundedWriter<'_, F> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            let wire_bytes = if byte == b'\n' { 2 } else { 1 };
            self.remaining = self.remaining.checked_sub(wire_bytes).ok_or(fmt::Error)?;
            write_text_byte(byte, |wire_byte| {
                if !emergency_ready(&mut self.status) {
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
    hold_receiver(|receiver| data_ready(receiver.status(&SerialPort::com1())))
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn keep_test_errors() {
    hold_receiver(|receiver| {
        if let Some(driver) = &mut receiver.driver {
            driver.errors = LINE_STATUS_ERRORS;
        }
    });
}

#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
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
fn prepare_test_claim(receiver: &mut Receiver, port: &SerialPort) {
    let fixture = TEST_CLAIM.swap(0, Ordering::Relaxed);
    if fixture == 0 {
        return;
    }

    let [byte, queued] = fixture.to_le_bytes();
    if queued != 0 {
        // Hold off the real IRQ until the driver has checked the claim's hint.
        port.write_reg(REG_INTERRUPT_ENABLE, 0);
        receiver.loopback(port, byte);
    }
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn restore_test_receive_irq() {
    hold_receiver(|_| SerialPort::com1().write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA));
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn test_receive_irq_enabled() -> bool {
    hold_receiver(|_| receive_irq_enabled(&SerialPort::com1()))
}

#[cfg(feature = "test-udev-negative")]
fn receive_irq_enabled(port: &SerialPort) -> bool {
    port.read_reg(REG_INTERRUPT_ENABLE) == INTERRUPT_RECEIVED_DATA
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn with_test_status_errors(output: impl FnOnce()) {
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
    output();
    TEST_STATUS_ERRORS.store(0, Ordering::Relaxed);
}
