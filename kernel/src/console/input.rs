//! Console input: a lock-free ring that the boot drain, the serial receive interrupt,
//! and the return of the serial receiver fill. It has one consumer at a time (C1).
//!
//! The producer runs only on the boot CPU, with interrupts masked. A consumer holds
//! [`CLAIMS`], so two of them on different CPUs never get the same byte. A process that
//! has claimed the input owns every byte in the ring and every later one, until it gives
//! the claim back. The kernel's own reader looks at the claims in the hold in which it
//! takes a byte.

use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use crate::arch::serial::SerialPort;
use crate::synchronization::{Lock, LockName};

const CAPACITY: usize = 256;
static BYTES: [AtomicU8; CAPACITY] = [const { AtomicU8::new(0) }; CAPACITY];
/// Next slot the producer writes (only it advances `HEAD`).
static HEAD: AtomicUsize = AtomicUsize::new(0);
/// Next slot a consumer reads. It advances only in a hold of [`CLAIMS`].
static TAIL: AtomicUsize = AtomicUsize::new(0);
/// Bytes dropped because the ring was full.
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Bytes taken per receive interrupt, bounding the handler's work.
const BYTES_PER_INTERRUPT: usize = 32;

/// How many processes have claimed the input. Whoever holds this lock is the consumer.
/// The number changes only while `OBJECTS` is held too, because the claim belongs to a
/// process.
static CLAIMS: Lock<usize> = Lock::new(LockName::Input, 0);

/// The claim of one process to the console input. Its drop gives the claim back.
pub(crate) struct InputClaim(());

impl InputClaim {
    /// Takes the input away from the kernel's shell. The caller holds `OBJECTS`.
    pub(crate) fn new() -> Self {
        *CLAIMS.lock() += 1;
        Self(())
    }
}

impl Drop for InputClaim {
    fn drop(&mut self) {
        *CLAIMS.lock() -= 1;
    }
}

/// Moves bytes into the input ring at boot, on a receive interrupt, or when a
/// driver returns the serial receiver. The boot CPU runs it with interrupts
/// masked. It takes no lock and allocates nothing.
pub(crate) fn receive_interrupt() {
    drain_receiver(BYTES_PER_INTERRUPT);
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn receive_one_for_test() {
    drain_receiver(1);
}

fn drain_receiver(limit: usize) {
    // SAFETY: reading the receive and line-status registers touches no
    // memory and does not disturb a writer holding the console lock.
    let mut port = unsafe { SerialPort::unlocked() };
    for _ in 0..limit {
        let Some(byte) = port.try_read_byte() else {
            break;
        };
        push(byte);
    }
}

/// Appends one byte to the input ring, or drops it if the ring is full.
/// Only the single producer may call this.
fn push(byte: u8) {
    let head = HEAD.load(Ordering::Relaxed);
    let next = (head + 1) % CAPACITY;
    if next == TAIL.load(Ordering::Acquire) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }

    if let Some(cell) = BYTES.get(head) {
        cell.store(byte, Ordering::Relaxed);
    }
    HEAD.store(next, Ordering::Release);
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
    feature = "test-smp-files",
    feature = "test-smp-holds",
    feature = "test-cpu-start",
    feature = "test-smp-ipc"
))]
pub(crate) fn inject_input(bytes: &[u8]) {
    let were_enabled = crate::arch::interrupts_enabled();
    crate::arch::disable_interrupts();
    for &byte in bytes {
        push(byte);
    }
    if were_enabled {
        crate::arch::enable_interrupts();
    }
}

/// Whether input is waiting in the ring. Another consumer can take it before the caller
/// does.
pub(crate) fn input_available() -> bool {
    HEAD.load(Ordering::Acquire) != TAIL.load(Ordering::Acquire)
}

/// Whether a process has claimed the input.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-input",
    feature = "test-sched",
    feature = "test-smp-holds",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-threads"
))]
pub(crate) fn is_input_claimed() -> bool {
    *CLAIMS.lock() != 0
}

/// Takes one input byte for the kernel itself. `None` if there is none, or if it belongs
/// to a process. Task context only.
pub(crate) fn try_read_byte() -> Option<u8> {
    let claims = CLAIMS.lock();
    if *claims != 0 {
        return None;
    }

    take()
}

/// Takes the bytes that are there for a program, up to the length of `buffer`, and
/// returns how many. It is 0 if another consumer was faster. System call context only.
pub(crate) fn read_bytes(buffer: &mut [u8]) -> usize {
    let _consumer = CLAIMS.lock();
    let mut count = 0;
    for slot in buffer {
        let Some(byte) = take() else {
            break;
        };
        *slot = byte;
        count += 1;
    }
    count
}

/// Takes one byte. The caller holds [`CLAIMS`].
fn take() -> Option<u8> {
    let tail = TAIL.load(Ordering::Relaxed);
    if tail == HEAD.load(Ordering::Acquire) {
        return None;
    }

    let byte = BYTES.get(tail)?.load(Ordering::Relaxed);
    TAIL.store((tail + 1) % CAPACITY, Ordering::Release);

    Some(byte)
}
