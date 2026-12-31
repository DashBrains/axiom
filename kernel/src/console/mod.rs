//! Kernel console: the platform serial writer behind a spin lock, and the
//! input ([`input`]).
//!
//! Exceptions can interrupt code that holds the lock, so exception and panic
//! paths use [`force_write_fmt`], which never waits for it.

pub(crate) mod framebuffer;
mod input;
pub(crate) mod shell;

use core::fmt;

use crate::arch::serial::SerialPort;
use crate::synchronization::{Lock, LockName};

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
pub(crate) use input::inject_input;
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-input",
    feature = "test-sched",
    feature = "test-smp-holds",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-threads"
))]
pub(crate) use input::is_input_claimed;
#[cfg(feature = "test-udev-negative")]
pub(crate) use input::receive_one_for_test;
pub(crate) use input::{InputClaim, input_available, read_bytes, receive_interrupt, try_read_byte};

static CONSOLE: Lock<Option<SerialPort>> = Lock::new(LockName::Console, None);

/// Initializes the serial port. Later calls do nothing.
pub(crate) fn init() {
    let mut console = CONSOLE.lock();
    if console.is_none() {
        // SAFETY: the lock is held and the console is uninitialized, so this
        // is the only initialization of the port and no locked writer exists yet.
        *console = Some(unsafe { SerialPort::initialize() });
    }
}

/// Writes `text` to the console. Output is dropped before [`init`].
pub(crate) fn write_str(text: &str) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_str(text);
    }
}

/// Writes raw bytes (for example, user program output) to the console. Nothing that
/// another CPU writes meanwhile comes between them.
pub(crate) fn write_bytes(bytes: &[u8]) {
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Print);

    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_bytes(bytes);
    }
}

/// Writes formatted output to the console. Output is dropped before [`init`].
pub(crate) fn write_fmt(args: fmt::Arguments<'_>) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_args(args);
    }
}

/// Writes a diagnostic if no CPU owns or is queued for the console.
pub(crate) fn try_write_fmt(args: fmt::Arguments<'_>) -> bool {
    let Some(mut console) = CONSOLE.try_lock() else {
        return false;
    };
    if let Some(port) = console.as_mut() {
        port.write_bounded_args(args);
    }
    true
}

#[cfg(any(feature = "test-cpu-start", feature = "test-smp-unmap"))]
pub(crate) fn hold_for_test(f: impl FnOnce()) {
    let _held = CONSOLE.lock();
    f();
}

/// Writes formatted output without waiting for the console lock. For
/// exception and panic paths only: output may interleave with a writer that
/// was interrupted mid-line.
pub(crate) fn force_write_fmt(args: fmt::Arguments<'_>) {
    // SAFETY: serial output touches no memory the kernel uses. A writer
    // interrupted mid-line may leave a partial line, which
    // emergency reporting accepts.
    let mut port = unsafe { SerialPort::unlocked() };
    port.write_bounded_args(args);
}

/// Writes a boot diagnostic to the display and the serial console.
pub(crate) fn write_boot_log(args: fmt::Arguments<'_>) {
    framebuffer::boot_log(args);
    write_fmt(args);
}

/// Prints a boot diagnostic with a trailing newline.
macro_rules! boot_log {
    ($($arg:tt)*) => {
        $crate::console::write_boot_log(format_args!("{}\n", format_args!($($arg)*)))
    };
}
pub(crate) use boot_log;

/// Prints to the console, with a trailing newline.
macro_rules! println {
    ($($arg:tt)*) => {
        $crate::console::write_fmt(format_args!("{}\n", format_args!($($arg)*)))
    };
}
pub(crate) use println;
