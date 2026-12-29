//! Network-device syscalls: `net_send`, `net_receive`, and `net_info`.
//!
//! Each validates in the usual order (U6): the handle through the caller's
//! own table (slot, generation, kind `NetDevice`, rights), then lengths,
//! then user memory. Frames pass through a bounded buffer on the kernel
//! stack; neither call blocks.

use abi::net::{Info, MAX_FRAME, MIN_FRAME};
use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, UserSlice, Write};
use super::{user_handle, with_own_handles};
use crate::devices::net::{self, NetError};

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

/// Checks the caller's `handle` names the network device with `right`.
fn device(caller: ObjectId, handle: u64, right: Rights) -> Result<(), AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(caller, |_, handles| {
        handles
            .get(handle, Access::new(ObjectKind::NetDevice, right))
            .map(|_| ())
    })
}

/// `net_send(device, pointer, length)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn send(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::WRITE)?;
    if !SEND_LENGTHS.contains(&length) {
        return Err(AxiomError::InvalidArgument);
    }
    let source = UserSlice::<Read>::with_limit(pointer, length, FRAME_LIMIT)?;

    let mut buffer = [0u8; MAX_FRAME];
    let frame = source.read_to(&mut buffer)?;
    net::send(frame).map_err(net_error).map(|()| 0)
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
) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::READ)?;
    if length > FRAME_LIMIT {
        return Err(AxiomError::InvalidArgument);
    }
    let destination = match length {
        0 => UserSlice::<Write>::empty(),
        _ => UserSlice::<Write>::with_limit(pointer, length, FRAME_LIMIT)?,
    };

    let mut frame = [0u8; MAX_FRAME];
    let space = frame
        .get_mut(..destination.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let Some(count) = net::receive(space).map_err(net_error)? else {
        return Ok(0);
    };

    let bytes = frame.get(..count).ok_or(AxiomError::InvalidArgument)?;
    destination.write_from(bytes)?;
    Ok(count as u64)
}

/// `net_info(device, pointer)`.
pub(super) fn info(caller: ObjectId, handle: u64, pointer: u64) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::READ)?;
    let destination = UserSlice::<Write>::new(pointer, Info::SIZE as u64)?;

    let mac = net::info().ok_or(AxiomError::NotFound)?.mac;
    let record = Info { mac }.encode();
    destination.write_from(&record)?;
    Ok(0)
}
