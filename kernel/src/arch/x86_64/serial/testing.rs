//! UART loopback, injected line status, and race gates for QEMU tests.

#[cfg(feature = "test-udev-negative")]
use core::sync::atomic::AtomicU16;
#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

#[cfg(feature = "test-serial-input")]
use super::RECEIVER;
#[cfg(any(
    feature = "test-apic",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
use super::SerialPort;
#[cfg(any(
    feature = "test-apic",
    feature = "test-udev-negative",
    feature = "test-serial-input",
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
use super::hold_receiver;
#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
use super::{
    DRAIN_LIMIT, INTERRUPT_RECEIVED_DATA, LINE_STATUS_ERRORS, REG_INTERRUPT_ENABLE, REG_LINE_STATUS,
};
#[cfg(any(
    feature = "test-apic",
    feature = "test-udev-negative",
    feature = "test-serial-input"
))]
use super::{REG_DATA, REG_MODEM_CONTROL, Receiver, UART_ABSENT, data_ready};
#[cfg(feature = "test-serial-input")]
use crate::arch::cpu_index;
#[cfg(feature = "test-serial-input")]
use cpu_state::CpuIndex;

#[cfg(feature = "test-serial-input")]
#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Point {
    CountReset = 1,
    ByteRead,
    StatusRead,
    StatusOwner,
    PulseLow,
    DiagnosticTail,
}

#[cfg(feature = "test-serial-input")]
static POINT: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-serial-input")]
static WAITING: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-serial-input")]
static PROBED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-serial-input")]
static RELEASED: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-serial-input")]
pub(crate) fn start(point: Point) {
    WAITING.store(false, Ordering::Relaxed);
    PROBED.store(false, Ordering::Relaxed);
    RELEASED.store(false, Ordering::Relaxed);
    assert_eq!(POINT.swap(point as u8, Ordering::Release), 0);
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn finish() {
    POINT.store(0, Ordering::Release);
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn waiting() -> bool {
    WAITING.load(Ordering::Acquire)
}

#[cfg(feature = "test-serial-input")]
fn at(point: Point) -> bool {
    POINT.load(Ordering::Acquire) == point as u8 && cpu_index() != CpuIndex::BOOT
}

#[cfg(feature = "test-serial-input")]
pub(super) fn pause(point: Point) {
    if at(point) && !WAITING.swap(true, Ordering::Release) {
        while !RELEASED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
}

#[cfg(feature = "test-serial-input")]
fn probe_on_boot() -> bool {
    cpu_index() == CpuIndex::BOOT && waiting() && !probed()
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn probed() -> bool {
    PROBED.load(Ordering::Acquire)
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn release() {
    RELEASED.store(true, Ordering::Release);
}

#[cfg(feature = "test-serial-input")]
fn attempted() {
    PROBED.store(true, Ordering::Release);
}

#[cfg(feature = "test-serial-input")]
pub(super) fn after_interrupt_lock() {
    if POINT.load(Ordering::Acquire) == Point::PulseLow as u8 && waiting() {
        assert_eq!(
            SerialPort::com1().read_reg(REG_INTERRUPT_ENABLE),
            INTERRUPT_RECEIVED_DATA,
            "the handler entered in the middle of the receive pulse"
        );
    }
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn mask_irq() {
    hold_receiver(|_| SerialPort::com1().write_reg(REG_INTERRUPT_ENABLE, 0));
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn inject_status_error() {
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Release);
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn hold(work: impl FnOnce()) {
    hold_receiver(|_| work());
}

#[cfg(feature = "test-serial-input")]
pub(crate) fn hold_at(point: Point) {
    hold(|| pause(point));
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
pub(in crate::arch::x86_64) fn queue_loopback_byte(byte: u8) {
    hold_receiver(|receiver| receiver.loopback(&SerialPort::com1(), byte));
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

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) static CHECK_RETURN: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) fn receive_ready() -> bool {
    hold_receiver(|receiver| data_ready(receiver.status(&SerialPort::com1())))
}

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) fn keep_test_errors() {
    hold_receiver(|receiver| {
        if let Some(driver) = &mut receiver.driver {
            driver.errors = LINE_STATUS_ERRORS;
        }
    });
}

#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
static TEST_STATUS_ERRORS: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) static TEST_CLAIM: AtomicU16 = AtomicU16::new(0);
#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) static TEST_REARM: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-udev-negative")]
static TEST_REARM_TRACE: AtomicU8 = AtomicU8::new(0);

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) fn test_receive_rearmed() -> bool {
    // The trace starts with IER enabled. Each actual IER write appends
    // two bits, so a full pulse is 01_00_01.
    TEST_REARM_TRACE.swap(0, Ordering::Relaxed) == 0b01_00_01 && test_receive_irq_enabled()
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn prepare_claim(receiver: &mut Receiver, port: &SerialPort) {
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
pub(in crate::arch::x86_64) fn restore_test_receive_irq() {
    hold_receiver(|_| SerialPort::com1().write_reg(REG_INTERRUPT_ENABLE, INTERRUPT_RECEIVED_DATA));
}

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) fn test_receive_irq_enabled() -> bool {
    hold_receiver(|_| receive_irq_enabled(&SerialPort::com1()))
}

#[cfg(feature = "test-udev-negative")]
fn receive_irq_enabled(port: &SerialPort) -> bool {
    port.read_reg(REG_INTERRUPT_ENABLE) == INTERRUPT_RECEIVED_DATA
}

#[cfg(feature = "test-udev-negative")]
pub(in crate::arch::x86_64) fn with_test_status_errors(output: impl FnOnce()) {
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Relaxed);
    output();
    TEST_STATUS_ERRORS.store(0, Ordering::Relaxed);
}

#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
pub(super) fn after_register_read(register: u16, value: u8) -> u8 {
    if register == REG_LINE_STATUS {
        return value | TEST_STATUS_ERRORS.swap(0, Ordering::Relaxed);
    }
    value
}

#[cfg(feature = "test-udev-negative")]
pub(super) fn after_register_write(register: u16, value: u8) {
    if register == REG_INTERRUPT_ENABLE {
        let trace = TEST_REARM_TRACE.load(Ordering::Relaxed);
        if trace != 0 {
            TEST_REARM_TRACE.store((trace << 2) | value, Ordering::Relaxed);
        }
    }
}

#[cfg(feature = "test-serial-input")]
pub(super) fn with_receiver<T>(f: impl FnOnce(&mut Receiver) -> T) -> T {
    if probe_on_boot() {
        // A contender that gets in leaves the peer paused until the
        // test finishes its boot CPU operations.
        if let Some(mut receiver) = RECEIVER.try_lock() {
            let result = f(&mut receiver);
            attempted();
            return result;
        }
        attempted();
        release();
    }
    f(&mut RECEIVER.lock())
}

#[cfg(feature = "test-serial-input")]
pub(super) fn after_status_read() {
    pause(Point::StatusRead);
    pause(Point::StatusOwner);
}

#[cfg(feature = "test-serial-input")]
pub(super) fn during_rearm(receiver: &mut Receiver, port: &SerialPort) {
    if at(Point::PulseLow) {
        receiver.loopback(port, b'c');
        pause(Point::PulseLow);
    }
}

#[cfg(any(feature = "test-udev-negative", feature = "test-serial-input"))]
pub(super) fn drain_on_return(receiver: &mut Receiver, port: &SerialPort) -> bool {
    #[cfg(feature = "test-udev-negative")]
    let trace_rearm = TEST_REARM.swap(false, Ordering::Relaxed);
    #[cfg(not(feature = "test-udev-negative"))]
    let trace_rearm = false;
    let short_drain = trace_rearm;
    #[cfg(feature = "test-serial-input")]
    let short_drain = short_drain || at(Point::PulseLow);
    let published = receiver.drain(port, if short_drain { 1 } else { DRAIN_LIMIT });

    #[cfg(feature = "test-udev-negative")]
    {
        if CHECK_RETURN.swap(false, Ordering::Relaxed) {
            assert!(
                !data_ready(receiver.status(port)) && crate::console::input_available(),
                "the unread byte must reach the old console with interrupts still off"
            );
        }
        if trace_rearm {
            assert!(
                data_ready(receiver.status(port)),
                "a byte remains after the short drain"
            );
            assert!(
                receive_irq_enabled(port),
                "the UART already has receive IRQs on"
            );
            TEST_REARM_TRACE.store(INTERRUPT_RECEIVED_DATA, Ordering::Relaxed);
        }
    }
    published
}
