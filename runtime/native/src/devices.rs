//! The devices that a program can use (ADR 0060). These calls are provisional:
//! a program that uses them runs only on a kernel of the ABI version it was
//! built for.
//!
//! The items follow the calls one by one. A program gets the devices root from
//! whoever started it, and a device from [`device_assign`] or in a message. It uses
//! the device from [`device_start`] on.

use abi::device::{DeviceInfo, DeviceState};
use abi::{AxiomError, Rights, syscall as numbers};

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
/// `Unsupported` if the kernel cannot give it out, for example because one of its
/// memory BARs has no address of its own, and `OutOfMemory` without room for the
/// device or its handle.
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
/// ends, or the last handle closes. The device can use memory from now on, so a wrong
/// address in it can hit any memory of the machine, unless its information has
/// `abi::device::FLAG_ISOLATED`.
///
/// # Errors
///
/// `Busy` while the kernel still resets the device, `AlreadyExists` if it has a
/// driver, `NotFound` once its use is over or if it is stuck, and `Unavailable` if
/// the device does not take what the kernel writes.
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

/// Makes a memory object of `length` bytes at `offset` of BAR `bar`, for the driver
/// of the device. The handle needs `WRITE`. `bar` is the function times 256 plus the
/// number of the BAR, and `rights` is `READ`, `WRITE`, or both.
///
/// The program maps the object with
/// [`AddressSpace::map`](crate::memory::AddressSpace::map), and uses it only with
/// volatile accesses. A mapping ends when the device is stopped, and an access after
/// that is a page fault. Its range stays reserved then, and the kernel chooses no
/// address in it. It keeps its place among the ranges of the address space, of which
/// there are 256, until [`unmap`](crate::memory::AddressSpace::unmap) frees it.
///
/// # Errors
///
/// `InvalidArgument` for a range that is not whole pages of the BAR or for other
/// rights. `NotFound` if the device is not running or has no such memory BAR.
/// `AccessDenied` if another program is the driver, and for pages that hold the
/// interrupt table of the device. `Unsupported` for pages that the kernel cannot give
/// out, and `OutOfMemory` without room for the object or its handle.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the arguments of the call"
)]
pub fn device_memory(
    device: &OwnedHandle,
    bar: u32,
    offset: u64,
    length: u64,
    rights: Rights,
) -> Result<OwnedHandle, AxiomError> {
    syscall(
        numbers::DEVICE_MEMORY,
        [
            raw(device.as_handle()?),
            bar.into(),
            offset,
            length,
            rights.bits().into(),
        ],
    )
    .and_then(handle_from)
    .map(OwnedHandle::adopt)
}

/// Makes one interrupt of the device, for its driver. The handle of the device needs
/// `WRITE`. `index` is the function times 65,536 plus the entry of its MSI-X table, and
/// the program tells the device which entry to use for what. Closing the interrupt turns
/// the entry off, and it can be made again.
///
/// # Errors
///
/// `NotFound` if the device is not running or has no such entry, `AccessDenied` if
/// another program is the driver, and `AlreadyExists` if the entry has an interrupt.
/// `OutOfMemory` without room for the interrupt or its handle, and for more than
/// `abi::device::MAX_INTERRUPTS` entries. `Unavailable` if the device does not take what
/// the kernel writes.
pub fn interrupt_create(device: &OwnedHandle, index: u32) -> Result<OwnedHandle, AxiomError> {
    syscall(
        numbers::INTERRUPT_CREATE,
        [raw(device.as_handle()?), index.into(), 0, 0, 0],
    )
    .and_then(handle_from)
    .map(OwnedHandle::adopt)
}

/// Acknowledges the first `seen` deliveries of the interrupt, blocks until there are
/// more, and returns their number. A driver begins with 0 and gives each result to the
/// next call, after it has handled everything that its device has finished:
///
/// - No delivery is lost. One that comes in between ends the next call at once.
/// - One delivery can stand for several events, and one can come without an event. So the
///   driver looks at the device each time.
/// - The kernel stops the interrupt at the second delivery that is not acknowledged. The
///   call that acknowledges all of them lets it go on, also one with
///   [`Deadline::PASSED`], which does not wait.
///
/// # Errors
///
/// `TimedOut` if nothing new has come at the deadline. The deliveries are acknowledged
/// then. `NotFound` once the device is not running, `InvalidArgument` if `seen` is above
/// the count, and `Busy` if another thread waits for the interrupt. While the interrupt has
/// an entry in a [`WaitSet`](crate::WaitSet), every deadline but [`Deadline::PASSED`] is
/// `Busy` too.
pub fn interrupt_wait(
    interrupt: &OwnedHandle,
    seen: u64,
    deadline: Deadline,
) -> Result<u64, AxiomError> {
    syscall(
        numbers::INTERRUPT_WAIT,
        [raw(interrupt.as_handle()?), seen, deadline.to_raw(), 0, 0],
    )
}
