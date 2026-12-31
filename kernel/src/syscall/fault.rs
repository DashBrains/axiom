//! Fault-port calls. The receiver and the caller's buffers are checked again
//! in every round before a report or answer takes effect.

use crate::arch::user::{Registers, check_answer};
use abi::fault::{END_THREAD, FaultAnswer, FaultReport, PASS, RESUME};
use abi::{AxiomError, ObjectKind, Rights};
use fault_port::{Look, Mode};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, Stop, UserBuffer, Write, complete};
use super::{user_handle, with_own_handles};
use crate::objects::fault_port::{self as ports, Port, Target};
use crate::objects::wait::CallError;
use crate::objects::{Object, ProcessHandles, arena_error, drop_reference};
use crate::process;

const PORT_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);

const REGISTERS_SIZE: u64 = Registers::SIZE as u64;

pub(super) fn create(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        if handles.free_slots() == 0 {
            return Err(AxiomError::OutOfMemory);
        }

        let id = arena
            .insert(Object::FaultPort(Port::new(caller)))
            .map_err(arena_error)?;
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
    let diagnostic = with_own_handles(caller, |arena, handles| {
        let target = target(handles, caller, target_value)?;
        let port = if port == 0 {
            None
        } else {
            let access = Access::new(ObjectKind::FaultPort, Rights::WRITE);
            Some(ports::port_id(handles.get(user_handle(port)?, access)?))
        };
        target.bind(arena, port)
    })?;
    if let Some(diagnostic) = diagnostic {
        diagnostic.write();
    }
    Ok(0)
}

/// Checks the pointer and size pair before either buffer is accessed.
fn registers_buffer<D: super::user_memory::Direction>(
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
    let mut diagnostic = None;
    complete(caller, |round| {
        let port = ports::port_id(round.handles.get(receiver, access)?);
        let refused = if core::mem::take(&mut awaited_registers) {
            &mut registers_refused
        } else {
            &mut answer_refused
        };
        *refused = refused.or(round.wait.outcome());

        let source = round.memory.check(round.arena, &source)?;
        round.memory.settle_before_refusal()?;
        if let Some(error) = answer_refused {
            return Err(error.into());
        }
        let mut bytes = [0; FaultAnswer::SIZE];
        let present = round.memory.pages_present().ok_or(Stop::AbsentPage)?;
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
                ports::resume(round.arena, thread, registers.as_ref());
                Ok(())
            }
            (Mode::Native, PASS) => {
                diagnostic = ports::move_outward(round.arena, thread);
                Ok(())
            }
            (Mode::Foreign, END_THREAD) => {
                ports::end_thread(round.arena, thread);
                Ok(())
            }
            _ => Err(AxiomError::Unsupported.into()),
        }
    })?;
    if let Some(diagnostic) = diagnostic {
        diagnostic.write();
    }
    Ok(0)
}

#[inline(never)]
fn read_answer_registers(
    round: &super::user_memory::Round<'_>,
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
    round.memory.settle_before_refusal()?;
    if let Some(error) = refused {
        return Err(error.into());
    }
    let mut bytes = [0; Registers::SIZE];
    let present = round.memory.pages_present().ok_or(Stop::AbsentPage)?;
    source.read_to(&present, &mut bytes)?;
    *registers = Some(Registers::decode(&bytes));
    Ok(())
}
