//! System calls: the dispatcher and the helpers every syscall
//! shares (U6, U7).
//!
//! The scheduler records the running process here on every switch. Syscalls
//! run on the thread's own kernel stack and are never preempted (S1);
//! `read`, `sleep`, `wait`, `receive`, and `wait_any` block, `yield` gives up
//! the CPU, and every call with a buffer waits for an absent page, each
//! holding no lock (S2).

use core::sync::atomic::{AtomicU32, Ordering};

use abi::{AxiomError, Handle, syscall};
use object_arena::ObjectId;

use crate::devices::{self, entropy};
use crate::objects::{self, Object, ObjectArena, ProcessHandles, arena_error};
use crate::process::UserReturn;
use crate::scheduler::{self, Block, clock};
use user_memory::{MAX_COPY, UserBuffer, Write, complete};

mod console;
mod fs;
mod handles;
mod ipc;
mod net;
mod process;
mod user_memory;

/// Closes a handle as another thread of `process` would (the copy tests).
#[cfg(feature = "test-user-copy")]
pub(crate) use handles::close as close_handle;

/// The running process (raw `ObjectId`; 0 = none).
static CURRENT_PROCESS: AtomicU32 = AtomicU32::new(0);

/// Records the running process (raw `ObjectId`; 0 = none). Called by the
/// scheduler on every switch, with interrupts disabled.
pub(crate) fn set_running(process: u32) {
    CURRENT_PROCESS.store(process, Ordering::Release);
}

/// Dispatches a decoded user call on the running thread's kernel stack.
/// IRQs may run during a call. The timer leaves the call running (S1),
/// and the call releases every lock before yielding (S2).
pub(crate) fn handle(number: u64, args: [u64; 5]) -> (u64, u64) {
    match dispatch(number, args) {
        Ok(value) => (syscall::STATUS_OK, value),
        Err(error) => (u64::from(error.code()), 0),
    }
}

fn dispatch(number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    let [arg0, arg1, arg2, arg3, arg4] = args;
    let process = match CURRENT_PROCESS.load(Ordering::Acquire) {
        0 => return Err(AxiomError::Busy),
        raw => ObjectId::from_raw(raw),
    };
    match number {
        syscall::WRITE => console::write(process, arg0, arg1, arg2),
        syscall::EXIT => scheduler::finish_current(UserReturn::Exited(arg0)),
        syscall::CLOSE => handles::close(process, arg0).map(|()| 0),
        syscall::DUPLICATE => handles::duplicate(process, arg0, arg1),
        syscall::YIELD => {
            scheduler::yield_now();
            Ok(0)
        }
        syscall::READ => console::read(process, arg0, arg1, arg2),
        syscall::SLEEP => sleep(arg0),
        syscall::OPEN => fs::open(process, arg0, arg1, arg2, arg3),
        syscall::SEEK => fs::seek(process, arg0, arg1, arg2),
        syscall::TRUNCATE => fs::truncate(process, arg0, arg1),
        syscall::STAT => fs::stat(process, arg0, arg1),
        syscall::READDIR => fs::readdir(process, arg0, arg1, arg2, arg3),
        syscall::MKDIR => fs::mkdir(process, arg0, arg1, arg2),
        syscall::UNLINK => fs::unlink(process, arg0, arg1, arg2),
        syscall::RMDIR => fs::rmdir(process, arg0, arg1, arg2),
        syscall::RENAME => fs::rename(process, arg0, arg1, arg2, arg3, arg4),
        syscall::SPAWN => process::spawn(process, arg0, arg1, arg2, arg3, arg4),
        syscall::WAIT => process::wait(process, arg0, arg1),
        syscall::SYNC => fs::sync(process, arg0),
        syscall::CHANNEL => ipc::channel(process),
        syscall::SEND => ipc::send(process, arg0, arg1, arg2, arg3, arg4),
        syscall::RECEIVE => ipc::receive(process, arg0, arg1, arg2, arg3, arg4),
        syscall::WAIT_ANY => ipc::wait_any(process, arg0, arg1, arg2),
        syscall::NET_SEND => net::send(process, arg0, arg1, arg2),
        syscall::NET_RECEIVE => net::receive(process, arg0, arg1, arg2),
        syscall::NET_INFO => net::info(process, arg0, arg1),
        syscall::TICKS => Ok(clock::ticks()),
        syscall::TIME => devices::wall_clock::now().ok_or(AxiomError::Unavailable),
        syscall::RANDOM => random(process, arg0, arg1),
        _ => Err(AxiomError::InvalidArgument),
    }
}

/// A handle from a register value; one wider than 32 bits names no handle.
fn user_handle(raw: u64) -> Result<Handle, AxiomError> {
    u32::try_from(raw)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Runs `f` on the calling process's handle table, under the `OBJECTS` lock.
fn with_own_handles<R>(
    process: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    objects::with_objects(|arena, _| {
        let mut handles = core::mem::take(
            &mut arena
                .get_mut(process)
                .map_err(arena_error)?
                .as_process_mut()?
                .handles,
        );

        let result = f(arena, &mut handles);

        if let Ok(Object::Process(process)) = arena.get_mut(process) {
            process.handles = handles;
        }
        result
    })
}

/// `sleep(ticks)`: blocks for at least `ticks` timer ticks; 0 yields.
fn sleep(ticks: u64) -> Result<u64, AxiomError> {
    if ticks == 0 {
        scheduler::yield_now();
    } else {
        scheduler::block_current(Block::Until(clock::ticks().saturating_add(ticks)));
    }
    Ok(0)
}

/// `random(pointer, length)`: checks the length, then that a source exists,
/// then the user memory; fills a buffer on the kernel stack and copies it
/// out only if it filled completely.
fn random(process: ObjectId, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    if length > syscall::MAX_RANDOM {
        return Err(AxiomError::InvalidArgument);
    }
    if !entropy::present() {
        return Err(AxiomError::Unavailable);
    }
    if length == 0 {
        return Ok(0);
    }
    let destination = UserBuffer::<Write>::new(pointer, length)?;

    complete(process, |round| {
        let destination = round.memory.check(&destination)?;
        let present = round.memory.ready()?;

        let mut buffer = [0u8; MAX_COPY];
        let bytes = buffer
            .get_mut(..destination.len())
            .ok_or(AxiomError::InvalidArgument)?;
        entropy::fill(bytes).map_err(|error| match error {
            entropy::EntropyError::Unavailable => AxiomError::Unavailable,
            entropy::EntropyError::Failed => AxiomError::Busy,
        })?;
        destination.write_from(&present, bytes)?;
        Ok(length)
    })
}
