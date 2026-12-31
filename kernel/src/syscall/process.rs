//! The `spawn` and `wait` syscalls.
//!
//! Both validate in the usual order (U6): the handle through the caller's
//! own table (slot, generation, kind, rights), then counts and lengths,
//! then user memory. `spawn` then reads the program file with no lock held,
//! validates it with `elf-check`, and builds the child with
//! `process::create`, delegating only the listed grants from the caller's own
//! table (H4). `wait` blocks, with no lock held (S2), until the child is settled:
//! its threads have stopped, and its handles and its memory are gone.

use abi::process::{ExitStatus, Grant, MAX_ARGS, MAX_GRANTS, PROCESS_RIGHTS};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use elf_check::ElfError;
use handle_table::Access;
use object_arena::ObjectId;

use super::fs::Held;
use super::user_memory::{Read, Record, Stop, UserBuffer, Write, complete, copy_in};
use super::{check_granted_rights, user_handle, with_own_handles};
use crate::objects::undo_insert;
use crate::objects::wait::{self, CallError, Event, NEVER};
use crate::process::loader::{self, LoadError};
use crate::process::{
    self, GrantSource, NewProcess, ProgramImage, create, resolve_spawn_grant, start_locked,
};
use crate::scheduler::Block;

/// The error a user sees for a failed load.
fn load_error(error: LoadError) -> AxiomError {
    match error {
        LoadError::Invalid(ElfError::AbiMismatch { .. }) => AxiomError::AbiMismatch,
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
) -> Result<u64, CallError> {
    let file = user_handle(file)?;
    let program = Access::new(ObjectKind::File, Rights::READ);
    with_own_handles(caller, |_, handles| handles.get(file, program))?;
    let count = usize::try_from(grant_count)
        .ok()
        .filter(|&count| count <= MAX_GRANTS)
        .ok_or(AxiomError::InvalidArgument)?;
    let args_length = usize::try_from(args_length)
        .ok()
        .filter(|&length| length <= MAX_ARGS)
        .ok_or(AxiomError::InvalidArgument)?;
    let records_length = count * Grant::SIZE;
    let grant_records =
        UserBuffer::<Read>::new_unless_empty(grants_pointer, records_length as u64)?;
    let args_source = UserBuffer::<Read>::new_unless_empty(args_pointer, args_length as u64)?;

    let mut records = [0u8; MAX_GRANTS * Grant::SIZE];
    let copied = Record {
        source: grant_records,
        destination: &mut records,
        deadline: NEVER,
    };
    copy_in(caller, copied, |handles| {
        handles.get(file, program).map(|_| ())
    })?;
    let mut grants = [(Handle::from_raw(0), Rights::NONE); MAX_GRANTS];
    let (records, _) = records.as_chunks::<{ Grant::SIZE }>();
    for (record, grant) in records.iter().zip(grants.iter_mut()).take(count) {
        let decoded = Grant::decode(record).ok_or(AxiomError::InvalidArgument)?;
        *grant = (decoded.handle, decoded.rights);
    }
    let grants = grants.get(..count).ok_or(AxiomError::InvalidArgument)?;
    check_granted_rights(caller, grants.iter().map(|&(_, rights)| rights))?;

    let mut args = [0u8; MAX_ARGS];
    let description = Held::new(complete(caller, |round| {
        let id = round.handles.get(file, program)?;
        let source = round.memory.check(round.arena, &args_source)?;
        // `create` checks the grants when it takes them, after the image. A
        // call that would wait checks them first, so that it never waits for
        // a page with a grant that is closed or that it may not give.
        if round.memory.must_wait() {
            let version = process::version(round.arena, caller)?;
            for &grant in grants {
                let (access, id) = resolve_spawn_grant(round.handles, version, grant)?;
                crate::ipc::check_copy(round.arena, id, access.rights)?;
            }
        }
        let present = round.memory.ready()?;

        source.read_to(&present, &mut args)?;
        Held::take(round.arena, id)
    })?);
    let args = args.get(..args_length).ok_or(AxiomError::InvalidArgument)?;

    let turn = description.file_turn()?;
    let image = loader::read_program(description.node())?;
    drop(turn);
    let child = create(NewProcess {
        image: ProgramImage::Elf(&image),
        args,
        source: GrantSource::Process(caller),
        grants,
    })
    .map_err(load_error)?;
    drop(image);
    let handle = with_own_handles(caller, |arena, handles| {
        handles.get(file, program)?;
        let handle = handles.insert(Access::new(ObjectKind::Process, PROCESS_RIGHTS), child)?;
        start_locked(arena, child).inspect_err(|_| undo_insert(handles, handle))?;
        Ok(handle)
    });
    match handle {
        Ok(handle) => Ok(u64::from(handle.to_raw())),
        Err(error) => {
            process::drop_unstarted(child, Some(caller));
            wait::until_gone(child)?;
            Err(error.into())
        }
    }
}

/// `wait(process, pointer)`.
pub(super) fn wait(caller: ObjectId, process: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(process)?;
    let child = Access::new(ObjectKind::Process, Rights::READ);
    with_own_handles(caller, |_, handles| handles.get(handle, child))?;
    let destination = UserBuffer::<Write>::new(pointer, ExitStatus::SIZE as u64)?;

    complete(caller, |round| {
        let id = round.handles.get(handle, child)?;
        let destination = round.memory.check(round.arena, &destination)?;
        let Some(result) = process::ended(round.arena, id)? else {
            round.memory.settled()?;
            round.wait.register(round.arena, (id, Event::Process));
            return Err(Stop::Event(Block::Process { deadline: NEVER }));
        };
        let present = round.memory.ready()?;

        destination.write_from(&present, &result.status().encode())?;
        Ok(0)
    })
}
