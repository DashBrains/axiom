//! Bounded records for kernel diagnostics. The writer claims a complete
//! record before sending any of it to the UART. Panic uses the same claim
//! after stopping the other CPUs, without waiting for any lock.

use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::synchronization::{Lock, LockName};

const CAPACITY: usize = 16;
const LINE_BYTES: usize = 320;
const TRUNCATED: &str = "...\n";

#[derive(Clone, Copy)]
struct Line {
    bytes: [u8; LINE_BYTES],
    len: usize,
    lost_through: usize,
}

impl Line {
    const EMPTY: Self = Self {
        bytes: [0; LINE_BYTES],
        len: 0,
        lost_through: 0,
    };

    fn append(&mut self, text: &str) {
        let end = self.len + text.len();
        if let Some(output) = self.bytes.get_mut(self.len..end) {
            output.copy_from_slice(text.as_bytes());
            self.len = end;
        }
    }

    fn truncate(&mut self, text: &str) {
        let limit = LINE_BYTES - TRUNCATED.len();
        if self.len > limit {
            let current = self
                .bytes
                .get(..self.len)
                .and_then(|bytes| core::str::from_utf8(bytes).ok());
            self.len = current.map_or(0, |text| text.floor_char_boundary(limit));
        } else {
            let end = text.floor_char_boundary(limit - self.len);
            if let Some(prefix) = text.get(..end) {
                self.append(prefix);
            }
        }
        self.append(TRUNCATED);
    }

    fn write(self, publish: &mut impl FnMut(fmt::Arguments<'_>)) {
        report_losses(self.lost_through, publish);
        if let Some(text) = self
            .bytes
            .get(..self.len)
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
        {
            publish(format_args!("{text}"));
        }
    }
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        if end > LINE_BYTES {
            self.truncate(text);
            return Err(fmt::Error);
        }
        self.append(text);
        Ok(())
    }
}

#[cfg(feature = "test-services")]
pub(crate) fn fits_for_test(args: fmt::Arguments<'_>) -> bool {
    let mut line = Line::EMPTY;
    line.write_fmt(args).is_ok()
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
static PRODUCERS: Lock<()> = Lock::new(LockName::ConsoleLog, ());
static LOST: AtomicUsize = AtomicUsize::new(0);
static REPORTED: AtomicUsize = AtomicUsize::new(0);

fn report_losses(total: usize, publish: &mut impl FnMut(fmt::Arguments<'_>)) {
    let previous = REPORTED.fetch_max(total, Ordering::Relaxed);
    if total > previous {
        publish(format_args!(
            "Axiom: dropped {} console lines\n",
            total - previous
        ));
    }
}

/// Formats outside the lock and publishes one record, or counts a whole drop.
pub(super) fn push(args: fmt::Arguments<'_>) -> bool {
    let mut line = Line::EMPTY;
    line.write_fmt(args).ok();

    let _producer = PRODUCERS.lock();
    let tail = TAIL.load(Ordering::Relaxed);
    let slot = slot(tail);
    let lost = LOST.load(Ordering::Relaxed);
    if slot.ready.load(Ordering::Acquire) {
        LOST.store(lost.saturating_add(1), Ordering::Release);
        return false;
    }

    line.lost_through = lost;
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
pub(super) fn drain(output: Output, mut publish: impl FnMut(fmt::Arguments<'_>)) {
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
        line.write(&mut publish);
    }
    if output == Output::Emergency {
        report_losses(LOST.load(Ordering::Acquire), &mut publish);
    }
}
