//! Console `read` and `write`, which also serve `File` handles.

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{MAX_COPY, Read, Round, Stop, UserBuffer, Write, complete};
use super::{fs, user_handle, with_own_handles};
use crate::console;
use crate::objects::arena_error;
use crate::objects::wait::CallError;
use crate::process;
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
    with_own_handles(caller, |_, handles| {
        handles.get(handle, Access::new(ObjectKind::Console, Rights::WRITE))
    })?;
    let source = UserBuffer::<Read>::new(pointer, length)?;

    complete(caller, |round| {
        check_console(round, handle, Rights::WRITE)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;

        let mut buffer = [0u8; MAX_COPY];
        console::write_bytes(source.read_to(&present, &mut buffer)?);
        Ok(length)
    })
}

/// `read(handle, pointer, length)`: validated like `write` (the handle needs
/// READ, the buffer must be user-writable), then blocks until console input
/// is available and copies up to `length` bytes. Returns the count.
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

    complete(caller, |round| {
        check_console(round, handle, Rights::READ)?;
        let output = round.memory.check(round.arena, &destination)?;
        if destination.is_empty() {
            return Ok(0);
        }
        // A byte that arrives between the check and the block is not lost:
        // the scheduler wakes an input waiter whenever input is available
        // (S6).
        if !console::input_available() {
            if round.wait.outcome().is_some() {
                return Err(round.memory.wait());
            }
            round.memory.settled()?;
            process::claim_console_input(round.arena, caller)?;
            return Err(Stop::Event(Block::Input));
        }
        let present = round.memory.ready()?;

        let mut buffer = [0u8; READ_LIMIT];
        let mut count = 0;
        for slot in buffer.iter_mut().take(output.len()) {
            let Some(byte) = console::try_read_byte() else {
                break;
            };
            *slot = byte;
            count += 1;
        }
        let bytes = buffer.get(..count).ok_or(AxiomError::InvalidArgument)?;
        output.write_from(&present, bytes)?;
        Ok(count as u64)
    })
}
