//! Kernel console: the COM1 serial writer behind a spin lock, and a
//! lock-free input ring filled by the COM1 receive interrupt (ADR 0012).
//!
//! Exceptions can interrupt code that holds the lock, so exception and panic
//! paths use [`force_write_fmt`], which never waits for it. Input has a
//! single producer (the interrupt handler) and consumers that never run
//! concurrently (the shell task and `read` syscalls, which are never
//! preempted), so atomics suffice (C1).

pub(crate) mod shell;

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;

use crate::arch::serial::SerialPort;

static CONSOLE: Mutex<Option<SerialPort>> = Mutex::new(None);

/// Initializes COM1. Later calls do nothing.
pub(crate) fn init() {
    let mut console = CONSOLE.lock();
    if console.is_none() {
        // SAFETY: the lock is held and the console is uninitialized, so this
        // is the only initialization of COM1 and no locked writer exists yet.
        *console = Some(unsafe { SerialPort::com1() });
    }
}

/// Writes `text` to the console. Output is dropped before [`init`].
pub(crate) fn write_str(text: &str) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_str(text);
    }
}

/// Writes raw bytes (for example, user program output) to the console.
pub(crate) fn write_bytes(bytes: &[u8]) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_bytes(bytes);
    }
}

const INPUT_CAPACITY: usize = 256;
static INPUT: [AtomicU8; INPUT_CAPACITY] = [const { AtomicU8::new(0) }; INPUT_CAPACITY];
/// Next slot the interrupt handler writes (only it advances `INPUT_HEAD`).
static INPUT_HEAD: AtomicUsize = AtomicUsize::new(0);
/// Next slot a consumer reads (only consumers advance `INPUT_TAIL`).
static INPUT_TAIL: AtomicUsize = AtomicUsize::new(0);
/// Bytes dropped because the ring was full.
static INPUT_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Bytes taken per receive interrupt, bounding the handler's work.
const BYTES_PER_INTERRUPT: usize = 32;

/// Called only by the COM1 receive interrupt handler: moves received bytes
/// into the input ring. Lock-free and allocation-free (I1).
pub(crate) fn receive_interrupt() {
    // SAFETY: reading the receive and line-status registers touches no
    // memory and does not disturb a writer holding the console lock.
    let mut port = unsafe { SerialPort::com1_emergency() };
    for _ in 0..BYTES_PER_INTERRUPT {
        let Some(byte) = port.try_read_byte() else {
            break;
        };
        push_input(byte);
    }
}

/// Appends one byte to the input ring, or drops it if the ring is full.
/// Only the single producer may call this.
fn push_input(byte: u8) {
    let head = INPUT_HEAD.load(Ordering::Relaxed);
    let next = (head + 1) % INPUT_CAPACITY;
    if next == INPUT_TAIL.load(Ordering::Acquire) {
        INPUT_DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if let Some(cell) = INPUT.get(head) {
        cell.store(byte, Ordering::Relaxed);
    }
    INPUT_HEAD.store(next, Ordering::Release);
}

/// Adds bytes to the input ring as if they had arrived on COM1 (test
/// kernels with no serial input). Interrupts are disabled meanwhile, so the
/// receive handler cannot produce at the same time.
#[cfg(any(feature = "test-sched", feature = "test-spawn", feature = "test-edit"))]
pub(crate) fn inject_input(bytes: &[u8]) {
    crate::arch::disable_interrupts();
    for &byte in bytes {
        push_input(byte);
    }
    crate::arch::enable_interrupts();
}

/// Whether input is waiting in the ring.
pub(crate) fn input_available() -> bool {
    INPUT_HEAD.load(Ordering::Acquire) != INPUT_TAIL.load(Ordering::Acquire)
}

/// Takes one input byte, if any. Task or syscall context only.
pub(crate) fn try_read_byte() -> Option<u8> {
    let tail = INPUT_TAIL.load(Ordering::Relaxed);
    if tail == INPUT_HEAD.load(Ordering::Acquire) {
        return None;
    }
    let byte = INPUT.get(tail)?.load(Ordering::Relaxed);
    INPUT_TAIL.store((tail + 1) % INPUT_CAPACITY, Ordering::Release);
    Some(byte)
}

/// Writes formatted output to the console. Output is dropped before [`init`].
pub(crate) fn write_fmt(args: fmt::Arguments<'_>) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        // SerialPort's fmt::Write implementation never fails.
        let _ = port.write_fmt(args);
    }
}

/// Writes formatted output without waiting for the console lock. For
/// exception and panic paths only: output may interleave with a writer that
/// was interrupted mid-line.
pub(crate) fn force_write_fmt(args: fmt::Arguments<'_>) {
    if let Some(mut console) = CONSOLE.try_lock()
        && let Some(port) = console.as_mut()
    {
        let _ = port.write_fmt(args);
        return;
    }
    // SAFETY: COM1 port I/O touches no memory. The lock holder (if any) is
    // suspended beneath this exception on the single CPU, so the worst case
    // is interleaved or garbled output, which this path accepts.
    let mut port = unsafe { SerialPort::com1_emergency() };
    let _ = port.write_fmt(args);
}

/// Prints to the console, with a trailing newline.
macro_rules! println {
    ($($arg:tt)*) => {
        $crate::console::write_fmt(format_args!("{}\n", format_args!($($arg)*)))
    };
}
pub(crate) use println;
