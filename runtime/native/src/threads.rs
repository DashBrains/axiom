//! The threads of a program (ADR 0059). These calls are provisional: a program
//! that uses them runs only on a kernel of the ABI version it was built for.
//!
//! The items follow the calls one by one. The program supplies the stack, the
//! block of thread-local variables, and the first instruction of each thread
//! itself, which must be an assembly stub, because no return address is on the
//! stack. For a closure as a thread, a program uses [`thread`](crate::thread).

use abi::arch::x86_64::{THREAD_SET_POINTER, ThreadStart};
use abi::process::Name;
use abi::thread::ThreadExit;
use abi::{AxiomError, syscall as numbers};
use core::arch::asm;

use crate::{Deadline, OwnedHandle, address, address_mut, best_effort, handle_from, raw, syscall};

/// A handle to the calling thread. It can be neither sent nor granted.
///
/// # Errors
///
/// `OutOfMemory` if the program has no free handle slot.
pub fn thread_self() -> Result<OwnedHandle, AxiomError> {
    syscall(numbers::THREAD_SELF, [0; 5])
        .and_then(handle_from)
        .map(OwnedHandle::adopt)
}

/// Creates a thread, which runs after [`thread_start`]. If its last handle
/// closes before that, the thread is gone.
///
/// # Errors
///
/// `OutOfMemory` if the program or the system has all the threads it can have,
/// or if the program has no free handle slot.
pub fn thread_create() -> Result<OwnedHandle, AxiomError> {
    thread_create_for(None, None)
}

/// Creates a stopped thread. With no target it belongs to the caller.
/// A target process handle needs `WRITE` and limits the returned rights.
/// A process other than the caller must still be created.
///
/// # Errors
///
/// `Busy` if a different process has started, `NotFound` if it has ended,
/// `AccessDenied` without `WRITE`, or `OutOfMemory` at a thread or handle limit.
pub fn thread_create_for(
    target: Option<&OwnedHandle>,
    name: Option<Name>,
) -> Result<OwnedHandle, AxiomError> {
    let target = target.map(OwnedHandle::as_handle).transpose()?;
    let name = name.map(Name::encode);
    syscall(
        numbers::THREAD_CREATE,
        [
            target.map_or(0, raw),
            0,
            name.as_ref().map_or(0, |bytes| address(bytes)),
            0,
            0,
        ],
    )
    .and_then(handle_from)
    .map(OwnedHandle::adopt)
}

/// Starts a created thread, whose handle needs `ADMIN`. It then runs with or
/// without a handle.
///
/// # Safety
///
/// `start` must name code that never returns, and a stack and a thread pointer
/// that fit that code. Until the thread has stopped, nothing else can use the
/// stack, and no page of it can leave.
///
/// # Errors
///
/// `InvalidArgument` for a field with a value that is not accepted,
/// `AlreadyExists` if the thread is live, `NotFound` if it has stopped, and
/// `Busy` if a different thread started the target process.
pub unsafe fn thread_start(thread: &OwnedHandle, start: &ThreadStart) -> Result<(), AxiomError> {
    let record = start.encode();
    syscall(
        numbers::THREAD_START,
        [raw(thread.as_handle()?), address(&record), 0, 0, 0],
    )
    .map(|_| ())
}

/// Starts a created thread of a foreign process, whose handle needs `ADMIN`.
/// Its first turn delivers a start report to the process's fault port before
/// entering user mode.
///
/// # Errors
///
/// `AlreadyExists` if the thread is live, `NotFound` if it or its process has
/// ended, or `InvalidArgument` for a native thread.
pub fn thread_start_foreign(thread: &OwnedHandle) -> Result<(), AxiomError> {
    syscall(
        numbers::THREAD_START,
        [raw(thread.as_handle()?), 0, 0, 0, 0],
    )
    .map(|_| ())
}

/// Ends the calling thread with `code`. Nothing on its stack is dropped. With the
/// last thread, the program ends with code 0.
pub fn thread_exit(code: u64) -> ! {
    best_effort(syscall(numbers::THREAD_EXIT, [code, 0, 0, 0, 0]));

    // The call never returns. If it did, the thread faults and does not go on.
    // SAFETY: `ud2` raises #UD, which the kernel contains.
    unsafe { asm!("ud2", options(nomem, nostack, noreturn)) }
}

/// Blocks until the thread has stopped, and returns how. Afterward the caller can
/// use its stack again. The handle needs `READ`.
///
/// # Errors
///
/// `TimedOut` if the thread still runs at the deadline, and `InvalidArgument` for
/// the calling thread itself.
pub fn thread_wait(thread: &OwnedHandle, deadline: Deadline) -> Result<ThreadExit, AxiomError> {
    let mut record = [0u8; ThreadExit::SIZE];
    syscall(
        numbers::THREAD_WAIT,
        [
            raw(thread.as_handle()?),
            deadline.to_raw(),
            address_mut(&mut record),
            0,
            0,
        ],
    )?;

    ThreadExit::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// Sets the thread pointer of the calling thread, the base of `fs`.
///
/// # Safety
///
/// The code of this thread must expect the new value from here on. Thread-local
/// variables lie at fixed distances from it, and the runtime has set it so that
/// they work.
///
/// # Errors
///
/// `InvalidArgument` for an address that a program cannot have.
pub unsafe fn thread_set_pointer(value: u64) -> Result<(), AxiomError> {
    syscall(THREAD_SET_POINTER, [value, 0, 0, 0, 0]).map(|_| ())
}
