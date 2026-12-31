//! Device objects: one assigned device, for one use (ADR 0060).
//!
//! The registry entry of the function has the state of the device. An object
//! has only the address of that entry and the threads that wait. So an object
//! whose use is over reads as ended, also when a later object has the same
//! function.
//!
//! - **Assignment** makes the object and gives it the function in one hold.
//! - **Use:** [`start`] makes a process the driver. Only this process can use the
//!   device until it ends.
//! - **Registers:** [`map_registers`] makes a memory object of them for the driver.
//! - **Teardown:** [`stop`], the last handle, and the end of the driver each take
//!   the device away in one hold. Then the driver loses the registers ([`withdraw`]).
//!   The device is reset after that, and free or stuck then.
//! - **Reset:** the kernel thread does one short step for each device in a turn,
//!   after the ends of processes. A step takes only the registry's lock.
//! - **The last handle:** nothing long runs in its `close`. If a reset runs then
//!   or begins with it, the last reference moves to the registry entry. In every
//!   other state it is dropped at once, so the release list of a message never
//!   waits for a device.
//!
//! Every change of the state has its one function here, in one hold of
//! `OBJECTS`: [`assign`], [`start`], [`stop`], [`drop_last_handle`],
//! [`stop_one_of`], [`withdraw`], and [`settle`].

use abi::conditions::Conditions;
use abi::device::{DeviceState, RIGHTS};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;
use pci::PageRefusal;

use super::address_space::{self, WithdrawalStep};
use super::memory_object::{Backing, MemoryObject, Registers};
use super::{
    Object, ObjectArena, ProcessHandles, arena_error, conditions, drop_reference, with_objects,
};
use crate::console::println;
use crate::devices::registry::{
    self, AssignError, OwnerError, Refusal, RegistersError, Settled, StartError, UseError,
};
#[cfg(feature = "device-hooks")]
use crate::devices::reset::hooks;
use crate::process;
use crate::scheduler::{self, ThreadSet};

pub(crate) struct Device {
    pub address: pci::Address,
    /// Threads that wait for the end of the reset.
    pub waiters: ThreadSet,
}

/// Assigns the function at `address` to a new device object, and returns a
/// handle to it with every right. The kernel thread resets it from now on.
///
/// # Errors
///
/// `NotFound` if there is no such function, `Busy` if it has an owner,
/// `Unsupported` if it cannot be given out, and `OutOfMemory` without room for
/// the object or its handle.
pub(crate) fn assign(
    arena: &mut ObjectArena,
    handles: &mut ProcessHandles,
    address: pci::Address,
) -> Result<Handle, AxiomError> {
    let mut assigned = None;
    registry::assign(address, || {
        let (object, handle) = make(arena, handles, address)?;
        assigned = Some(handle);
        Ok(object)
    })
    .map_err(assign_error)?;
    scheduler::work_for_kernel_thread();

    assigned.ok_or(AxiomError::OutOfMemory)
}

fn make(
    arena: &mut ObjectArena,
    handles: &mut ProcessHandles,
    address: pci::Address,
) -> Result<(ObjectId, Handle), AxiomError> {
    let device = Device {
        address,
        waiters: ThreadSet::default(),
    };
    let id = arena.insert(Object::Device(device)).map_err(arena_error)?;
    let handle = handles
        .insert(Access::new(ObjectKind::Device, RIGHTS), id)
        .inspect_err(|_| drop_reference(arena, id))?;
    Ok((id, handle))
}

const fn assign_error(error: AssignError) -> AxiomError {
    match error {
        AssignError::Refused(Refusal::Owner(OwnerError::Unknown)) => AxiomError::NotFound,
        AssignError::Refused(Refusal::Owner(OwnerError::Busy | OwnerError::NotClaimed)) => {
            AxiomError::Busy
        }
        AssignError::Refused(Refusal::Check(_)) => AxiomError::Unsupported,
        AssignError::NoObject(error) => error,
    }
}

/// The state of the device `id`.
///
/// # Errors
///
/// `WrongKind` for any other object.
pub(crate) fn state(arena: &ObjectArena, id: ObjectId) -> Result<DeviceState, AxiomError> {
    let device = arena.get(id).map_err(arena_error)?.as_device()?;
    Ok(registry::state(device.address, id))
}

/// Makes the process `driver`, a thread of which makes the call, the driver of
/// the device `id`.
///
/// # Errors
///
/// `WrongKind` for any other object, `Busy` if the device is not ready yet,
/// `AlreadyExists` if it has a driver, `NotFound` if its use is over or it is
/// stuck, and `Unavailable` if it does not let the kernel turn it on.
pub(crate) fn start(arena: &ObjectArena, id: ObjectId, driver: ObjectId) -> Result<(), AxiomError> {
    let device = arena.get(id).map_err(arena_error)?.as_device()?;
    registry::start((device.address, id), driver).map_err(|error| match error {
        StartError::Refused => AxiomError::Unavailable,
        StartError::State(DeviceState::Preparing) => AxiomError::Busy,
        StartError::State(DeviceState::Running) => AxiomError::AlreadyExists,
        StartError::State(
            DeviceState::Free
            | DeviceState::Kernel
            | DeviceState::Ready
            | DeviceState::Stopping
            | DeviceState::Ended
            | DeviceState::Stuck,
        ) => AxiomError::NotFound,
    })
}

/// Begins the end of the device `id`, if its use is not over. Nobody can use it
/// from now on, and the kernel thread resets it. One that is ready ends at once.
///
/// # Errors
///
/// `WrongKind` for any other object.
pub(crate) fn stop(arena: &ObjectArena, id: ObjectId) -> Result<(), AxiomError> {
    let device = arena.get(id).map_err(arena_error)?.as_device()?;
    registry::stop(device.address, id);
    // One look too many if no reset begins.
    scheduler::work_for_kernel_thread();
    Ok(())
}

/// Does the same for one of the devices that the process `driver` uses. Its last
/// thread has stopped, so it cannot start another one. Returns whether there was
/// one. The reaper calls it, so the kernel thread is running already.
pub(super) fn stop_one_of(driver: ObjectId) -> bool {
    registry::stop_one_of(driver)
}

/// Reads one field of configuration space for `caller`, the driver of the device
/// `id`.
///
/// # Errors
///
/// `WrongKind` for any other object, `NotFound` if the device has no driver or no
/// function `function`, and `AccessDenied` for any other process.
pub(crate) fn read_config(
    arena: &ObjectArena,
    (id, caller): (ObjectId, ObjectId),
    (function, field): (u32, pci::ConfigField),
) -> Result<u32, AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    registry::with_running((address, id), caller, |config| {
        // A device is one function until the kernel can assign several.
        (function == 0).then(|| field.read(config, address))
    })
    .map_err(use_error)?
    .ok_or(AxiomError::NotFound)
}

const fn use_error(error: UseError) -> AxiomError {
    match error {
        UseError::NotRunning => AxiomError::NotFound,
        UseError::NotDriver => AxiomError::AccessDenied,
    }
}

/// Makes a memory object of whole pages of a BAR for `caller`, the driver of the
/// device `id`, and returns a handle to it with `rights`. The pages are `length`
/// bytes from `offset` on, both multiples of the page size.
///
/// # Errors
///
/// `WrongKind` for any other object, `NotFound` if the device is not running or has
/// no such BAR, `AccessDenied` for any other process and for the page of the MSI-X
/// table, `InvalidArgument` for a range that leaves the BAR, `Unsupported` for pages
/// that cannot be given out, and `OutOfMemory` without room for the object or its
/// handle.
pub(crate) fn map_registers(
    (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
    (id, caller): (ObjectId, ObjectId),
    (pages, rights): ((u32, u64, u64), Rights),
) -> Result<Handle, AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let pages = registry::registers((address, id), caller, pages).map_err(registers_error)?;
    let registers = Registers {
        device: id,
        address,
        space: process::address_space_id(arena, caller)?,
        start: pages.start,
        length: pages.end - pages.start,
    };

    let memory = MemoryObject::new(Backing::Registers(registers));
    let object = arena.insert(Object::Memory(memory)).map_err(arena_error)?;
    handles
        .insert(Access::new(ObjectKind::MemoryRegion, rights), object)
        .inspect_err(|_| drop_reference(arena, object))
}

const fn registers_error(error: RegistersError) -> AxiomError {
    match error {
        RegistersError::Use(error) => use_error(error),
        RegistersError::Refused(PageRefusal::NoBar) => AxiomError::NotFound,
        RegistersError::Refused(PageRefusal::Range) => AxiomError::InvalidArgument,
        RegistersError::Refused(PageRefusal::MessageTable) => AxiomError::AccessDenied,
        RegistersError::Refused(
            PageRefusal::NoAddress
            | PageRefusal::UnknownPlatform
            | PageRefusal::OtherFunction
            | PageRefusal::Reserved,
        ) => AxiomError::Unsupported,
    }
}

/// Whether no reset of the device `id` is running, so that `device_wait` returns.
///
/// # Errors
///
/// `WrongKind` for any other object.
pub(crate) fn is_settled(arena: &ObjectArena, id: ObjectId) -> Result<bool, AxiomError> {
    Ok(!matches!(
        state(arena, id)?,
        DeviceState::Preparing | DeviceState::Stopping
    ))
}

/// Ends the use of a device whose last handle is about to go. Returns whether the
/// registry entry keeps the reference of that handle. For any other object, and for a
/// device with more handles, nothing happens.
pub(super) fn drop_last_handle(arena: &ObjectArena, id: ObjectId) -> bool {
    let Ok(Object::Device(device)) = arena.get(id) else {
        return false;
    };

    let is_stopping = arena.references(id) == Ok(1) && registry::abandon(device.address, id);
    if is_stopping {
        scheduler::work_for_kernel_thread();
    }
    is_stopping
}

/// Whether a device has a step to do now. One that waits for a tick is no work,
/// so an idle CPU sleeps until then.
pub(super) fn has_work() -> bool {
    registry::has_due_reset()
}

/// Gives every device one short step, of its withdrawal or of its reset. For the
/// kernel thread, with no lock held.
pub(super) fn run() {
    if !has_work() {
        return;
    }

    for address in registry::due_resets() {
        if with_objects(|arena, _| withdraw(arena, address)) {
            continue;
        }
        #[cfg(feature = "device-hooks")]
        with_objects(|arena, _| hooks::look(arena));
        registry::step_reset(address);
        if let Some(settled) = with_objects(|arena, _| settle(arena, address)) {
            log_stuck(address, &settled);
        }
    }
}

/// Does one step of the withdrawal of a stopped device: takes at most one group of
/// its registers out of the address space of its driver. Returns whether there was a
/// step to do. The reset waits for the last one.
///
/// No page shows the registers any more once no thread can use the address space. The
/// mark that ends a process is not enough, because a marked thread still finishes the
/// change of a mapping.
fn withdraw(arena: &mut ObjectArena, address: pci::Address) -> bool {
    let Some(withdrawal) = registry::withdrawal(address) else {
        return false;
    };
    let registry::Withdrawal {
        object,
        driver,
        current,
    } = withdrawal;

    let step = if process::live_threads(arena, driver).is_empty() {
        WithdrawalStep::Done
    } else {
        process::address_space_id(arena, driver)
            .and_then(|space| address_space::withdraw(arena, (space, object), current))
            // The address space is gone, and with it every mapping.
            .unwrap_or(WithdrawalStep::Done)
    };
    let next = match step {
        WithdrawalStep::Next(current) => Some(registry::Withdrawal {
            current,
            ..withdrawal
        }),
        WithdrawalStep::Done => None,
    };
    // A range in the change of another thread leaves the withdrawal as it was.
    if next != Some(withdrawal) {
        registry::set_withdrawal(address, next);
    }
    true
}

/// Takes the device out of its reset, if that has ended. It is ready, ended, or
/// stuck now, and those who wait learn it. If its last handle has gone, the object
/// goes too.
fn settle(arena: &mut ObjectArena, address: pci::Address) -> Option<Settled> {
    let settled = registry::settle(address)?;
    conditions::changed(arena, settled.object, Conditions::SETTLED);
    if settled.has_reference {
        // The object holds nothing, so there is no more to destroy.
        drop_reference(arena, settled.object);
    }

    Some(settled)
}

fn log_stuck(address: pci::Address, settled: &Settled) {
    let Err(error) = settled.result else {
        return;
    };

    let pci::Address {
        bus,
        device,
        function,
    } = address;
    println!(
        "devices: PCI {bus:02x}:{device:02x}.{function} is stuck and stays out of use: {error}"
    );
}
