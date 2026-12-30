//! Device objects: one assigned device, for one use (ADR 0060).
//!
//! The registry entry of the function has the state of the device. An object
//! has only the address of that entry and the threads that wait. So an object
//! whose use is over reads as ended, also when a later object has the same
//! function.
//!
//! - **Assignment** makes the object and gives it the function in one hold.
//! - **Reset:** the kernel thread does one short step for each device in a turn,
//!   after the ends of processes. A step takes only the registry's lock.
//! - **The last handle:** nothing long runs in its `close`. During the reset, the
//!   last reference moves to the reset. In every other state it is dropped at
//!   once, so the release list of a message never waits for a device.
//!
//! Every change of the state has its one function here, in one hold of
//! `OBJECTS`: [`assign`], [`drop_last_handle`], and [`settle`].

use abi::device::{DeviceState, RIGHTS};
use abi::{AxiomError, Handle, ObjectKind};
use handle_table::Access;
use object_arena::ObjectId;

use super::{Object, ObjectArena, ProcessHandles, arena_error, drop_reference, with_objects};
use crate::console::println;
use crate::devices::registry::{self, AssignError, OwnerError, Refusal, Settled};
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

/// Ends the use of a device whose last handle is about to go. Returns whether
/// the reset keeps the reference of that handle. For any other object, and for
/// a device with more handles, nothing happens.
pub(super) fn drop_last_handle(arena: &ObjectArena, id: ObjectId) -> bool {
    let Ok(Object::Device(device)) = arena.get(id) else {
        return false;
    };

    arena.references(id) == Ok(1) && registry::abandon(device.address, id)
}

/// Whether a device has a step to do now. One that waits for a tick is no work,
/// so an idle CPU sleeps until then.
pub(super) fn has_work() -> bool {
    registry::has_due_reset()
}

/// Gives every device one short step. For the kernel thread, with no lock held.
pub(super) fn run() {
    if !has_work() {
        return;
    }

    for address in registry::due_resets() {
        registry::step_reset(address);
        if let Some(settled) = with_objects(|arena, _| settle(arena, address)) {
            log_stuck(address, &settled);
        }
    }
}

/// Takes the device out of its reset, if that has ended. It is ready or stuck
/// now, and those who wait learn it. If its last handle has gone, it is free or
/// stuck, and the object goes too.
fn settle(arena: &mut ObjectArena, address: pci::Address) -> Option<Settled> {
    let settled = registry::settle(address)?;
    let device = arena.get_mut(settled.object).ok()?.as_device_mut().ok()?;
    scheduler::wake(core::mem::take(&mut device.waiters));
    if settled.is_abandoned {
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
