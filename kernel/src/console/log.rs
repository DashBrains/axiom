//! Bounded records for kernel diagnostics. The writer claims a complete
//! record before sending any of it to the UART. Panic uses the same claim
//! after stopping the other CPUs, without waiting for any lock.

use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::arch::serial::SerialPort;
use crate::synchronization::{Lock, LockName};

const CAPACITY: usize = 16;
const LINE_BYTES: usize = 256;

#[derive(Clone, Copy)]
struct Line {
    bytes: [u8; LINE_BYTES],
    len: usize,
    lost: usize,
}

impl Line {
    const EMPTY: Self = Self {
        bytes: [0; LINE_BYTES],
        len: 0,
        lost: 0,
    };

    fn write(self, port: &mut SerialPort, output: Output) {
        if self.lost != 0 {
            let report = format_args!("Axiom: dropped {} console lines\n", self.lost);
            if output == Output::Emergency {
                port.write_bounded_args(report);
            } else {
                port.write_args(report);
            }
        }

        let Some(bytes) = self.bytes.get(..self.len) else {
            return;
        };
        if output == Output::Emergency {
            if let Ok(text) = core::str::from_utf8(bytes) {
                port.write_bounded_args(format_args!("{text}"));
            }
        } else {
            port.write_bytes(bytes);
        }
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        let output = self.bytes.get_mut(self.len..end).ok_or(fmt::Error)?;
        output.copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}

struct Slot {
    ready: AtomicBool,
    line: UnsafeCell<Line>,
}

// SAFETY: one producer at a time writes a slot while ready is false. A
// consumer claims the published slot by advancing HEAD. It clears ready
// only after copying the record, so the producer cannot reuse it early.
unsafe impl Sync for Slot {}

static SLOTS: [Slot; CAPACITY] = [const {
    Slot {
        ready: AtomicBool::new(false),
        line: UnsafeCell::new(Line::EMPTY),
    }
}; CAPACITY];
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);
static LOST: Lock<usize> = Lock::new(LockName::ConsoleLog, 0);

/// Formats outside the lock and publishes one record, or counts a whole drop.
pub(super) fn push(args: fmt::Arguments<'_>) -> bool {
    let mut line = Line::EMPTY;
    let fits = line.write_fmt(args).is_ok();

    let mut lost = LOST.lock();
    let tail = TAIL.load(Ordering::Relaxed);
    let slot = slot(tail);
    if !fits || slot.ready.load(Ordering::Acquire) {
        *lost = lost.saturating_add(1);
        return false;
    }

    line.lost = core::mem::take(&mut *lost);
    // SAFETY: the producer lock and the free flag give this writer the slot.
    unsafe { slot.line.get().write(line) };
    slot.ready.store(true, Ordering::Relaxed);
    TAIL.store(tail.wrapping_add(1), Ordering::Release);
    true
}

pub(super) fn pending() -> bool {
    HEAD.load(Ordering::Relaxed) != TAIL.load(Ordering::Acquire)
}

fn slot(position: usize) -> &'static Slot {
    SLOTS
        .get(position % CAPACITY)
        .unwrap_or_else(|| panic!("a console ring position is outside the ring"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Output {
    Ordinary,
    Emergency,
}

/// The console owner drains at most one ringful. Panic can also claim records
/// if the owner was stopped. A claim is never made twice.
pub(super) fn drain(port: &mut SerialPort, output: Output) {
    let tail = TAIL.load(Ordering::Acquire);
    for _ in 0..CAPACITY {
        let head = HEAD.load(Ordering::Relaxed);
        let count = tail.wrapping_sub(head);
        if count == 0 || count > CAPACITY {
            break;
        }
        if HEAD
            .compare_exchange(
                head,
                head.wrapping_add(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_err()
        {
            continue;
        }

        let slot = slot(head);
        // SAFETY: the release of TAIL published the line. Advancing HEAD
        // claimed it, and only this reader can set its ready flag to false.
        let line = unsafe { slot.line.get().read() };
        slot.ready.store(false, Ordering::Release);
        line.write(port, output);
    }
}
