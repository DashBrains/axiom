//! The calls for the threads of a program (ADR 0059). They are provisional, so
//! only a program built for this ABI version reaches them.
//!
//! A program can name only its own threads: no message and no grant carries a
//! handle to one. The first thread of a process has no special role.

use abi::thread::{RIGHTS, ThreadExit};
use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, Record, Stop, UserBuffer, Write, complete_before, copy_in};
use super::{user_handle, with_own_handles};
use crate::arch::user::UserEntry;
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::{ThreadLife, arena_error, delegate_resolved};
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

/// `thread_create(process, flags)`: a thread of the caller's process that waits
/// for `thread_start`.
pub(super) fn create(caller: ObjectId, target: u64, flags: u64) -> Result<u64, AxiomError> {
    if target != 0 || flags != 0 {
        return Err(AxiomError::InvalidArgument);
    }

    with_own_handles(caller, |arena, handles| {
        let thread = process::create_thread(arena, caller)?;
        let handle = delegate_resolved(arena, (thread_with(RIGHTS), thread), handles)
            .inspect_err(|_| process::stop_created(arena, caller, thread))?;
        Ok(u64::from(handle.to_raw()))
    })
}

/// `thread_start(thread, pointer)`.
pub(super) fn start(caller: ObjectId, thread: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(thread)?;
    let startable = thread_with(Rights::ADMIN);
    with_own_handles(caller, |_, handles| handles.get(handle, startable))?;

    let mut record = [0; UserEntry::RECORD_SIZE];
    let copied = Record {
        source: UserBuffer::<Read>::new(pointer, UserEntry::RECORD_SIZE as u64)?,
        destination: &mut record,
        deadline: NEVER,
    };
    copy_in(caller, copied, |handles| {
        handles.get(handle, startable).map(|_| ())
    })?;
    let entry = UserEntry::from_record(&record)?;

    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, startable)?;
        process::start_thread(arena, id, &entry)
    })?;
    Ok(0)
}

/// `thread_wait(thread, timeout, pointer)`. Several threads can wait for one, and
/// each gets the record. A thread that has stopped is reported even if the
/// deadline has passed.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn wait(
    caller: ObjectId,
    thread: u64,
    timeout: u64,
    pointer: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(thread)?;
    let target = thread_with(Rights::READ);
    with_own_handles(caller, |_, handles| handles.get(handle, target))?;
    let destination = UserBuffer::<Write>::new(pointer, ThreadExit::SIZE as u64)?;
    // `FOREVER` stays the highest tick count, which never passes.
    let deadline = clock::ticks().saturating_add(timeout);

    complete_before(caller, deadline, |round| {
        let id = round.handles.get(handle, target)?;
        let destination = round.memory.check(round.arena, &destination)?;
        if id == scheduler::current_thread() {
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
