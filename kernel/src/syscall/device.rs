//! The calls for devices (ADR 0060). They are provisional, so only a program
//! built for this ABI version reaches them.

use abi::clock::tick_of_deadline;
use abi::device::DeviceInfo;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use mapping_table::Span;
use object_arena::ObjectId;

use super::user_memory::{Stop, UserBuffer, Write, complete, complete_before};
use super::{user_handle, with_own_handles};
use crate::console::println;
use crate::devices::{self, registry};
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::{ObjectArena, ProcessHandles, arena_error, device};
use crate::scheduler::{Block, clock};

/// `device_info(root or device, index, pointer)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn info(
    caller: ObjectId,
    source: u64,
    index: u64,
    pointer: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(source)?;
    with_own_handles(caller, |_, handles| described(handles, handle))?;
    let index = u32::try_from(index).map_err(|_| AxiomError::InvalidArgument)?;
    let destination = UserBuffer::<Write>::new(pointer, DeviceInfo::SIZE as u64)?;

    complete(caller, |round| {
        let id = described(round.handles, handle)?;
        let destination = round.memory.check(round.arena, &destination)?;
        let info = describe(round.arena, id, index)?;
        let present = round.memory.ready()?;

        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}

/// The devices root or the device behind `handle`, which needs `READ`.
fn described(handles: &ProcessHandles, handle: Handle) -> Result<ObjectId, AxiomError> {
    let (kind, _, _) = handles.resolve(handle)?;
    if kind != ObjectKind::DevicesRoot && kind != ObjectKind::Device {
        return Err(AxiomError::WrongKind);
    }
    handles.get(handle, Access::new(kind, Rights::READ))
}

/// The record for the root or the device `id`, which [`described`] has found.
fn describe(arena: &ObjectArena, id: ObjectId, index: u32) -> Result<DeviceInfo, AxiomError> {
    let object = arena.get(id).map_err(arena_error)?;
    let info = match object.as_device() {
        // A device is one function until the kernel can assign several.
        Ok(device) if index == 0 => registry::describe_object(device.address, id),
        Ok(_) => None,
        Err(_) => registry::describe(index),
    };
    info.ok_or(AxiomError::NotFound)
}

/// `device_assign(root, number)`.
pub(super) fn assign(caller: ObjectId, root: u64, number: u64) -> Result<u64, AxiomError> {
    let root = user_handle(root)?;
    let (address, handle) = with_own_handles(caller, |arena, handles| {
        handles.get(root, Access::new(ObjectKind::DevicesRoot, Rights::ADMIN))?;
        let address = devices::address_of(number).ok_or(AxiomError::NotFound)?;
        Ok((address, device::assign(arena, handles, address)?))
    })?;

    let pci::Address {
        bus,
        device,
        function,
    } = address;
    println!("devices: PCI {bus:02x}:{device:02x}.{function} is assigned and trusted");
    Ok(u64::from(handle.to_raw()))
}

/// `device_start(device)`. The caller's process is the driver from now on.
pub(super) fn start(caller: ObjectId, device: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    #[cfg(feature = "device-hooks")]
    devices::reset::hooks::before_start();

    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Device, Rights::WRITE))?;
        device::start(arena, id, caller)
    })?;
    Ok(0)
}

/// `device_stop(device)`. Any process with the right can stop it.
pub(super) fn stop(caller: ObjectId, device: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Device, Rights::ADMIN))?;
        device::stop(arena, id)
    })?;
    Ok(0)
}

/// `device_config_read(device, function, offset, width)`.
pub(super) fn config_read(
    caller: ObjectId,
    [device, function, offset, width]: [u64; 4],
) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Device, Rights::READ))?;
        let [function, offset, width] = narrow([function, offset, width])?;
        let field = pci::ConfigField::new(offset, width).ok_or(AxiomError::InvalidArgument)?;

        let value = device::read_config(arena, (id, caller), (function, field))?;
        Ok(value.into())
    })
}

/// `device_memory(device, bar, offset, length, rights)`. The handle has only the
/// rights that the caller asks for, so it stays in the process.
pub(super) fn memory(
    caller: ObjectId,
    [device, bar, offset, length, rights]: [u64; 5],
) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Device, Rights::WRITE))?;
        let [bar, rights] = narrow([bar, rights])?;
        Span::new(offset, length).ok_or(AxiomError::InvalidArgument)?;
        let rights = u16::try_from(rights)
            .ok()
            .and_then(Rights::from_bits)
            .filter(|&rights| rights != Rights::NONE && REGISTER_RIGHTS.contains(rights))
            .ok_or(AxiomError::InvalidArgument)?;

        let pages = (bar, offset, length);
        let object = device::map_registers((arena, handles), (id, caller), (pages, rights))?;
        Ok(u64::from(object.to_raw()))
    })
}

/// What a driver can do with registers.
const REGISTER_RIGHTS: Rights = Rights::READ.union(Rights::WRITE);

/// Arguments that are 32 bits wide.
fn narrow<const N: usize>(values: [u64; N]) -> Result<[u32; N], AxiomError> {
    let mut narrowed = [0; N];
    for (value, narrow) in values.into_iter().zip(&mut narrowed) {
        *narrow = u32::try_from(value).map_err(|_| AxiomError::InvalidArgument)?;
    }
    Ok(narrowed)
}

/// `device_wait(device, deadline)`. Several threads can wait, and each gets the
/// state. A state that ends the wait is reported even if the deadline has
/// passed.
pub(super) fn wait(caller: ObjectId, device: u64, deadline: u64) -> Result<u64, CallError> {
    let handle = user_handle(device)?;
    let deadline = tick_of_deadline(deadline);

    complete_before(caller, deadline, |round| {
        let id = round
            .handles
            .get(handle, Access::new(ObjectKind::Device, Rights::READ))?;
        if device::is_settled(round.arena, id)? {
            return Ok(device::state(round.arena, id)? as u64);
        }

        if deadline != NEVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }
        round.wait.register(round.arena, (id, Event::Device));
        Err(Stop::Event(Block::Device { deadline }))
    })
}

/// `interrupt_create(device, index)`. The handle can only wait, and stays in the process.
pub(super) fn create_interrupt(
    caller: ObjectId,
    device: u64,
    index: u64,
) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, Access::new(ObjectKind::Device, Rights::WRITE))?;
        let [index] = narrow([index])?;
        let interrupt = device::create_interrupt((arena, handles), (id, caller), index)?;
        Ok(u64::from(interrupt.to_raw()))
    })
}

/// `interrupt_wait(interrupt, seen, deadline)`: acknowledges `seen` messages and returns the
/// number of messages once it is higher. That number is reported even if the deadline has
/// passed. Every round acknowledges, which changes nothing after the first one. With the
/// deadline 0 the call only acknowledges, also beside an entry of a wait set.
pub(super) fn wait_for_interrupt(
    caller: ObjectId,
    [interrupt, seen, deadline]: [u64; 3],
) -> Result<u64, CallError> {
    let handle = user_handle(interrupt)?;
    let waits = deadline != 0;
    let deadline = tick_of_deadline(deadline);

    complete(caller, |round| {
        let id = round
            .handles
            .get(handle, Access::new(ObjectKind::Interrupt, Rights::READ))?;
        let (deliveries, source) = device::acknowledge(round.arena, id, (seen, waits))?;
        if deliveries > seen {
            return Ok(deliveries);
        }

        if deadline != NEVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }
        round.wait.register(round.arena, (id, Event::Interrupt));
        Err(Stop::Event(Block::Interrupt {
            source,
            seen,
            deadline,
        }))
    })
}
