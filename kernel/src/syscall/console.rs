//! Console `read` and `write`, which also serve `File` handles.

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{MAX_COPY, Read, Round, Stop, UserBuffer, Write, complete};
use super::{fs, user_handle, with_own_handles};
use crate::console;
use crate::objects::arena_error;
use crate::objects::wait::CallError;
use crate::scheduler::Block;

/// Most bytes one `read` takes from the console input.
const READ_LIMIT: usize = 256;

/// The kind of the caller's handle (slot and generation checked), so `read`
/// and `write` can serve both consoles and files.
fn handle_kind(caller: ObjectId, handle: Handle) -> Result<ObjectKind, AxiomError> {
    with_own_handles(caller, |_, handles| Ok(handles.resolve(handle)?.0))
}

/// Checks that the caller's `handle` names the console with `right`.
fn check_console(round: &Round<'_>, handle: Handle, right: Rights) -> Result<(), AxiomError> {
    let object = round
        .handles
        .get(handle, Access::new(ObjectKind::Console, right))?;
    round.arena.get(object).map_err(arena_error)?.as_console()
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn write(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    if handle_kind(caller, handle)? == ObjectKind::File {
        return fs::write(caller, handle, pointer, length);
    }
    write_console(caller, handle, (pointer, length))
}

/// `write` on the console. The bytes are printed after the hold, because the serial port is
/// slow. Nothing that another thread does meanwhile stops them, also not a `close` of the
/// handle or the end of the process.
///
/// The buffer is only on this path, because a write to a file has one of its own further
/// down on the same stack.
#[inline(never)]
fn write_console(
    caller: ObjectId,
    handle: Handle,
    (pointer, length): (u64, u64),
) -> Result<u64, CallError> {
    with_own_handles(caller, |_, handles| {
        handles.get(handle, Access::new(ObjectKind::Console, Rights::WRITE))
    })?;
    let source = UserBuffer::<Read>::new(pointer, length)?;

    let mut buffer = [0u8; MAX_COPY];
    let count = complete(caller, |round| {
        check_console(round, handle, Rights::WRITE)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;

        Ok(source.read_to(&present, &mut buffer)?.len())
    })?;

    // An empty one does not wait for the lock of the console.
    if count != 0 {
        console::write_bytes(buffer.get(..count).ok_or(AxiomError::InvalidArgument)?);
    }
    Ok(length)
}

/// `read(handle, pointer, length)`: validated like `write` (the handle needs
/// READ, the buffer must be user-writable), then blocks until console input
/// is available and copies up to `length` bytes. Returns the count, which is 0 only for an
/// empty buffer: if another consumer takes the bytes first, the call waits again.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn read(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(handle)?;
    if handle_kind(caller, handle)? == ObjectKind::File {
        return fs::read(caller, handle, pointer, length);
    }
    with_own_handles(caller, |_, handles| {
        handles.get(handle, Access::new(ObjectKind::Console, Rights::READ))
    })?;
    let destination = UserBuffer::<Write>::new(pointer, length)?;

    #[cfg(feature = "test-delegate-end")]
    crate::tests::hooks::pause_read();

    complete(caller, |round| {
        check_console(round, handle, Rights::READ)?;
        let output = round.memory.check(round.arena, &destination)?;
        if destination.is_empty() {
            return Ok(0);
        }
        if console::input_available() {
            let present = round.memory.ready()?;
            #[cfg(feature = "test-smp-holds")]
            crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Bytes);

            let mut buffer = [0u8; READ_LIMIT];
            let space = output.len().min(READ_LIMIT);
            let space = buffer.get_mut(..space).ok_or(AxiomError::InvalidArgument)?;
            let count = console::read_bytes(space);
            if count != 0 {
                let bytes = space.get(..count).ok_or(AxiomError::InvalidArgument)?;
                output.write_from(&present, bytes)?;
                return Ok(count as u64);
            }
        }

        // A byte that arrives between the look and the block is not lost: the scheduler
        // wakes an input waiter whenever input is available (S6). From the claim on, the
        // kernel's shell takes none.
        if round.wait.page_outcome().is_some() {
            return Err(round.memory.wait());
        }
        round.memory.settled()?;
        round.local.claim_input();
        Err(Stop::Event(Block::Input))
    })
}
