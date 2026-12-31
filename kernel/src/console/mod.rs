//! Kernel console: the platform serial writer behind a spin lock, and a
//! lock-free input ring filled by the boot drain and serial receive interrupt.
//!
//! Exceptions can interrupt code that holds the lock, so exception and panic
//! paths use [`force_write_fmt`], which never waits for it. Input has a
//! single producer at a time and consumers that never run
//! concurrently (the shell task and `read` syscalls, which are never
//! preempted), so atomics suffice (C1).

pub(crate) mod framebuffer;
pub(crate) mod shell;

use core::fmt;
use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use crate::arch::serial::SerialPort;
use crate::synchronization::{Lock, LockName};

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

/// Writes raw bytes (for example, user program output) to the console.
pub(crate) fn write_bytes(bytes: &[u8]) {
    if let Some(port) = CONSOLE.lock().as_mut() {
        port.write_bytes(bytes);
    }
}

const INPUT_CAPACITY: usize = 256;
static INPUT: [AtomicU8; INPUT_CAPACITY] = [const { AtomicU8::new(0) }; INPUT_CAPACITY];
/// Next slot the producer writes (only it advances `INPUT_HEAD`).
static INPUT_HEAD: AtomicUsize = AtomicUsize::new(0);
/// Next slot a consumer reads (only consumers advance `INPUT_TAIL`).
static INPUT_TAIL: AtomicUsize = AtomicUsize::new(0);
/// Bytes dropped because the ring was full.
static INPUT_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Bytes taken per receive interrupt, bounding the handler's work.
const BYTES_PER_INTERRUPT: usize = 32;

/// Moves bytes into the input ring from the boot drain or receive handler.
/// Both callers run with CPU interrupts masked. Lock-free and allocation-free.
pub(crate) fn receive_interrupt() {
    // SAFETY: reading the receive and line-status registers touches no
    // memory and does not disturb a writer holding the console lock.
    let mut port = unsafe { SerialPort::unlocked() };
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

/// Adds bytes to the input ring as if they had arrived on the serial port (test
/// kernels with no serial input). Interrupts are disabled meanwhile, so the
/// receive handler cannot produce at the same time.
#[cfg(any(
    feature = "test-sched",
    feature = "test-spawn",
    feature = "test-edit",
    feature = "test-user-copy",
    feature = "test-stop",
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-threads",
    feature = "test-smp-ipc"
))]
pub(crate) fn inject_input(bytes: &[u8]) {
    let were_enabled = crate::arch::interrupts_enabled();
    crate::arch::disable_interrupts();
    for &byte in bytes {
        push_input(byte);
    }
    if were_enabled {
        crate::arch::enable_interrupts();
    }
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
        port.write_args(args);
    }
}

/// Writes formatted output without waiting for the console lock. For
/// exception and panic paths only: output may interleave with a writer that
/// was interrupted mid-line.
pub(crate) fn force_write_fmt(args: fmt::Arguments<'_>) {
    // SAFETY: serial output touches no memory the kernel uses. A writer
    // interrupted on the single CPU may leave interleaved output, which
    // emergency reporting accepts.
    let mut port = unsafe { SerialPort::unlocked() };
    port.write_emergency_args(args);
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
