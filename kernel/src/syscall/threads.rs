//! The calls for the threads of a program (ADR 0059). They are provisional, so
//! only a program built for this ABI version reaches them.
//!
//! A process handle permits creating threads before another process starts.
//! No message or grant carries a thread handle.

use abi::clock::tick_of_deadline;
use abi::process::Name;
use abi::thread::{RIGHTS, ThreadExit};
use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{
    Read, Round, Stop, UserBuffer, Write, complete, complete_before, complete_then,
};
use super::{user_handle, with_own_handles};
use crate::arch::user::UserEntry;
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::{ProcessHandles, ThreadLife, arena_error, delegate_resolved};
use crate::process;
use crate::scheduler::{self, Block, ThreadEnd, clock};

const fn thread_with(rights: Rights) -> Access {
    Access::new(ObjectKind::Thread, rights)
}

/// `thread_self()`: a handle to the calling thread. It can not be sent.
pub(super) fn own(caller: ObjectId) -> Result<u64, AxiomError> {
    let thread = scheduler::current_thread();
    with_own_handles(caller, |arena, handles| {
        let handle = delegate_resolved(arena, (thread_with(RIGHTS), thread), handles)?;
        Ok(u64::from(handle.to_raw()))
    })
}

/// Resolves the optional process and the rights it can give to a thread.
fn resolve_target(
    handles: &ProcessHandles,
    caller: ObjectId,
    target: Option<abi::Handle>,
) -> Result<(ObjectId, Rights), AxiomError> {
    let Some(target) = target else {
        return Ok((caller, RIGHTS));
    };
    let (kind, rights, process) = handles.resolve(target)?;
    if kind != ObjectKind::Process {
        return Err(AxiomError::WrongKind);
    }
    if !rights.contains(Rights::WRITE) {
        return Err(AxiomError::AccessDenied);
    }
    Ok((process, RIGHTS.intersection(rights)))
}

/// `thread_create(process, flags, name)`.
pub(super) fn create(caller: ObjectId, [target, flags, name]: [u64; 3]) -> Result<u64, CallError> {
    let target = (target != 0).then(|| user_handle(target)).transpose()?;
    let name = (name != 0)
        .then(|| UserBuffer::<Read>::new(name, Name::SIZE as u64))
        .transpose()?;

    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Hold);
    let resolve = |round: &mut Round<'_>| {
        let (target, rights) = resolve_target(round.handles, caller, target)?;
        if flags != 0 {
            return Err(AxiomError::InvalidArgument.into());
        }
        let name = if let Some(name) = &name {
            let source = round.memory.check(round.arena, name)?;
            let present = round.memory.ready()?;
            let mut bytes = [0; Name::SIZE];
            source.read_to(&present, &mut bytes)?;
            Name::decode(bytes)?
        } else {
            Name::EMPTY
        };

        let thread = process::create_thread(
            (round.arena, Some((round.handles, round.local))),
            (caller, target),
            name,
        )?;
        let handle = delegate_resolved(round.arena, (thread_with(rights), thread), round.handles);
        Ok((target, thread, handle))
    };
    let mut drained = false;
    let handle = loop {
        match complete_then(caller, resolve, |arena, (target, thread, handle)| {
            handle.inspect_err(|_| process::stop_created(arena, target, thread))
        }) {
            Ok(result) => break result?,
            Err(CallError::Failed(AxiomError::OutOfMemory))
                if !drained
                    && process::usermode::has_reclaimable_stacks()
                    && process::usermode::drain_spare_stacks() != 0 =>
            {
                drained = true;
            }
            Err(error) => return Err(error),
        }
    };
    Ok(u64::from(handle.to_raw()))
}

/// `thread_start(thread, pointer)`.
pub(super) fn start(caller: ObjectId, thread: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(thread)?;
    let startable = thread_with(Rights::ADMIN);

    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Hold);
    complete(caller, |round| {
        let id = round.handles.get(handle, startable)?;
        if process::thread_is_foreign(round.arena, id)? {
            if pointer != 0 {
                return Err(AxiomError::InvalidArgument.into());
            }
            process::start_thread(round.arena, (caller, id), (None, Some(round.local)))?;
            return Ok(0);
        }

        let source = UserBuffer::<Read>::new(pointer, UserEntry::RECORD_SIZE as u64)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;
        let mut record = [0; UserEntry::RECORD_SIZE];
        source.read_to(&present, &mut record)?;
        let limits = process::thread_limits(round.arena, id)?;
        let entry = UserEntry::from_record(&record, limits)?;

        process::start_thread(round.arena, (caller, id), (Some(&entry), Some(round.local)))?;
        Ok(0)
    })
}

/// `thread_wait(thread, deadline, pointer)`. Several threads can wait for one, and
/// each gets the record. A thread that has stopped is reported even if the
/// deadline has passed.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn wait(
    caller: ObjectId,
    thread: u64,
    deadline: u64,
    pointer: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(thread)?;
    let target = thread_with(Rights::READ);
    with_own_handles(caller, |_, handles| handles.get(handle, target))?;
    let destination = UserBuffer::<Write>::new(pointer, ThreadExit::SIZE as u64)?;
    let deadline = tick_of_deadline(deadline);

    complete_before(caller, deadline, |round| {
        let id = round.handles.get(handle, target)?;
        let destination = round.memory.check(round.arena, &destination)?;
        if id == round.identity.thread {
            return Err(AxiomError::InvalidArgument.into());
        }

        let thread = round.arena.get(id).map_err(arena_error)?.as_thread()?;
        let ThreadLife::Stopped(end) = thread.state else {
            if deadline != NEVER && clock::ticks() >= deadline {
                return Err(AxiomError::TimedOut.into());
            }
            round.memory.settled()?;
            round.wait.register(round.arena, (id, Event::Thread));
            return Err(Stop::Event(Block::Thread { deadline }));
        };
        let present = round.memory.ready_past_deadline()?;

        destination.write_from(&present, &exit_record(end).encode())?;
        Ok(0)
    })
}

const fn exit_record(end: ThreadEnd) -> ThreadExit {
    match end {
        ThreadEnd::Exited(code) => ThreadExit::Exited(code),
        ThreadEnd::Faulted => ThreadExit::Faulted,
        ThreadEnd::WithProcess => ThreadExit::WithProcess,
    }
}
