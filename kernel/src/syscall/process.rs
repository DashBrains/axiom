//! The calls to create, start, end, and wait for a process.
//!
//! Both validate in the usual order (U6): the handle through the caller's
//! own table (slot, generation, kind, rights), then counts and lengths,
//! then user memory. `spawn` then reads the program file with no lock held,
//! validates it with `elf-check`, and builds the child with
//! `process::create`, delegating only the listed grants from the caller's own
//! table (H4). `wait` blocks, with no lock held (S2), until the child is settled:
//! its threads have stopped, and its handles and its memory are gone.

use abi::channel::{HandleTransfer, MESSAGE_HANDLES};
use abi::process::{
    ExitInfo, ExitStatus, Grant, MAX_ARGS, MAX_GRANTS, Name, PROCESS_RIGHTS, ProcessCreated,
    ProcessRequest,
};
use abi::{AxiomError, Handle, ObjectKind, Rights, version};
use elf_check::ElfError;
use handle_table::Access;
use object_arena::ObjectId;

use super::fs::Held;
use super::ipc::insert_received;
use super::messages::{
    Request, SendEffects, Transfers, check_distinct, move_or_copy, read_requests,
    resolve_transfer_sources, retain_copies, wake_moves,
};
use super::user_memory::{Read, Record, Round, Stop, UserBuffer, Write, complete, copy_in};
use super::{check_granted_rights, user_handle, with_handle_effect, with_own_handles};
use crate::objects::wait::{self, CallError, Event, NEVER};
use crate::objects::{ObjectArena, ProcessHandles, ProcessState, arena_error};
use crate::process::loader::{self, LoadError};
use crate::process::{
    self, EmptyProcess, GrantSource, NewProcess, ProgramImage, create, resolve_spawn_grant,
    start_locked,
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
    check_granted_rights(grants.iter().map(|&(_, rights)| rights))?;

    let mut args = [0u8; MAX_ARGS];
    let (description, job) = complete(caller, |round| {
        let id = round.handles.get(file, program)?;
        let source = round.memory.check(round.arena, &args_source)?;
        // `create` checks the grants when it takes them, after the image. A
        // call that would wait checks them first, so that it never waits for
        // a page with a grant that is closed or that it may not give.
        if round.memory.must_wait() {
            let version = round.identity.version;
            for &grant in grants {
                let (access, id) = resolve_spawn_grant(round.handles, version, grant)?;
                crate::objects::check_copy(round.arena, id, access.rights)?;
            }
        }
        let present = round.memory.ready()?;

        source.read_to(&present, &mut args)?;
        Ok((Held::take(round.arena, id)?, round.handles.job()))
    })?;
    let description = Held::new(description);
    let args = args.get(..args_length).ok_or(AxiomError::InvalidArgument)?;

    let turn = description.file_turn()?;
    let image = loader::read_program(job, description.node())?;
    drop(turn);
    let mut slot = None;
    let built = create(
        NewProcess {
            image: ProgramImage::Elf(&image),
            name: Name::EMPTY,
            args,
            source: GrantSource::Process(caller),
            grants,
        },
        |_, handles| {
            handles.get(file, program)?;
            handles.check_room(1)
        },
        |arena, handles| {
            slot = Some(handles.reserve_one(arena)?);
            Ok(())
        },
    );
    drop(image);

    let cancel = |slot| {
        crate::objects::with_objects(|arena, _| {
            process::with_handles::<_, AxiomError>(arena, caller, |_, handles| {
                handles.cancel_reserved(slot);
                Ok(())
            })
            .unwrap_or_else(|_| panic!("a spawn reservation outlived its caller"));
        });
    };
    let child = match built {
        Ok(child) => child,
        Err(error) => {
            if let Some(slot) = slot {
                cancel(slot);
            }
            return Err(load_error(error).into());
        }
    };
    let slot = slot.unwrap_or_else(|| panic!("spawn reserved no result slot"));
    let started = with_own_handles(caller, |arena, handles| {
        handles.get(file, program)?;
        start_locked(arena, child)?;
        Ok(handles.fill_reserved(
            slot,
            (Access::new(ObjectKind::Process, PROCESS_RIGHTS), child),
        ))
    });
    match started {
        Ok(handle) => Ok(u64::from(handle.to_raw())),
        Err(error) => {
            cancel(slot);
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

/// The two optional handles are checked for existence before checking kind,
/// rights, permission, and port liveness.
fn check_context(
    (arena, handles): (&ObjectArena, &ProcessHandles),
    caller: ObjectId,
    request: ProcessRequest,
) -> Result<Option<ObjectId>, AxiomError> {
    if request.job != 0 {
        handles.resolve(user_handle(request.job)?)?;
    }
    let port = if request.fault_port == 0 {
        None
    } else {
        let handle = user_handle(request.fault_port)?;
        handles.resolve(handle)?;
        Some(handle)
    };
    if request.job != 0 {
        return Err(AxiomError::WrongKind);
    }
    let Some(port) = port else {
        return Ok(None);
    };

    let id = handles.get(port, Access::new(ObjectKind::FaultPort, Rights::WRITE))?;
    if !process::can_create_foreign(arena, caller)? {
        return Err(AxiomError::AccessDenied);
    }
    if !crate::objects::fault_port::is_open(arena, id) {
        return Err(AxiomError::PeerClosed);
    }
    Ok(Some(id))
}

pub(super) fn create_empty(caller: ObjectId, request: u64, result: u64) -> Result<u64, CallError> {
    let source = UserBuffer::<Read>::new(request, ProcessRequest::SIZE as u64)?;
    let result = UserBuffer::<Write>::new(result, ProcessCreated::SIZE as u64)?;
    let (request, job) = complete(caller, |round| {
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;
        let mut record = [0; ProcessRequest::SIZE];
        source.read_to(&present, &mut record)?;
        let request = ProcessRequest::decode(&record)?;
        if request.fault_port == 0
            && (request.version == version::LEGACY || !version::CURRENT.serves(request.version))
        {
            return Err(AxiomError::AbiMismatch.into());
        }

        round.memory.check(round.arena, &result)?;
        round.memory.settled()?;
        check_context((round.arena, round.handles), caller, request)?;
        EmptyProcess::check_room(round.arena, round.handles)?;
        Ok((request, round.handles.job()))
    })?;
    let mut child = EmptyProcess::new_in(job, request)?;
    complete(caller, |round| {
        let destination = round.memory.check(round.arena, &result)?;
        round.memory.settled()?;
        let foreign_port = check_context((round.arena, round.handles), caller, request)?;
        EmptyProcess::check_room(round.arena, round.handles)?;
        let present = round.memory.ready()?;
        EmptyProcess::ensure_room(round.arena, round.handles)?;

        let created = child.publish((round.arena, round.handles), foreign_port);
        destination.write_validated(&present, &created.encode());
        Ok(0)
    })
}

pub(super) fn end(caller: ObjectId, target: u64) -> Result<u64, CallError> {
    let handle = user_handle(target)?;
    let id = with_handle_effect(
        caller,
        |_, state| {
            state
                .handles
                .get(handle, Access::new(ObjectKind::Process, Rights::ADMIN))
        },
        |arena, id| {
            process::end(arena, id, ProcessState::Killed);
            Ok(id)
        },
    )?;
    if id == caller {
        return Err(CallError::Ended);
    }
    Ok(0)
}

const INSTALL: Access = Access::new(ObjectKind::Process, Rights::WRITE);

/// Installs a batch of handles in the target before its first thread starts.
pub(super) fn install(
    caller: ObjectId,
    [target, records, count, output]: [u64; 4],
) -> Result<u64, CallError> {
    let target = user_handle(target)?;
    with_own_handles(caller, |_, handles| handles.get(target, INSTALL))?;
    let count = usize::try_from(count).map_err(|_| AxiomError::InvalidArgument)?;
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let requests = requests
        .get_mut(..count)
        .filter(|requests| !requests.is_empty())
        .ok_or(AxiomError::InvalidArgument)?;
    let records = UserBuffer::<Read>::new(records, (count * HandleTransfer::SIZE) as u64)?;
    read_requests(caller, (records, requests, NEVER), |_, handles| {
        handles.get(target, INSTALL).map(|_| ())
    })?;
    check_distinct(requests)?;

    let output = UserBuffer::<Write>::new(output, (count * size_of::<u64>()) as u64)?;
    let mut effects = SendEffects::EMPTY;
    complete(caller, |round| {
        install_round(round, (caller, target, &output), (requests, &mut effects))
    })?;
    effects.release();
    Ok(0)
}

#[inline(never)]
fn install_round(
    round: &mut Round<'_>,
    (caller, target, output): (ObjectId, Handle, &UserBuffer<Write>),
    (requests, effects): (&[Request], &mut SendEffects),
) -> Result<(), Stop> {
    let target = round.handles.get(target, INSTALL)?;
    let mut transfers = Transfers::empty();
    {
        // Look up the owner for lock ordering. Report target errors after the output and sources.
        let control = round
            .arena
            .get(target)
            .ok()
            .and_then(|object| object.as_process().ok())
            .filter(|_| target != caller)
            .map(|process| alloc::sync::Arc::clone(&process.control));
        let mut child = control.as_ref().map(|control| control.lock());
        let space = round.memory.lock_space(round.arena)?;
        let output = space.check(output)?;
        round.memory.settled()?;
        resolve_transfer_sources(round, None, (requests, &mut transfers))?;

        let process = round.arena.get(target).map_err(arena_error)?.as_process()?;
        if process.is_foreign {
            return Err(AxiomError::Unsupported.into());
        }
        match process.state {
            ProcessState::Ready => {}
            ProcessState::Running => return Err(AxiomError::Busy.into()),
            ProcessState::Finished(_) | ProcessState::Killed => {
                return Err(AxiomError::NotFound.into());
            }
        }
        let Some(child) = child.as_deref_mut() else {
            return Err(AxiomError::Busy.into());
        };
        child.admit()?;
        let needs_growth = child.handles.free_slots() < requests.len();
        if needs_growth {
            child.handles.check_room(requests.len())?;
        }
        let copy = space.copy_space(&round.memory.ready()?);
        if needs_growth {
            child.handles.ensure(round.arena, requests.len())?;
        }
        let carried = transfers.carried(requests.len());
        retain_copies(round.arena, requests, carried)?;

        move_or_copy(
            (round.arena, round.handles, (caller, round.local)),
            requests,
            (&transfers, effects, false),
        );
        let Ok(installed) = insert_received::<MESSAGE_HANDLES>(&mut child.handles, carried) else {
            panic!("the install target lost its checked handle slots");
        };
        let encoded = installed.map(|handle| u64::from(handle.to_raw()).to_le_bytes());
        let Some(encoded) = encoded.as_flattened().get(..output.len()) else {
            panic!("the install output exceeds its validated count");
        };
        output.write_part_in(&copy, (0, encoded));
    }
    wake_moves(round, (requests, &transfers, effects));
    Ok(())
}

pub(super) fn exit_info(caller: ObjectId, target: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(target)?;
    let child = Access::new(ObjectKind::Process, Rights::READ);
    let output = UserBuffer::<Write>::new(pointer, ExitInfo::SIZE as u64)?;

    complete(caller, |round| {
        let id = round.handles.get(handle, child)?;
        let output = round.memory.check(round.arena, &output)?;
        round.memory.settled()?;
        let result = process::ended(round.arena, id)?.ok_or(AxiomError::Busy)?;
        let present = round.memory.ready()?;

        output.write_validated(&present, &result.exit_info().encode());
        Ok(0)
    })
}
