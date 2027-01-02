//! Fault-port calls. The receiver and the caller's buffers are checked again
//! in every round before a report or answer takes effect.

use crate::arch::user::{Registers, check_answer};
use abi::fault::{END_THREAD, FaultAnswer, FaultReport, MAX_MEMORY_COPY, PASS, RESUME};
use abi::{AxiomError, ObjectKind, Rights};
use fault_port::{Look, Mode};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{
    CheckedBuffer, Direction, PagesPresent, Read, Round, Stop, UserBuffer, Write, complete,
    complete_then,
};
use super::{user_handle, with_handle_effect, with_own_handles};
use crate::objects::fault_port::{self as ports, Port, Target};
use crate::objects::wait::{CallError, Event};
use crate::objects::{self, Object, ProcessHandles, drop_reference};
use crate::process;

const PORT_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

const REGISTERS_SIZE: u64 = Registers::SIZE as u64;

pub(super) fn create(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        if !arena.has_free_slot() {
            return Err(AxiomError::OutOfMemory);
        }
        handles.check_room(1)?;
        arena.ensure_slots(1, |arena| handles.ensure(arena, 1))?;

        let id = arena.insert_in(handles.job(), Object::FaultPort(Port::new(caller)))?;
        let access = Access::new(ObjectKind::FaultPort, PORT_RIGHTS);
        let handle = handles
            .insert(access, id)
            .inspect_err(|_| drop_reference(arena, id))?;
        Ok(u64::from(handle.to_raw()))
    })
}

fn target(handles: &ProcessHandles, caller: ObjectId, value: u64) -> Result<Target, AxiomError> {
    if value == 0 {
        return Ok(Target::Process(caller));
    }

    let (kind, rights, id) = handles.resolve(user_handle(value)?)?;
    let target = if kind == ObjectKind::Thread {
        Target::Thread(id)
    } else if kind == ObjectKind::Process {
        Target::Process(id)
    } else {
        return Err(AxiomError::WrongKind);
    };
    if !rights.contains(Rights::ADMIN) {
        return Err(AxiomError::AccessDenied);
    }

    Ok(target)
}

pub(super) fn bind(caller: ObjectId, target_value: u64, port: u64) -> Result<u64, AxiomError> {
    let resolve = |_: &mut objects::ObjectArena, state: &mut objects::HandleState| {
        let handles = &state.handles;
        let target = target(handles, caller, target_value)?;
        let port = if port == 0 {
            None
        } else {
            let access = Access::new(ObjectKind::FaultPort, Rights::WRITE);
            Some(ports::port_id(handles.get(user_handle(port)?, access)?))
        };
        Ok((target, port))
    };
    let diagnostic = with_handle_effect(caller, resolve, |arena, (target, port)| {
        target.bind(arena, port)
    })?;
    if let Some(diagnostic) = diagnostic {
        diagnostic.write();
    }
    Ok(0)
}

/// Checks the pointer and size pair before either buffer is accessed.
fn registers_buffer<D: Direction>(
    pointer: u64,
    size: u64,
) -> Result<Option<UserBuffer<D>>, AxiomError> {
    match (pointer, size) {
        (0, 0) => Ok(None),
        (0, _) => Err(AxiomError::InvalidArgument),
        (pointer, REGISTERS_SIZE) if pointer.checked_add(size).is_some() => {
            Ok(Some(UserBuffer::new(pointer, size)?))
        }
        _ => Err(AxiomError::InvalidArgument),
    }
}

pub(super) fn receive(caller: ObjectId, args: [u64; 4]) -> Result<u64, CallError> {
    let [receiver, report, registers, size] = args;
    let receiver = user_handle(receiver)?;
    let access = Access::new(ObjectKind::FaultPort, Rights::READ);
    complete(caller, |round| {
        let id = round.handles.get(receiver, access)?;
        let report_buffer = UserBuffer::<Write>::new(report, FaultReport::SIZE as u64)?;
        let registers_buffer = registers_buffer::<Write>(registers, size)?;
        if report.checked_add(FaultReport::SIZE as u64).is_none()
            || registers_buffer
                .as_ref()
                .is_some_and(|buffer| report_buffer.overlaps(buffer))
        {
            return Err(AxiomError::InvalidArgument.into());
        }

        let destination = round.memory.check(round.arena, &report_buffer)?;
        let registers = registers_buffer
            .as_ref()
            .map(|buffer| round.memory.check(round.arena, buffer))
            .transpose()?;
        round.memory.settled()?;
        let port = ports::port_id(id);
        if !ports::is_readable(round.arena, id) {
            ports::remember_receiver(round.arena, port);
            return Err(AxiomError::Busy.into());
        }

        let present = round.memory.ready()?;
        let (report, saved) = ports::receive(round.arena, port)?;
        destination.write_validated(&present, &report.encode());
        if let Some(registers) = registers {
            registers.write_validated(&present, &saved.encode());
        }
        Ok(0)
    })
}

pub(super) fn answer(caller: ObjectId, receiver: u64, pointer: u64) -> Result<u64, CallError> {
    let receiver = user_handle(receiver)?;
    let access = Access::new(ObjectKind::FaultPort, Rights::READ);
    let source = UserBuffer::<Read>::new(pointer, FaultAnswer::SIZE as u64)?;

    let mut awaited_registers = false;
    let mut answer_refused = None;
    let mut registers_refused = None;
    let mut registers = None;
    let resolve = |round: &mut Round<'_>| {
        let port = ports::port_id(round.handles.get(receiver, access)?);
        let refused = if core::mem::take(&mut awaited_registers) {
            &mut registers_refused
        } else {
            &mut answer_refused
        };
        *refused = refused.or(round.wait.outcome());

        let source = round.memory.check(round.arena, &source)?;
        round.memory.settled()?;
        if let Some(error) = answer_refused {
            return Err(error.into());
        }
        let mut bytes = [0; FaultAnswer::SIZE];
        let present = round
            .memory
            .pages_present()
            .ok_or(Stop::AbsentPage(round.memory.space()))?;
        source.read_to(&present, &mut bytes)?;
        let answer = FaultAnswer::decode(&bytes);
        awaited_registers = true;
        read_answer_registers(round, (answer, registers_refused), &mut registers)?;

        let Look::Held { thread, mode } = fault_port::look(round.arena, port, answer.ticket) else {
            return Err(AxiomError::NotFound.into());
        };
        match (mode, answer.action) {
            (Mode::Native | Mode::Foreign, RESUME) => {
                if let Some(registers) = registers.as_ref() {
                    let end =
                        process::thread_limits(round.arena, ports::thread_object(thread))?.end();
                    check_answer(registers, end)?;
                }
                #[cfg(feature = "test-performance")]
                if mode == Mode::Foreign && crate::tests::performance::is_uid_service(caller) {
                    ports::note_performance_answer(round.arena, thread, registers.as_ref());
                }
                ports::resume(round.arena, thread, registers.as_ref());
                Ok(None)
            }
            (Mode::Native, PASS) | (Mode::Foreign, END_THREAD) => Ok(Some((mode, thread))),
            _ => Err(AxiomError::Unsupported.into()),
        }
    };
    let diagnostic = complete_then(caller, resolve, |arena, report| match report {
        Some((Mode::Native, thread)) => ports::move_outward(arena, thread),
        Some((Mode::Foreign, thread)) => {
            ports::end_thread(arena, thread);
            None
        }
        None => None,
    })?;
    if let Some(diagnostic) = diagnostic {
        diagnostic.write();
    }
    Ok(0)
}

#[inline(never)]
fn read_answer_registers(
    round: &Round<'_>,
    (answer, refused): (FaultAnswer, Option<AxiomError>),
    registers: &mut Option<Registers>,
) -> Result<(), Stop> {
    if answer.reserved != 0
        || !matches!(answer.action, RESUME | PASS | END_THREAD)
        || (answer.action != RESUME && (answer.registers != 0 || answer.size != 0))
    {
        return Err(AxiomError::InvalidArgument.into());
    }
    let Some(buffer) = registers_buffer::<Read>(answer.registers, u64::from(answer.size))? else {
        *registers = None;
        return Ok(());
    };

    let source = round.memory.check(round.arena, &buffer)?;
    round.memory.settled()?;
    if let Some(error) = refused {
        return Err(error.into());
    }
    let mut bytes = [0; Registers::SIZE];
    let present = round
        .memory
        .pages_present()
        .ok_or(Stop::AbsentPage(round.memory.space()))?;
    source.read_to(&present, &mut bytes)?;
    *registers = Some(Registers::decode(&bytes));
    Ok(())
}

pub(super) fn stop(caller: ObjectId, receiver: u64, label: u64) -> Result<u64, AxiomError> {
    let receiver = user_handle(receiver)?;
    let access = Access::new(ObjectKind::FaultPort, Rights::READ);
    let (port, thread, claimed) = with_own_handles(caller, |arena, handles| {
        let port = handles.get(receiver, access)?;
        let (thread, claimed) = ports::request(arena, port, label)?;
        Ok((port, thread, claimed))
    })?;

    if let Some(cpu) = claimed.filter(|&cpu| cpu != crate::arch::cpu_index()) {
        crate::arch::confirm_kernel_entry(cpu);
        #[cfg(feature = "test-linux-stop")]
        crate::tests::linux_probe::confirmed_peer_stop();
    }

    #[cfg(feature = "test-tickets-stop")]
    crate::tests::tickets_stop::before_recheck();
    objects::with_objects(|arena, _| {
        if !ports::is_open(arena, port) || ports::live_thread(arena, thread).is_none() {
            return Err(AxiomError::NotFound);
        }
        Ok(0)
    })
}

pub(super) fn read_memory(caller: ObjectId, args: [u64; 5]) -> Result<u64, CallError> {
    copy_memory(
        caller,
        args,
        |(own, own_pages), (remote, remote_pages), scratch| {
            transfer((remote, remote_pages), (own, own_pages), scratch);
        },
    )
}

pub(super) fn write_memory(caller: ObjectId, args: [u64; 5]) -> Result<u64, CallError> {
    copy_memory(caller, args, |own, remote, scratch| {
        transfer(own, remote, scratch)
    })
}

type ReadyBuffer<'a, D> = (&'a CheckedBuffer<'a, D>, &'a PagesPresent<'a>);

fn copy_memory<Own: Direction, Remote: Direction>(
    caller: ObjectId,
    args: [u64; 5],
    transfer: impl Fn(ReadyBuffer<'_, Own>, ReadyBuffer<'_, Remote>, &mut [u8]),
) -> Result<u64, CallError> {
    let [receiver, ticket, remote, own, length] = args;
    let receiver = user_handle(receiver)?;
    let access = Access::new(ObjectKind::FaultPort, Rights::READ);

    complete(caller, |round| {
        let port = ports::port_id(round.handles.get(receiver, access)?);
        if length == 0 || own.checked_add(length).is_none() || remote.checked_add(length).is_none()
        {
            return Err(AxiomError::InvalidArgument.into());
        }
        let own = UserBuffer::<Own>::with_limit(own, length, u64::from(MAX_MEMORY_COPY))?;
        let remote = UserBuffer::<Remote>::with_limit(remote, length, u64::from(MAX_MEMORY_COPY))?;
        let own = round.memory.check(round.arena, &own)?;

        let Look::Held { thread, mode } = fault_port::look(round.arena, port, ticket) else {
            return Err(AxiomError::NotFound.into());
        };
        if mode == Mode::Native {
            return Err(AxiomError::Unsupported.into());
        }
        let thread = ports::thread_object(thread);
        let process = process::thread_ref(round.arena, thread)?.process;
        let remote_memory = round.memory.for_process(round.arena, process)?;
        let remote = remote_memory.check(round.arena, &remote).map_err(|error| {
            if error == AxiomError::InvalidArgument {
                AxiomError::AccessDenied
            } else {
                error
            }
        })?;

        let pages = round
            .memory
            .settled()
            .and_then(|()| remote_memory.settled())
            .and_then(|()| Ok((round.memory.ready()?, remote_memory.ready()?)));
        let (own_pages, remote_pages) = match pages {
            Err(stop @ (Stop::AbsentPage(space) | Stop::ChangingRange(space))) => {
                // The round loop registers at the space whose page it needs.
                let other = if space == round.memory.space() {
                    remote_memory.space()
                } else {
                    round.memory.space()
                };
                if other != space {
                    round.wait.register(round.arena, (other, Event::Page));
                }
                round
                    .wait
                    .register(round.arena, (thread, Event::FaultResume));
                return Err(stop);
            }
            result => result?,
        };

        transfer(
            (&own, &own_pages),
            (&remote, &remote_pages),
            &mut round.arena.ticket_copy,
        );
        Ok(0)
    })
}

fn transfer(
    (source, source_pages): ReadyBuffer<'_, Read>,
    (destination, destination_pages): ReadyBuffer<'_, Write>,
    scratch: &mut [u8],
) {
    let bytes = scratch
        .get_mut(..source.len())
        .unwrap_or_else(|| panic!("validated ticket copy exceeds scratch space"));
    // Stage every input byte before a store can change an aliased source page.
    source.read_part(source_pages, (0, bytes));
    destination.write_validated(destination_pages, bytes);
}
