//! Kernel console: the COM1 serial writer behind a spin lock.
//!
//! Exceptions can interrupt code that holds the lock, so exception and panic
//! paths use [`force_write_fmt`], which never waits for it.

use core::fmt::{self, Write};

use spin::Mutex;

use crate::arch::serial::SerialPort;

static CONSOLE: Mutex<Option<SerialPort>> = Mutex::new(None);

/// Initializes COM1. Later calls do nothing.
pub fn init() {
    let mut console = CONSOLE.lock();
    if console.is_none() {
        // SAFETY: the lock is held and the console is uninitialized, so this
        // is the only initialization of COM1 and no locked writer exists yet.
        *console = Some(unsafe { SerialPort::com1() });
    }
}

/// Writes `text` to the console. Output is dropped before [`init`].
pub fn write_str(text: &str) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_str(text);
    }
}

/// Writes raw bytes (for example, user program output) to the console.
pub fn write_bytes(bytes: &[u8]) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_bytes(bytes);
    }
}

/// Reads one pending input byte, if any. Task context only.
pub fn try_read_byte() -> Option<u8> {
    CONSOLE.lock().as_mut()?.try_read_byte()
}

/// Writes formatted output to the console. Output is dropped before [`init`].
pub fn write_fmt(args: fmt::Arguments<'_>) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        // SerialPort's fmt::Write implementation never fails.
        let _ = port.write_fmt(args);
    }
}

/// Writes formatted output without waiting for the console lock. For
/// exception and panic paths only: output may interleave with a writer that
/// was interrupted mid-line.
pub fn force_write_fmt(args: fmt::Arguments<'_>) {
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
