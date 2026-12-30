//! The devices that a program can use (ADR 0060). These calls are provisional:
//! a program that uses them runs only on a kernel of the ABI version it was
//! built for.
//!
//! The items follow the calls one by one. A program gets the devices root from
//! whoever started it, and a device from [`device_assign`] or in a message.

use abi::device::{DeviceInfo, DeviceState};
use abi::{AxiomError, syscall as numbers};

use crate::{OwnedHandle, address_mut, handle_from, raw, syscall};

/// What is known of function `index`, of the whole machine for the devices root
/// and of the device otherwise. The handle needs `READ`.
///
/// # Errors
///
/// `NotFound` for an index past the last function.
pub fn device_info(source: &OwnedHandle, index: u32) -> Result<DeviceInfo, AxiomError> {
    let mut record = [0u8; DeviceInfo::SIZE];
    syscall(
        numbers::DEVICE_INFO,
        [
            raw(source.as_handle()?),
            u64::from(index),
            address_mut(&mut record),
            0,
            0,
        ],
    )?;

    Ok(DeviceInfo::decode(&record))
}

/// Takes the device with this number (`DeviceInfo::number`), for one use. The
/// kernel resets it, and [`device_wait`] tells when that is over. The root needs
/// `ADMIN`.
///
/// Whoever drives a device can reach all memory, unless its information has
/// `abi::device::FLAG_ISOLATED`.
///
/// # Errors
///
/// `NotFound` if there is no such function, `Busy` if it has an owner,
/// `Unsupported` if the kernel cannot give it out, and `OutOfMemory` without
/// room for the device or its handle.
pub fn device_assign(root: &OwnedHandle, number: u64) -> Result<OwnedHandle, AxiomError> {
    syscall(
        numbers::DEVICE_ASSIGN,
        [raw(root.as_handle()?), number, 0, 0, 0],
    )
    .and_then(handle_from)
    .map(OwnedHandle::adopt)
}

/// Blocks while the device is preparing or stopping, and returns its state. The
/// handle needs `READ`.
///
/// The timeout is in ticks, with 0 to ask once and `abi::channel::FOREVER` to
/// wait without a deadline.
///
/// # Errors
///
/// `TimedOut` if the state is still one of those two at the deadline.
pub fn device_wait(device: &OwnedHandle, timeout: u64) -> Result<DeviceState, AxiomError> {
    let state = syscall(
        numbers::DEVICE_WAIT,
        [raw(device.as_handle()?), timeout, 0, 0, 0],
    )?;

    DeviceState::from_raw(state).ok_or(AxiomError::InvalidArgument)
}
