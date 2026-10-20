//! Network-device syscalls (M19; ADR 0022): `net_send`, `net_receive`, and
//! `net_info`. Each validates in the usual order (U6): the handle through
//! the caller's own table (slot, generation, kind `NetDevice`, rights),
//! then lengths, then user memory. Frames pass through a bounded buffer on
//! the ring-0 stack; neither call blocks.

use abi::net::{Info, MAX_FRAME, MIN_FRAME};
use abi::{AxiomError, ObjectKind, Rights, syscall};
use handle_table::Access;
use object_arena::ObjectId;

use super::{check_user_range, user_handle, with_own_handles};
use crate::arch::ring3;
use crate::devices::net::{self, NetError};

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

/// Checks a user range longer than one `check_user_range` allows, in
/// `MAX_WRITE_LEN` pieces.
fn check_range(pointer: u64, length: usize, write: bool) -> Result<(), AxiomError> {
    let mut done = 0;
    while done < length {
        let piece = (length - done).min(syscall::MAX_WRITE_LEN as usize);
        let start = pointer
            .checked_add(done as u64)
            .ok_or(AxiomError::InvalidArgument)?;
        check_user_range(start, piece as u64, write)?;
        done += piece;
    }
    Ok(())
}

/// `net_send(device, pointer, length)`.
pub(crate) fn send(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::WRITE)?;
    let length = usize::try_from(length)
        .ok()
        .filter(|length| (MIN_FRAME..=MAX_FRAME).contains(length))
        .ok_or(AxiomError::InvalidArgument)?;
    check_range(pointer, length, false)?;
    let mut frame = [0u8; MAX_FRAME];
    let frame = frame.get_mut(..length).ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: the range was checked above to lie in the user window and be
    // mapped user-readable in the caller's address space, which stays
    // active and mapped for this syscall (U6, U7).
    unsafe { ring3::copy_from_user(pointer, frame) };
    net::send(frame).map_err(net_error).map(|()| 0)
}

/// `net_receive(device, pointer, length)`.
pub(crate) fn receive(
    caller: ObjectId,
    handle: u64,
    pointer: u64,
    length: u64,
) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::READ)?;
    let length = usize::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_FRAME)
        .ok_or(AxiomError::InvalidArgument)?;
    if length > 0 {
        check_range(pointer, length, true)?;
    }
    let mut frame = [0u8; MAX_FRAME];
    let space = frame.get_mut(..length).ok_or(AxiomError::InvalidArgument)?;
    let Some(count) = net::receive(space).map_err(net_error)? else {
        return Ok(0);
    };
    let bytes = frame.get(..count).ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: `[pointer, pointer + length)` was checked above to be mapped
    // user-writable in this thread's address space (U6, U7), and
    // `count <= length`.
    unsafe { ring3::copy_to_user(pointer, bytes) };
    Ok(count as u64)
}

/// `net_info(device, pointer)`.
pub(crate) fn info(caller: ObjectId, handle: u64, pointer: u64) -> Result<u64, AxiomError> {
    device(caller, handle, Rights::READ)?;
    check_user_range(pointer, Info::SIZE as u64, true)?;
    let mac = net::info().ok_or(AxiomError::NotFound)?.mac;
    let record = Info { mac }.encode();
    // SAFETY: the record's range was checked above to be mapped
    // user-writable in this thread's address space (U6, U7).
    unsafe { ring3::copy_to_user(pointer, &record) };
    Ok(0)
}
