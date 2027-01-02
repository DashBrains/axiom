//! The calls for devices (ADR 0060). They are provisional, so only a program
//! built for this ABI version reaches them.

use abi::clock::tick_of_deadline;
use abi::device::{DeviceInfo, MAX_PIN_LENGTH, PIN_DEVICE_READS, PIN_DEVICE_WRITES, PinRequest};
use abi::{AxiomError, Handle, ObjectKind, Rights, user};
use handle_table::Access;
use mapping_table::Span;
use object_arena::ObjectId;

use super::user_memory::{
    CheckedBuffer, PagesPresent, Read, Record, Stop, UserBuffer, Write, complete, complete_before,
    copy_in,
};
use super::{user_handle, with_handle_effect, with_own_handles};
use crate::console::println;
use crate::devices::{self, registry};
use crate::memory::frame::Frame;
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
    let ports = with_handle_effect(
        caller,
        |_, state| {
            state
                .handles
                .get(handle, Access::new(ObjectKind::Device, Rights::ADMIN))
        },
        device::stop,
    )?;
    if let Some(ports) = ports {
        ports.complete();
    }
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

/// `device_ports(device, bar)`.
pub(super) fn ports(caller: ObjectId, device: u64, bar: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    let (first, root) = with_handle_effect(
        caller,
        |_, state| {
            let id = state
                .handles
                .get(handle, Access::new(ObjectKind::Device, Rights::WRITE))?;
            let [bar] = narrow([bar])?;
            Ok((id, bar))
        },
        |arena, (id, bar)| device::open_ports(arena, (id, caller), bar),
    )?;
    crate::arch::paging::confirm(root);
    Ok(u64::from(first))
}

/// `device_pin(device, request)`. The addresses are written after everything that can fail,
/// so a program that gets an error has pinned nothing.
pub(super) fn pin(caller: ObjectId, device: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(device)?;
    let driver = Access::new(ObjectKind::Device, Rights::WRITE);
    let source = UserBuffer::<Read>::new(pointer, PinRequest::SIZE as u64)?;

    let mut bytes = [0u8; PinRequest::SIZE];
    let record = Record {
        source,
        destination: &mut bytes,
        deadline: NEVER,
    };
    copy_in(caller, record, |handles| {
        handles.get(handle, driver).map(|_| ())
    })?;
    let Pinning {
        memory,
        span,
        rights,
        addresses,
    } = Pinning::new(&PinRequest::decode(&bytes))?;

    complete(caller, |round| {
        let id = round.handles.get(handle, driver)?;
        let addresses = round.memory.check(round.arena, &addresses)?;
        let memory = round.handles.get(
            user_handle(memory)?,
            Access::new(ObjectKind::MemoryRegion, rights),
        )?;
        device::check_pin(round.arena, (id, caller), (memory, span))?;
        let present = round.memory.ready()?;

        let frames = device::pin(round.arena, (id, caller), (memory, span))?;
        write_addresses(&present, &addresses, frames);
        Ok(0)
    })
}

/// The values of a `PinRequest`, checked.
struct Pinning {
    /// A handle, which a round looks up.
    memory: u64,
    span: Span,
    /// What the handle needs.
    rights: Rights,
    addresses: UserBuffer<Write>,
}

impl Pinning {
    fn new(request: &PinRequest) -> Result<Self, AxiomError> {
        let PinRequest {
            memory,
            offset,
            length,
            addresses,
            access,
            flags,
        } = *request;
        let span = Span::new(offset, length)
            .filter(|span| span.length() <= MAX_PIN_LENGTH)
            .ok_or(AxiomError::InvalidArgument)?;
        let rights = match access {
            PIN_DEVICE_READS => Rights::READ,
            PIN_DEVICE_WRITES => Rights::WRITE,
            BOTH_WAYS => Rights::READ | Rights::WRITE,
            _ => return Err(AxiomError::InvalidArgument),
        };
        if flags != 0 {
            return Err(AxiomError::InvalidArgument);
        }

        let addresses =
            UserBuffer::with_limit(addresses, span.length() / PAGE_PER_BYTE, MAX_ADDRESS_BYTES)?;
        Ok(Self {
            memory,
            span,
            rights,
            addresses,
        })
    }
}

const BOTH_WAYS: u32 = PIN_DEVICE_READS | PIN_DEVICE_WRITES;
/// Bytes of a page for each byte of its address.
const PAGE_PER_BYTE: u64 = user::PAGE_SIZE / size_of::<u64>() as u64;
const MAX_ADDRESS_BYTES: u64 = MAX_PIN_LENGTH / PAGE_PER_BYTE;

/// Writes the address of each frame as the device sees it, which is the physical one
/// without an IOMMU.
fn write_addresses(
    present: &PagesPresent<'_>,
    destination: &CheckedBuffer<'_, Write>,
    frames: &[Frame],
) {
    /// Addresses that lie on the kernel stack at once.
    const GROUP: usize = 32;
    const ADDRESS: usize = size_of::<u64>();

    let mut written = 0;
    for group in frames.chunks(GROUP) {
        let mut bytes = [0u8; GROUP * ADDRESS];
        for (slot, frame) in bytes.as_chunks_mut::<ADDRESS>().0.iter_mut().zip(group) {
            *slot = frame.start_address().to_le_bytes();
        }
        let (bytes, _) = bytes.split_at(group.len() * ADDRESS);
        destination.write_part(present, (written, bytes));
        written += bytes.len();
    }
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

/// `interrupt_create(device or mediated ports, index)`. The handle can only wait, and stays in the process.
pub(super) fn create_interrupt(
    caller: ObjectId,
    device: u64,
    index: u64,
) -> Result<u64, AxiomError> {
    let handle = user_handle(device)?;
    with_own_handles(caller, |arena, handles| {
        let (kind, _, _) = handles.resolve(handle)?;
        let right = if kind == ObjectKind::Device {
            Rights::WRITE
        } else if kind == ObjectKind::MediatedPorts {
            Rights::READ
        } else {
            return Err(AxiomError::WrongKind);
        };
        let id = handles.get(handle, Access::new(kind, right))?;
        let [index] = narrow([index])?;
        let interrupt = if kind == ObjectKind::Device {
            device::create_interrupt((arena, handles), (id, caller), index)?
        } else {
            device::create_serial_interrupt((arena, handles), caller, index)?
        };
        Ok(u64::from(interrupt.to_raw()))
    })
}

/// `port_read(mediated ports, row)`.
pub(super) fn read_port(caller: ObjectId, ports: u64, row: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(ports)?;
    with_own_handles(caller, |arena, handles| {
        handles.get(handle, Access::new(ObjectKind::MediatedPorts, Rights::READ))?;
        let [row] = narrow([row])?;
        device::read_port(arena, caller, row).map(u64::from)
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
