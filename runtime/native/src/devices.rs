//! The devices that a program can use (ADR 0060). These calls are provisional:
//! a program that uses them runs only on a kernel of the ABI version it was
//! built for.
//!
//! The items follow the calls one by one. A program gets the devices root from
//! whoever started it, and a device from [`device_assign`] or in a message. It uses
//! the device from [`device_start`] on.

use abi::device::{DeviceInfo, DeviceState};
use abi::{AxiomError, syscall as numbers};

use crate::{Deadline, OwnedHandle, address_mut, handle_from, raw, syscall};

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
/// # Errors
///
/// `TimedOut` if the state is still one of those two at the deadline.
pub fn device_wait(device: &OwnedHandle, deadline: Deadline) -> Result<DeviceState, AxiomError> {
    let state = syscall(
        numbers::DEVICE_WAIT,
        [raw(device.as_handle()?), deadline.to_raw(), 0, 0, 0],
    )?;

    DeviceState::from_raw(state).ok_or(AxiomError::InvalidArgument)
}

/// Makes this program the driver of a device that is ready. The handle needs
/// `WRITE`. Only the driver can use the device, until it is stopped, the program
/// ends, or the last handle closes.
///
/// # Errors
///
/// `Busy` while the kernel still resets the device, `AlreadyExists` if it has a
/// driver, and `NotFound` once its use is over or if it is stuck.
pub fn device_start(device: &OwnedHandle) -> Result<(), AxiomError> {
    syscall(
        numbers::DEVICE_START,
        [raw(device.as_handle()?), 0, 0, 0, 0],
    )
    .map(drop)
}

/// Ends the use of the device, whoever drives it. The handle needs `ADMIN`. The
/// kernel resets the device, and [`device_wait`] tells when that is over. If the
/// use is over already, or if the device is stuck, nothing changes.
///
/// # Errors
///
/// Those of the handle.
pub fn device_stop(device: &OwnedHandle) -> Result<(), AxiomError> {
    syscall(numbers::DEVICE_STOP, [raw(device.as_handle()?), 0, 0, 0, 0]).map(drop)
}

/// Reads `width` bytes of the configuration space of function `function`, as the
/// driver of the device. The handle needs `READ`.
///
/// # Errors
///
/// `InvalidArgument` for a width other than 1, 2, or 4, and for an offset that is
/// not a multiple of it or not below `abi::device::CONFIG_SIZE`. `NotFound` if the
/// device is not running or has no such function, and `AccessDenied` if another
/// program is the driver.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the arguments of the call"
)]
pub fn device_config_read(
    device: &OwnedHandle,
    function: u32,
    offset: u32,
    width: u32,
) -> Result<u32, AxiomError> {
    let value = syscall(
        numbers::DEVICE_CONFIG_READ,
        [
            raw(device.as_handle()?),
            function.into(),
            offset.into(),
            width.into(),
            0,
        ],
    )?;

    u32::try_from(value).map_err(|_| AxiomError::InvalidArgument)
}
