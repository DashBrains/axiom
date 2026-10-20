//! Console `read` and `write` (ADR 0009, ADR 0012), which also serve
//! `File` handles (ADR 0013).

use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::{check_user_range, fs, user_handle, with_own_handles};
use crate::arch::ring3;
use crate::console;
use crate::objects::{Object, arena_error};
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
        match arena.get(object).map_err(arena_error)? {
            Object::Console => Ok(()),
            _ => Err(AxiomError::WrongKind),
        }
    })
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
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
    check_user_range(pointer, length, false)?;

    let mut buffer = [0u8; COPY_CHUNK];
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(COPY_CHUNK as u64) as usize;
        let chunk = buffer.get_mut(..count).ok_or(AxiomError::InvalidArgument)?;
        // SAFETY: the whole range was checked above to lie in the user window
        // and be mapped user-readable in the active address space, and it
        // stays mapped until this syscall returns (U6, U7).
        unsafe { ring3::copy_from_user(pointer + offset, chunk) };
        console::write_bytes(chunk);
        offset += count as u64;
    }
    Ok(length)
}

/// `read(handle, pointer, length)`: validated like `write` (the handle needs
/// READ, the buffer must be user-writable), then blocks until console input
/// is available and copies up to `length` bytes. Returns the count.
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
    check_user_range(pointer, length, true)?;
    if length == 0 {
        return Ok(0);
    }
    // A byte that arrives between the check and the block is not lost: the
    // scheduler wakes an input waiter whenever input is available (S6).
    while !console::input_available() {
        scheduler::block_current(Block::Input);
    }

    let mut buffer = [0u8; COPY_CHUNK];
    let mut count = 0;
    let limit = (length as usize).min(COPY_CHUNK);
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
    // SAFETY: `[pointer, pointer + length)` was checked above to lie in the
    // user window and be mapped user-writable in this thread's address space,
    // which stays active and mapped while the thread runs (U6, U7), and
    // `count <= length`.
    unsafe { ring3::copy_to_user(pointer, bytes) };
    Ok(count as u64)
}
