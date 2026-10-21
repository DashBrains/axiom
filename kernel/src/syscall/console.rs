//! Console `read` and `write`, which also serve `File` handles.

use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, UserSlice, Write};
use super::{fs, user_handle, with_own_handles};
use crate::console;
use crate::objects::arena_error;
use crate::scheduler::{self, Block};

/// Bytes copied from user memory per step of `write`.
const COPY_CHUNK: usize = 256;

/// The kind of the caller's handle (slot and generation checked), so `read`
/// and `write` can serve both consoles and files.
fn handle_kind(process: ObjectId, handle: u64) -> Result<ObjectKind, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |_, handles| Ok(handles.resolve(handle)?.0))
}

/// Checks that the caller's `handle` names the console with `right`.
fn console_handle(process: ObjectId, handle: u64, right: Rights) -> Result<(), AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |arena, handles| {
        let object = handles.get(handle, Access::new(ObjectKind::Console, right))?;
        arena.get(object).map_err(arena_error)?.as_console()
    })
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn write(
    process: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    if handle_kind(process, handle)? == ObjectKind::File {
        return fs::write(process, user_handle(handle)?, pointer, length);
    }
    console_handle(process, handle, Rights::WRITE)?;
    let source = UserSlice::<Read>::new(pointer, length)?;

    let mut buffer = [0u8; COPY_CHUNK];
    let mut offset = 0;
    while offset < source.len() {
        let count = (source.len() - offset).min(COPY_CHUNK);
        let chunk = buffer.get_mut(..count).ok_or(AxiomError::InvalidArgument)?;
        source.read_at(offset, chunk)?;
        console::write_bytes(chunk);
        offset += count;
    }
    Ok(length)
}

/// `read(handle, pointer, length)`: validated like `write` (the handle needs
/// READ, the buffer must be user-writable), then blocks until console input
/// is available and copies up to `length` bytes. Returns the count.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn read(
    process: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    if handle_kind(process, handle)? == ObjectKind::File {
        return fs::read(process, user_handle(handle)?, pointer, length);
    }
    console_handle(process, handle, Rights::READ)?;
    let destination = UserSlice::<Write>::new(pointer, length)?;
    if destination.is_empty() {
        return Ok(0);
    }
    // A byte that arrives between the check and the block is not lost: the
    // scheduler wakes an input waiter whenever input is available (S6).
    while !console::input_available() {
        scheduler::block_current(Block::Input);
    }

    let mut buffer = [0u8; COPY_CHUNK];
    let mut count = 0;
    let limit = destination.len().min(COPY_CHUNK);
    while count < limit {
        let Some(byte) = console::try_read_byte() else {
            break;
        };
        if let Some(slot) = buffer.get_mut(count) {
            *slot = byte;
        }
        count += 1;
    }

    let bytes = buffer.get(..count).ok_or(AxiomError::InvalidArgument)?;
    destination.write_from(bytes)?;
    Ok(count as u64)
}
