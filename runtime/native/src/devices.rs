//! The devices that a program can use (ADR 0060). These calls are provisional:
//! a program that uses them runs only on a kernel of the ABI version it was
//! built for.
//!
//! The items follow the calls one by one. A program gets the devices root from
//! whoever started it, and a device from [`device_assign`] or in a message. It uses
//! the device from [`device_start`] on.

use abi::device::{DeviceInfo, DeviceState, PinRequest};
use abi::user::PAGE_SIZE;
use abi::{AxiomError, Rights, syscall as numbers};

use crate::{Deadline, OwnedHandle, address, address_mut, handle_from, raw, syscall};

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

/// Opens I/O BAR `bar` and returns its first port. Only the driver can open it
/// and the handle needs `WRITE`. The process can access the range directly
/// until the device stops.
///
/// # Errors
///
/// `NotFound` if the device is not running or has no such I/O BAR,
/// `AccessDenied` for another process, `Unsupported` if the BAR cannot be given
/// out, `AlreadyExists` if open, and `OutOfMemory` at the range limit.
pub fn device_ports(device: &OwnedHandle, bar: u32) -> Result<u16, AxiomError> {
    let first = syscall(
        numbers::DEVICE_PORTS,
        [raw(device.as_handle()?), bar.into(), 0, 0, 0],
    )?;

    u16::try_from(first).map_err(|_| AxiomError::InvalidArgument)
}

/// Lets the device use whole pages of the anonymous object `memory`, from `offset` on, one
/// for each element of `addresses`. The program must be the driver, and the handle of the
/// device needs `WRITE`. `access` says what the device does with the pages. With
/// `abi::device::PIN_DEVICE_READS` the handle of the memory needs `READ`, and with
/// `abi::device::PIN_DEVICE_WRITES` it needs `WRITE`.
///
/// Each element gets what the program tells the device about its page: the address of the
/// first byte, as the device sees it. The program adds only an offset within the page. A
/// device that cannot take 64 address bits needs a look at each address.
///
/// - The pages stay pinned until the kernel has reset the device, also if the program
///   unmaps them, closes the object, or ends. There is no call that releases a pin alone, so
///   a driver pins its buffers once and uses them again.
/// - A device has room for 32 pins and 4,096 pages now. Later versions can have other limits.
/// - Without `abi::device::FLAG_ISOLATED` nothing stops the device at any other address.
///
/// # Errors
///
/// `InvalidArgument` for no page or more than 512, for an offset that is not a multiple of
/// the page size, for another `access`, and for a range that leaves the object. `NotFound` if
/// the device is not running, `AccessDenied` also if another program is the driver,
/// `Unsupported` for memory of another kind, such as the registers of a device, and
/// `OutOfMemory` at a limit of the device. Nothing is pinned then.
pub fn device_pin(
    device: &OwnedHandle,
    (memory, offset, access): (&OwnedHandle, u64, u32),
    addresses: &mut [u64],
) -> Result<(), AxiomError> {
    let request = PinRequest {
        memory: raw(memory.as_handle()?),
        offset,
        length: (addresses.len() as u64).saturating_mul(PAGE_SIZE),
        addresses: address_mut(addresses),
        access,
        flags: 0,
    };

    syscall(
        numbers::DEVICE_PIN,
        [
            raw(device.as_handle()?),
            address(&request.encode()),
            0,
            0,
            0,
        ],
    )
    .map(drop)
}

/// Makes one interrupt of the device, for its driver. The handle of the device needs
/// `WRITE`. `index` is the function times 65,536 plus the entry of its MSI-X table, and
/// the program tells the device which entry to use for what. Closing the interrupt turns
/// the entry off, and it can be made again. For a serial input grant with `READ`,
/// [`abi::device::SERIAL_INTERRUPT`] takes input from the kernel until the interrupt
/// is closed.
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
/// - The kernel masks an MSI-X interrupt at the second delivery that is not acknowledged. The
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

/// Performs a read from a mediated port set. For serial input use
/// [`abi::device::SERIAL_READ`]. A zero value means no byte is ready.
///
/// # Errors
///
/// `AccessDenied` without `READ` or if the caller does not own the interrupt.
/// `NotFound` for an unknown row.
pub fn port_read(ports: &OwnedHandle, row: u32) -> Result<u32, AxiomError> {
    let value = syscall(
        numbers::PORT_READ,
        [raw(ports.as_handle()?), row.into(), 0, 0, 0],
    )?;

    u32::try_from(value).map_err(|_| AxiomError::InvalidArgument)
}
