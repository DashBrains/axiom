//! Network-device syscalls: `net_send`, `net_receive`, and `net_info`.
//!
//! Each validates in the usual order (U6): the handle through the caller's
//! own table (slot, generation, kind `NetDevice`, rights), then lengths,
//! then user memory. Frames pass through a bounded buffer on the kernel
//! stack. No call waits for the network, only for an absent page of its
//! buffer.

use abi::net::{Info, MAX_FRAME, MIN_FRAME};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, UserBuffer, Write, complete};
use super::{user_handle, with_own_handles};
use crate::devices::net::{self, NetError};
use crate::objects::ProcessHandles;
use crate::objects::wait::CallError;

/// Frame lengths `net_send` accepts, in bytes.
const SEND_LENGTHS: core::ops::RangeInclusive<u64> = MIN_FRAME as u64..=FRAME_LIMIT;

/// The longest frame, in bytes.
const FRAME_LIMIT: u64 = MAX_FRAME as u64;

/// The error a user sees for a network-layer failure.
fn net_error(error: NetError) -> AxiomError {
    match error {
        NetError::NoDevice => AxiomError::NotFound,
        NetError::Setup(_) => AxiomError::Io,
        NetError::Driver(error) => match error {
            virtio_net::Error::BadLength | virtio_net::Error::BufferTooSmall => {
                AxiomError::InvalidArgument
            }
            virtio_net::Error::QueueFull => AxiomError::Busy,
            virtio_net::Error::Setup(_)
            | virtio_net::Error::NoMac
            | virtio_net::Error::Malformed(_)
            | virtio_net::Error::Failed => AxiomError::Io,
        },
    }
}

/// The caller's `handle`, checked to name the network device with `right`.
fn device(caller: ObjectId, handle: u64, right: Rights) -> Result<Handle, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(caller, |_, handles| check_device(handles, handle, right))?;
    Ok(handle)
}

fn check_device(handles: &ProcessHandles, handle: Handle, right: Rights) -> Result<(), AxiomError> {
    handles
        .get(handle, Access::new(ObjectKind::NetDevice, right))
        .map(|_| ())
}

/// `net_send(device, pointer, length)`: the frame goes to the device from
/// kernel memory, with no lock held.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn send(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = device(caller, handle, Rights::WRITE)?;
    if !SEND_LENGTHS.contains(&length) {
        return Err(AxiomError::InvalidArgument.into());
    }
    let source = UserBuffer::<Read>::with_limit(pointer, length, FRAME_LIMIT)?;

    let mut buffer = [0u8; MAX_FRAME];
    complete(caller, |round| {
        check_device(round.handles, handle, Rights::WRITE)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;
        source.read_to(&present, &mut buffer)?;
        Ok(())
    })?;

    let frame = buffer
        .get(..source.len())
        .ok_or(AxiomError::InvalidArgument)?;
    net::send(frame).map_err(net_error)?;
    Ok(0)
}

/// `net_receive(device, pointer, length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn receive(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = device(caller, handle, Rights::READ)?;
    let destination = match length {
        0 => UserBuffer::<Write>::empty(),
        _ => UserBuffer::<Write>::with_limit(pointer, length, FRAME_LIMIT)?,
    };

    complete(caller, |round| {
        check_device(round.handles, handle, Rights::READ)?;
        let destination = round.memory.check(round.arena, &destination)?;
        // The driver gives a frame up only once, so the pages come first.
        let present = round.memory.ready()?;

        let mut frame = [0u8; MAX_FRAME];
        let space = frame
            .get_mut(..destination.len())
            .ok_or(AxiomError::InvalidArgument)?;
        let Some(count) = net::receive(space).map_err(net_error)? else {
            return Ok(0);
        };
        let bytes = frame.get(..count).ok_or(AxiomError::InvalidArgument)?;
        destination.write_from(&present, bytes)?;
        Ok(count as u64)
    })
}

/// `net_info(device, pointer)`.
pub(super) fn info(caller: ObjectId, handle: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = device(caller, handle, Rights::READ)?;
    let destination = UserBuffer::<Write>::new(pointer, Info::SIZE as u64)?;

    complete(caller, |round| {
        check_device(round.handles, handle, Rights::READ)?;
        let destination = round.memory.check(round.arena, &destination)?;
        let mac = net::info().ok_or(AxiomError::NotFound)?.mac;
        let present = round.memory.ready()?;

        destination.write_from(&present, &Info { mac }.encode())?;
        Ok(0)
    })
}
