//! Pause one receiver operation on a secondary until a boot CPU contender
//! attempts the source lock. Only the test kernel can select these points.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::{
    INTERRUPT_RECEIVED_DATA, LINE_STATUS_ERRORS, REG_INTERRUPT_ENABLE, SerialPort,
    TEST_STATUS_ERRORS, hold_receiver,
};
use crate::arch::cpu_index;
use cpu_state::CpuIndex;

#[derive(Clone, Copy)]
#[repr(u8)]
pub(crate) enum Point {
    CountReset = 1,
    ByteRead,
    StatusRead,
    StatusOwner,
    PulseLow,
}

static POINT: AtomicU8 = AtomicU8::new(0);
static WAITING: AtomicBool = AtomicBool::new(false);
static PROBED: AtomicBool = AtomicBool::new(false);
static RELEASED: AtomicBool = AtomicBool::new(false);

pub(crate) fn start(point: Point) {
    WAITING.store(false, Ordering::Relaxed);
    PROBED.store(false, Ordering::Relaxed);
    RELEASED.store(false, Ordering::Relaxed);
    assert_eq!(POINT.swap(point as u8, Ordering::Release), 0);
}

pub(crate) fn finish() {
    POINT.store(0, Ordering::Release);
}

pub(crate) fn waiting() -> bool {
    WAITING.load(Ordering::Acquire)
}

pub(super) fn at(point: Point) -> bool {
    POINT.load(Ordering::Acquire) == point as u8 && cpu_index() != CpuIndex::BOOT
}

pub(super) fn pause(point: Point) {
    if at(point) && !WAITING.swap(true, Ordering::Release) {
        while !RELEASED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
}

pub(super) fn probe_on_boot() -> bool {
    cpu_index() == CpuIndex::BOOT && waiting() && !probed()
}

pub(crate) fn probed() -> bool {
    PROBED.load(Ordering::Acquire)
}

pub(crate) fn release() {
    RELEASED.store(true, Ordering::Release);
}

pub(super) fn attempted() {
    PROBED.store(true, Ordering::Release);
}

pub(super) fn after_interrupt_lock() {
    if POINT.load(Ordering::Acquire) == Point::PulseLow as u8 && waiting() {
        assert_eq!(
            SerialPort::com1().read_reg(REG_INTERRUPT_ENABLE),
            INTERRUPT_RECEIVED_DATA,
            "the handler entered in the middle of the receive pulse"
        );
    }
}

pub(crate) fn mask_irq() {
    hold_receiver(|_| SerialPort::com1().write_reg(REG_INTERRUPT_ENABLE, 0));
}

pub(crate) fn inject_status_error() {
    TEST_STATUS_ERRORS.store(LINE_STATUS_ERRORS, Ordering::Release);
}

pub(crate) fn hold(work: impl FnOnce()) {
    hold_receiver(|_| work());
}
