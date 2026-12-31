//! Kernel console: the platform serial writer behind a spin lock, and the
//! input ([`input`]).
//!
//! Exceptions can interrupt code that holds the lock, so exception and panic
//! paths use [`force_write_fmt`], which never waits for it.

pub(crate) mod framebuffer;
mod input;
mod log;
pub(crate) mod shell;

use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch::serial::SerialPort;
use crate::scheduler;
use crate::synchronization::{Lock, LockGuard, LockName};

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
pub(crate) use crate::arch::serial::testing::inject_input;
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
pub(crate) use input::{
    InputClaim, input_available, publish_input_byte, read_bytes, try_read_byte,
};

static CONSOLE: Lock<Option<SerialPort>> = Lock::new(LockName::Console, None);
static KERNEL_WRITER_WAITING: AtomicBool = AtomicBool::new(false);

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
    write(|port| port.write_str(text));
}

/// Writes raw bytes (for example, user program output) to the console. Nothing that
/// another CPU writes meanwhile comes between them.
pub(crate) fn write_bytes(bytes: &[u8]) {
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Print);

    write(|port| port.write_bytes(bytes));
}

/// Writes formatted output to the console. Output is dropped before [`init`].
pub(crate) fn write_fmt(args: fmt::Arguments<'_>) {
    write(|port| port.write_args(args));
}

fn write(f: impl FnOnce(&mut SerialPort)) {
    let mut console = writer();
    if let Some(port) = console.as_mut() {
        log::drain(log::Output::Ordinary, |args| port.write_args(args));
        f(port);
        log::drain(log::Output::Ordinary, |args| port.write_args(args));
    }
}

fn writer() -> LockGuard<'static, Option<SerialPort>> {
    if !crate::arch::interrupts_enabled() {
        return CONSOLE.lock();
    }
    if !scheduler::is_kernel_thread() {
        // The shell may have dispatched this thread while trying to print.
        // Do not occupy the boot CPU or join the ticket queue ahead of it.
        while KERNEL_WRITER_WAITING.load(Ordering::Acquire)
            && scheduler::current_slot() < scheduler::USER_THREADS
        {
            scheduler::yield_now();
        }
        return CONSOLE.lock();
    }

    if let Some(console) = CONSOLE.try_lock() {
        return console;
    }
    KERNEL_WRITER_WAITING.store(true, Ordering::Release);
    loop {
        if let Some(console) = CONSOLE.try_lock() {
            KERNEL_WRITER_WAITING.store(false, Ordering::Release);
            return console;
        }
        scheduler::work_while_waiting();
    }
}

/// Queues a kernel diagnostic without waiting for the console.
pub(crate) fn log(args: fmt::Arguments<'_>) -> bool {
    let published = log::push(args);
    if published {
        scheduler::task::wake();
    }
    published
}

#[cfg(feature = "test-services")]
pub(crate) use log::fits_for_test;

/// Sends pending diagnostics if the console is free.
pub(crate) fn flush_log() {
    if log::pending()
        && !KERNEL_WRITER_WAITING.load(Ordering::Acquire)
        && let Some(mut console) = CONSOLE.try_lock()
        && let Some(port) = console.as_mut()
    {
        log::drain(log::Output::Ordinary, |args| port.write_args(args));
    }
}

/// The panic owner sends published diagnostics after stopping the other CPUs.
pub(crate) fn panic_log() {
    // SAFETY: the panic owner accepts emergency serial output without the lock.
    let mut port = unsafe { SerialPort::unlocked() };
    log::drain(log::Output::Emergency, |args| port.write_bounded_args(args));
}

/// Tries a diagnostic without waiting for the console or its first UART poll.
pub(crate) fn try_write_fmt(args: fmt::Arguments<'_>) -> bool {
    if KERNEL_WRITER_WAITING.load(Ordering::Acquire) {
        return false;
    }
    let Some(mut console) = CONSOLE.try_lock() else {
        return false;
    };
    console
        .as_mut()
        .is_none_or(|port| port.try_write_bounded_args(args))
}

#[cfg(any(feature = "test-cpu-start", feature = "test-smp-unmap"))]
pub(crate) fn hold_for_test(f: impl FnOnce()) {
    let _held = CONSOLE.lock();
    f();
}

/// Sends a large single write, paused at its midpoint to let another CPU
/// produce diagnostics while the normal console owner is sending bytes.
#[cfg(feature = "test-smp-unmap")]
pub(crate) fn long_write_for_test(midway: impl FnOnce()) {
    static HALF: [u8; 2048] = [b'W'; 2048];
    write(|port| {
        port.write_bytes(&HALF);
        midway();
        port.write_bytes(&HALF);
        port.write_str("\n");
    });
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
