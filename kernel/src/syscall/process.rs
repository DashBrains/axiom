//! The `spawn` and `wait` syscalls.
//!
//! Both validate in the usual order (U6): the handle through the caller's
//! own table (slot, generation, kind, rights), then counts and lengths,
//! then user memory. `spawn` then reads the program file, validates it with
//! `elf-check`, and builds the child with `process::create`, delegating only
//! the listed grants from the caller's own table (H4). `wait` blocks, with
//! no lock held (S2), until the child's thread has finished.

use abi::process::{ExitStatus, Grant, MAX_ARGS, MAX_GRANTS, PROCESS_RIGHTS};
use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, UserSlice, Write};
use super::{user_handle, with_own_handles};
use crate::objects::{self, arena_error};
use crate::process::loader::{self, LoadError};
use crate::process::{GrantSource, NewProcess, Poll, ProgramImage, create, poll, start_locked};
use crate::scheduler::{self, Block};

/// The error a user sees for a failed load.
fn load_error(error: LoadError) -> AxiomError {
    match error {
        LoadError::Invalid(_) => AxiomError::InvalidImage,
        LoadError::NotFound => AxiomError::NotFound,
        LoadError::Map(error) => error,
    }
}

/// `spawn(file, grants, grant_count, args, args_length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn spawn(
    caller: ObjectId,
    file: u64,
    grants_pointer: u64,
    grant_count: u64,
    args_pointer: u64,
    args_length: u64,
) -> Result<u64, AxiomError> {
    let file = user_handle(file)?;
    let node = with_own_handles(caller, |arena, handles| {
        let id = handles.get(file, Access::new(ObjectKind::File, Rights::READ))?;
        Ok(arena.get(id).map_err(arena_error)?.as_file()?.node())
    })?;
    let count = usize::try_from(grant_count)
        .ok()
        .filter(|&count| count <= MAX_GRANTS)
        .ok_or(AxiomError::InvalidArgument)?;
    let args_length = usize::try_from(args_length)
        .ok()
        .filter(|&length| length <= MAX_ARGS)
        .ok_or(AxiomError::InvalidArgument)?;
    let records_length = count * Grant::SIZE;
    let grant_records = UserSlice::<Read>::new_unless_empty(grants_pointer, records_length as u64)?;
    let args_source = UserSlice::<Read>::new_unless_empty(args_pointer, args_length as u64)?;

    let mut records_buffer = [0u8; MAX_GRANTS * Grant::SIZE];
    let records = grant_records.read_to(&mut records_buffer)?;
    let mut args_buffer = [0u8; MAX_ARGS];
    let args = args_source.read_to(&mut args_buffer)?;

    let mut grants = [(abi::Handle::from_raw(0), Rights::NONE); MAX_GRANTS];
    let (records, _) = records.as_chunks::<{ Grant::SIZE }>();
    for (record, grant) in records.iter().zip(grants.iter_mut()) {
        let decoded = Grant::decode(record).ok_or(AxiomError::InvalidArgument)?;
        *grant = (decoded.handle, decoded.rights);
    }
    let grants = grants.get(..count).ok_or(AxiomError::InvalidArgument)?;

    let image = loader::read_program(node)?;
    let child = create(NewProcess {
        image: ProgramImage::Elf(&image),
        args,
        source: GrantSource::Process(caller),
        grants,
    })
    .map_err(load_error)?;
    drop(image);
    let handle = with_own_handles(caller, |arena, handles| {
        start_locked(arena, child)?;
        handles.insert(Access::new(ObjectKind::Process, PROCESS_RIGHTS), child)
    });
    match handle {
        Ok(handle) => Ok(u64::from(handle.to_raw())),
        Err(error) => {
            // The only reference: destroying it removes a started thread
            // before it ever runs (S5).
            objects::release(&[child]);
            Err(error)
        }
    }
}

/// `wait(process, pointer)`.
pub(super) fn wait(caller: ObjectId, process: u64, pointer: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(process)?;
    with_own_handles(caller, |_, handles| {
        handles.get(handle, Access::new(ObjectKind::Process, Rights::READ))
    })?;
    let destination = UserSlice::<Write>::new(pointer, ExitStatus::SIZE as u64)?;
    loop {
        let outcome = with_own_handles(caller, |arena, handles| {
            let id = handles.get(handle, Access::new(ObjectKind::Process, Rights::READ))?;
            poll(arena, id)
        })?;
        match outcome {
            Poll::Done(result) => {
                destination.write_from(&result.status().encode())?;
                return Ok(0);
            }
            // Holds no lock; woken once the child's thread has finished (S6).
            Poll::Pending(slot) => scheduler::block_current(Block::Child(slot)),
        }
    }
}
