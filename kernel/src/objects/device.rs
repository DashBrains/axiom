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
//! - **Interrupts:** [`create_interrupt`] makes an object for one entry of the MSI-X
//!   table. The count of its messages is outside, so the handler needs no lock of ours.
//!   A thread that waits for it looks at that count ([`Block::Interrupt`]). An entry of a
//!   wait set learns of a message through [`interrupt_entries`].
//! - **Pins:** [`pin`] keeps a reference to a memory object for the device, which only
//!   [`release_pin`] drops after the reset.
//! - **Teardown:** [`stop`], the last handle, and the end of the driver each take
//!   the device away in one hold. Then the driver loses the registers ([`withdraw`]).
//!   The device is reset after that, its pins go, and it is free or stuck then.
//! - **Reset:** the kernel thread advances each device after the ends of processes.
//!   Withdrawal can wait for peers outside the object and registry holds.
//! - **The last handle:** `close` confirms withdrawn ports after the hold.
//!   The last reference moves to the registry entry when a reset runs or
//!   begins. Dropping the reference from a message leaves any pending
//!   confirmation to the kernel thread.
//!
//! Every change of the state has its one function here, in one hold of
//! `OBJECTS`: [`assign`], [`start`], [`stop`], [`drop_last_handle`],
//! [`stop_one_of`], [`withdraw`], and [`settle`]. [`pin`] and [`release_pin`] change only
//! what the device keeps. Those that end a use wake whoever waits
//! for an interrupt.
//!
//! [`Block::Interrupt`]: crate::scheduler::Block::Interrupt

use abi::conditions::Conditions;
use abi::device::{DeviceState, RIGHTS, SERIAL_INTERRUPT, SERIAL_READ};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;
use pci::{PageRefusal, PortRefusal};
use wait_set::Watchers;

use mapping_table::Span;

use super::address_space::{self, WithdrawalStep};
use super::memory_object::{Backing, MemoryObject, Registers};
use super::{
    Ending, Object, ObjectArena, ProcessHandles, Released, arena_error, conditions, drop_reference,
    interrupt_entries, ports, release_object, undo_insert, with_objects,
};
use crate::arch::{self, InterruptSource, PortRange, serial};
use crate::console;
use crate::devices::message_interrupts::SetupError;
use crate::devices::registry::{
    self, AssignError, CreateError, InterruptError, OwnerError, Pin, PinError, PortsError, Refusal,
    RegistersError, Settled, StartError, Stopped, UseError,
};
#[cfg(feature = "device-hooks")]
use crate::devices::reset::hooks;
use crate::memory::MemoryError;
use crate::memory::frame::{FRAME_SIZE, Frame};
use crate::process;
use crate::scheduler::{self, WaitList, clock};

pub(crate) struct Device {
    pub address: pci::Address,
    /// Threads that wait for the end of the reset.
    pub waiters: WaitList,
    pub watchers: Watchers,
}

/// One interrupt source, for its driver. Its one handle never leaves the process.
pub(crate) struct Interrupt {
    target: InterruptTarget,
    pub source: InterruptSource,
    /// The thread that waits, one at most, and none beside an entry.
    pub waiters: WaitList,
    /// The entry of a wait set, one at most ([`interrupt_entries`]).
    pub watchers: Watchers,
}

enum InterruptTarget {
    /// The identity of the assigned device. This holds no reference.
    Device { id: ObjectId, address: pci::Address },
    /// Its one handle belongs to this process.
    Serial { owner: ObjectId },
}

/// Assigns the function at `address` to a new device object, and returns a
/// handle to it with every right. The kernel thread resets it from now on.
///
/// # Errors
///
/// `NotFound` if there is no such function, `Busy` if it has an owner,
/// `Unsupported` if it cannot be given out, and `OutOfMemory` without room for
/// the kernel's mapping of its MSI-X table, the object, or its handle.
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
        waiters: WaitList::EMPTY,
        watchers: Watchers::EMPTY,
    };
    if !arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }
    handles.check_room(1)?;
    arena.ensure_slots(1, |arena| handles.ensure(arena, 1))?;
    let id = arena.insert_in(handles.job(), Object::Device(device))?;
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
        AssignError::NoTable(error) => table_error(error),
        AssignError::NoObject(error) => error,
    }
}

/// Only a lack of room can be over at the next try. Every other error is about where the
/// device has its table.
const fn table_error(error: SetupError) -> AxiomError {
    match error {
        SetupError::Memory(
            MemoryError::WindowFull | MemoryError::OutOfFrames | MemoryError::OutOfHeap,
        ) => AxiomError::OutOfMemory,
        SetupError::Memory(
            MemoryError::NotDeviceMemory
            | MemoryError::Map(_)
            | MemoryError::AlreadyInitialized
            | MemoryError::NotInitialized
            | MemoryError::MissingPhysicalMemoryMapping
            | MemoryError::InvalidFramebufferMapping,
        )
        | SetupError::Pci(_)
        | SetupError::Owner(_)
        | SetupError::MissingCapability
        | SetupError::Bind(_) => AxiomError::Unsupported,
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

/// Stops new use of the device and queues its reset. A device that is ready ends
/// at once. The caller completes any pending port withdrawal outside the hold.
///
/// # Errors
///
/// `WrongKind` for any other object.
pub(crate) fn stop(
    arena: &mut ObjectArena,
    id: ObjectId,
) -> Result<Option<PortWithdrawal>, AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let stopped = registry::stop(address, id);
    close_ports_and_end_waits(arena, &stopped);
    // One look too many if no reset begins.
    scheduler::work_for_kernel_thread();
    Ok(PortWithdrawal::for_device(address, id))
}

/// Tells the threads and the entries that wait for an interrupt of a device that was
/// stopped in this hold. The sources can go to another device from now on.
fn close_ports_and_end_waits(arena: &mut ObjectArena, stopped: &Stopped) {
    if let Some((driver, device)) = stopped.ports
        && ports::close(arena, (driver, device))
    {
        let address = arena
            .get(device)
            .map_err(arena_error)
            .and_then(Object::as_device)
            .unwrap_or_else(|error| panic!("withdrawal lost its device: {error:?}"))
            .address;
        let Some(withdrawal) = registry::withdrawal(address).filter(|entry| entry.object == device)
        else {
            panic!("a stopped driver has no withdrawal");
        };
        arch::without_interrupts(|| arch::invalidate_ports(arch::cpu_index()));
        registry::set_withdrawal(
            address,
            Some(registry::Withdrawal {
                port_root: driver_root(arena, driver)
                    .unwrap_or_else(|error| panic!("port withdrawal lost its driver: {error:?}"))
                    .and_then(core::num::NonZeroU64::new),
                ..withdrawal
            }),
        );
    }

    for &interrupt in stopped.interrupts.iter().flatten() {
        interrupt_entries::unwatch(arena, interrupt);
        conditions::changed(arena, interrupt, Conditions::READABLE);
    }
}

/// Does the same for one of the devices that the process `driver` uses. Its last
/// thread has stopped, so it cannot start another one. Returns whether there was
/// one. The reaper calls it, so the kernel thread is running already.
pub(super) fn stop_one_of(arena: &mut ObjectArena, driver: ObjectId) -> bool {
    let Some(stopped) = registry::stop_one_of(driver) else {
        return false;
    };
    close_ports_and_end_waits(arena, &stopped);
    true
}

/// Opens one I/O BAR for the driver in its current process.
pub(crate) fn open_ports(
    arena: &mut ObjectArena,
    (id, caller): (ObjectId, ObjectId),
    bar: u32,
) -> Result<(u16, u64), AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let range = registry::ports((address, id), caller, bar).map_err(|error| match error {
        PortsError::Use(error) => use_error(error),
        PortsError::Refused(PortRefusal::NoBar) => AxiomError::NotFound,
        PortsError::Refused(
            PortRefusal::Range
            | PortRefusal::UnknownPlatform
            | PortRefusal::OtherFunction
            | PortRefusal::Reserved,
        ) => AxiomError::Unsupported,
    })?;
    let range = PortRange::new(range).ok_or(AxiomError::Unsupported)?;

    let root = driver_root(arena, caller)?.ok_or(AxiomError::NotFound)?;
    ports::open(arena, (caller, id), range)?;
    Ok((range.first(), root))
}

fn driver_root(arena: &ObjectArena, driver: ObjectId) -> Result<Option<u64>, AxiomError> {
    let space = process::address_space_id(arena, driver)?;
    let Object::AddressSpace(space) = arena.get(space).map_err(arena_error)? else {
        return Err(AxiomError::WrongKind);
    };
    Ok(space.resident_root())
}

/// The stopped assignment must keep reset pending until its old ports close.
#[derive(Clone, Copy)]
#[must_use]
pub(crate) struct PortWithdrawal {
    address: pci::Address,
    object: ObjectId,
    root: u64,
}

impl PortWithdrawal {
    fn for_device(address: pci::Address, object: ObjectId) -> Option<Self> {
        let withdrawal = registry::withdrawal(address).filter(|entry| entry.object == object)?;
        Self::pending(address, withdrawal)
    }

    fn pending(address: pci::Address, withdrawal: registry::Withdrawal) -> Option<Self> {
        Some(Self {
            address,
            object: withdrawal.object,
            root: withdrawal.port_root?.get(),
        })
    }

    /// Can run on a stopping thread or the kernel thread. Either may finish
    /// the request once every CPU that can use the root has answered.
    pub(crate) fn complete(self) {
        arch::paging::confirm(self.root);
        with_objects(|_, _| {
            if let Some(withdrawal) = registry::withdrawal(self.address).filter(|entry| {
                entry.object == self.object
                    && entry.port_root.is_some_and(|root| root.get() == self.root)
            }) {
                registry::set_withdrawal(
                    self.address,
                    Some(registry::Withdrawal {
                        port_root: None,
                        waiting: None,
                        ..withdrawal
                    }),
                );
            }
        });
    }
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
    if !arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }
    handles.check_room(1)?;
    arena.ensure_slots(1, |arena| handles.ensure(arena, 1))?;
    let object = arena.insert_in(handles.job(), Object::Memory(memory))?;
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

/// Checks whether `caller`, the driver of the device `id`, can pin the bytes `span` of the
/// object `memory` now.
///
/// # Errors
///
/// `WrongKind` for objects of other kinds, `NotFound` if the device is not running,
/// `AccessDenied` for any other process, `Unsupported` for memory without pages of its own,
/// `InvalidArgument` for a range that leaves the object, and `OutOfMemory` at a limit of the
/// device.
pub(crate) fn check_pin(
    arena: &ObjectArena,
    (id, caller): (ObjectId, ObjectId),
    (memory, span): (ObjectId, Span),
) -> Result<(), AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let pages = span.length() / FRAME_SIZE;
    registry::check_pin((address, id), (caller, pages), || {
        pinned_frames(arena, (memory, span)).map(drop)
    })
    .map_err(|error| match error {
        PinError::Use(error) => use_error(error),
        PinError::Memory(error) => error,
        PinError::NoRoom => AxiomError::OutOfMemory,
    })
}

/// Pins the bytes `span` of the object `memory` for the device `id`, after [`check_pin`] in
/// the same hold. Returns the frames that the device can use now. They stay out of any other
/// use until the device has been reset.
///
/// # Errors
///
/// That of one more reference to `memory`, before anything has changed.
///
/// # Panics
///
/// If the caller has not passed [`check_pin`].
pub(crate) fn pin(
    arena: &mut ObjectArena,
    (id, caller): (ObjectId, ObjectId),
    (memory, span): (ObjectId, Span),
) -> Result<&[Frame], AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let job = arena.process_job(caller)?;
    let pages = span.length() / FRAME_SIZE;
    let bytes = crate::memory::to_usize(span.length());
    let reserved = arena.reserve_pinned_in(job, bytes);
    if let Err(error) = arena.retain(memory).map_err(arena_error) {
        reserved.cancel_in(arena);
        return Err(error);
    }
    let charge = arena.commit_charge(reserved);
    registry::pin(
        (address, id),
        Pin {
            memory,
            pages,
            charge,
        },
    );

    let frames = pinned_frames(arena, (memory, span));
    Ok(frames.unwrap_or_else(|_| panic!("a pin was not checked against its memory (D14)")))
}

fn pinned_frames(
    arena: &ObjectArena,
    (memory, span): (ObjectId, Span),
) -> Result<&[Frame], AxiomError> {
    let object = arena.get(memory).map_err(arena_error)?.as_memory()?;
    object
        .pages()
        .ok_or(AxiomError::Unsupported)?
        .frames(span.start(), span.length())
        .ok_or(AxiomError::InvalidArgument)
}

/// Makes an interrupt of the device `id` for `caller`, its driver, and returns a handle to
/// it. `index` is the function times 65,536 plus the entry of its MSI-X table. The entry
/// delivers from now on.
///
/// # Errors
///
/// `WrongKind` for any other object, `NotFound` if the device is not running or has no
/// such entry, `AccessDenied` for any other process, `AlreadyExists` if the entry has an
/// interrupt, `OutOfMemory` without room for one more, a vector, the object, or its
/// handle, and `Unavailable` if the device does not keep its message.
pub(crate) fn create_interrupt(
    (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
    (id, caller): (ObjectId, ObjectId),
    index: u32,
) -> Result<Handle, AxiomError> {
    let address = arena.get(id).map_err(arena_error)?.as_device()?.address;
    let mut made = None;
    let result = registry::create_interrupt((address, id), (caller, index), |source| {
        let (object, handle) = insert_interrupt(
            (arena, handles),
            InterruptTarget::Device { id, address },
            source,
        )?;
        made = Some((source, object, handle));
        Ok(object)
    });

    if let (Err(_), Some((_, object, handle))) = (&result, made) {
        undo_insert(handles, handle);
        drop_reference(arena, object);
    }
    result.map_err(create_error)?;
    let (source, object, handle) = made.ok_or(AxiomError::OutOfMemory)?;

    // A call that fails leaves the last user of the source as it was.
    interrupt_entries::assign(source, object);
    Ok(handle)
}

fn insert_interrupt(
    (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
    target: InterruptTarget,
    source: InterruptSource,
) -> Result<(ObjectId, Handle), AxiomError> {
    let interrupt = Interrupt {
        target,
        source,
        waiters: WaitList::EMPTY,
        watchers: Watchers::EMPTY,
    };
    if !arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }
    handles.check_room(1)?;
    arena.ensure_slots(1, |arena| handles.ensure(arena, 1))?;
    let object = arena.insert_in(handles.job(), Object::Interrupt(interrupt))?;
    let handle = handles
        .insert(Access::new(ObjectKind::Interrupt, Rights::READ), object)
        .inspect_err(|_| drop_reference(arena, object))?;

    Ok((object, handle))
}

fn serial_owner(arena: &ObjectArena) -> Option<ObjectId> {
    let id = interrupt_entries::user(InterruptSource::SERIAL)?;
    let Object::Interrupt(interrupt) = arena.get(id).ok()? else {
        return None;
    };

    match interrupt.target {
        InterruptTarget::Serial { owner } => Some(owner),
        InterruptTarget::Device { .. } => None,
    }
}

/// Takes serial input from the console after the interrupt handle is installed.
pub(crate) fn create_serial_interrupt(
    (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
    caller: ObjectId,
    index: u32,
) -> Result<Handle, AxiomError> {
    if index != SERIAL_INTERRUPT {
        return Err(AxiomError::NotFound);
    }
    if serial_owner(arena).is_some() {
        return Err(AxiomError::AlreadyExists);
    }

    let source = InterruptSource::SERIAL;
    let (object, handle) = insert_interrupt(
        (arena, handles),
        InterruptTarget::Serial { owner: caller },
        source,
    )?;
    interrupt_entries::assign(source, object);
    serial::claim_input();

    Ok(handle)
}

/// Performs one mediated read for the current owner of the serial receiver.
pub(crate) fn read_port(
    arena: &ObjectArena,
    caller: ObjectId,
    row: u32,
) -> Result<u32, AxiomError> {
    if serial_owner(arena) != Some(caller) {
        return Err(AxiomError::AccessDenied);
    }
    if row != SERIAL_READ {
        return Err(AxiomError::NotFound);
    }

    Ok(serial::read_input())
}

const fn create_error(error: CreateError) -> AxiomError {
    match error {
        CreateError::Use(error) => use_error(error),
        CreateError::Interrupt(InterruptError::NoEntry) => AxiomError::NotFound,
        CreateError::Interrupt(InterruptError::Exists) => AxiomError::AlreadyExists,
        CreateError::Interrupt(InterruptError::NoRoom) => AxiomError::OutOfMemory,
        CreateError::Interrupt(InterruptError::NoObject(error)) => error,
        CreateError::Interrupt(InterruptError::Refused) => AxiomError::Unavailable,
    }
}

impl Interrupt {
    /// Whether the source is still that of this object, and its mask can be written. A
    /// device leaves this state only in a hold of `OBJECTS`.
    pub(crate) fn is_running(&self) -> bool {
        match self.target {
            InterruptTarget::Device { id, address } => {
                registry::state(address, id) == DeviceState::Running
            }
            InterruptTarget::Serial { .. } => true,
        }
    }

    /// The number of messages, if a driver has something to do: there are more than it has
    /// acknowledged, or the device is not running any more. Then the number is 0, because the
    /// source can count for another device.
    pub(crate) fn news(&self) -> Option<u64> {
        if self.is_running() {
            self.source.unacknowledged()
        } else {
            Some(0)
        }
    }
}

/// Acknowledges the first `seen` messages of the interrupt `id`, and returns how many
/// there are and what counts them. `waits` says whether the call can wait for more.
///
/// # Errors
///
/// `WrongKind` for any other object, `NotFound` if its device is not running any more,
/// `InvalidArgument` if there are fewer messages, and `Busy` if another thread waits, or if
/// this one would wait beside an entry of a wait set. None of them acknowledges anything.
pub(crate) fn acknowledge(
    arena: &ObjectArena,
    id: ObjectId,
    (seen, waits): (u64, bool),
) -> Result<(u64, InterruptSource), AxiomError> {
    let interrupt = arena.get(id).map_err(arena_error)?.as_interrupt()?;
    if !interrupt.is_running() {
        return Err(AxiomError::NotFound);
    }
    if seen > interrupt.source.deliveries() {
        return Err(AxiomError::InvalidArgument);
    }
    if !interrupt.waiters.is_empty() || (waits && !interrupt.watchers.is_empty()) {
        return Err(AxiomError::Busy);
    }

    let source = interrupt.source;
    Ok((source.acknowledge(seen), source))
}

/// On the last interrupt handle, masks an MSI-X entry if the device still runs
/// for that object, or returns serial input to the console. A thread that waits
/// checks its handle again after a close in its process.
pub(super) fn close_if_last_handle(arena: &ObjectArena, id: ObjectId) {
    if let Ok(Object::Interrupt(interrupt)) = arena.get(id)
        && arena.references(id) == Ok(1)
    {
        match interrupt.target {
            InterruptTarget::Device {
                id: device,
                address,
            } => {
                registry::close_interrupt(address, device, id);
            }
            InterruptTarget::Serial { .. } => serial::return_input(),
        }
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

/// Ends a use when the device loses its last handle. Returns a release
/// record if the registry keeps the last reference for reset.
pub(super) fn drop_last_handle(arena: &mut ObjectArena, id: ObjectId) -> Option<Released> {
    let Ok(Object::Device(device)) = arena.get(id) else {
        return None;
    };
    if arena.references(id) != Ok(1) {
        return None;
    }

    let address = device.address;
    let stopped = registry::abandon(address, id);
    close_ports_and_end_waits(arena, &stopped);
    #[cfg(feature = "test-udev-negative")]
    crate::tests::devices::ports::record_last_close_bitmap();
    if !stopped.is_in_reset {
        return None;
    }

    scheduler::work_for_kernel_thread();
    Some(Released {
        ending: PortWithdrawal::for_device(address, id).map(Ending::DevicePorts),
        ..Released::NOTHING
    })
}

/// Whether a device has a step to do now. One that waits for a tick is no work,
/// so an idle CPU sleeps until then.
pub(super) fn has_work() -> bool {
    registry::has_due_reset()
}

/// Gives every device one withdrawal or reset step, on the kernel thread.
pub(super) fn run() {
    if !has_work() {
        return;
    }

    for address in registry::due_resets() {
        if withdraw(address) {
            continue;
        }
        #[cfg(feature = "device-hooks")]
        with_objects(|arena, _| hooks::look(arena));
        registry::step_reset(address);
        release_pins(address);
        if let Some(settled) = with_objects(|arena, _| settle(arena, address)) {
            log_stuck(address, &settled);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum WithdrawAccess {
    Ports {
        root: u64,
    },
    Registers {
        space: ObjectId,
        range: arch::paging::UserRange,
    },
}

impl WithdrawAccess {
    fn root(self) -> u64 {
        match self {
            Self::Ports { root } => root,
            Self::Registers { range, .. } => range.root,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WithdrawalWait {
    access: WithdrawAccess,
    confirmation: arch::paging::Confirmation,
}

enum WithdrawStep {
    Begin {
        object: ObjectId,
        access: WithdrawAccess,
    },
    Poll {
        object: ObjectId,
        waiting: WithdrawalWait,
    },
    Advance,
}

/// Advances the withdrawal without waiting in place. A program closing the
/// device can independently confirm and clear the old ports.
fn withdraw(address: pci::Address) -> bool {
    let Some(step) = with_objects(|arena, _| withdraw_entries(arena, address)) else {
        return false;
    };
    let (object, mut waiting) = match step {
        WithdrawStep::Begin { object, access } => (
            object,
            WithdrawalWait {
                access,
                confirmation: arch::paging::Confirmation::start(access.root()),
            },
        ),
        WithdrawStep::Poll { object, waiting } => (object, waiting),
        WithdrawStep::Advance => return true,
    };

    let complete = waiting.confirmation.poll_device();
    with_objects(|arena, _| {
        let Some(mut withdrawal) =
            registry::withdrawal(address).filter(|entry| entry.object == object)
        else {
            return;
        };

        if let WithdrawAccess::Ports { root } = waiting.access
            && withdrawal.port_root.map(core::num::NonZeroU64::get) != Some(root)
        {
            return;
        }

        withdrawal.waiting = (!complete).then_some(waiting);
        if complete {
            match waiting.access {
                WithdrawAccess::Ports { .. } => withdrawal.port_root = None,
                WithdrawAccess::Registers { space, range } => {
                    if process::has_live_threads(arena, withdrawal.driver)
                        && let Err(error) =
                            address_space::finish_withdrawal(arena, space, range.span)
                    {
                        panic!("register withdrawal lost its address space (D12): {error:?}");
                    }
                    withdrawal.current = None;
                }
            }
        }
        registry::set_withdrawal(address, Some(withdrawal));
    });
    true
}

fn withdraw_entries(arena: &mut ObjectArena, address: pci::Address) -> Option<WithdrawStep> {
    let withdrawal = registry::withdrawal(address)?;
    let registry::Withdrawal {
        object,
        driver,
        current,
        port_root,
        waiting,
    } = withdrawal;
    if let Some(waiting) = waiting {
        return Some(WithdrawStep::Poll { object, waiting });
    }
    if let Some(root) = port_root {
        let access = WithdrawAccess::Ports { root: root.get() };
        return Some(WithdrawStep::Begin { object, access });
    }

    let step = if !process::has_live_threads(arena, driver) {
        WithdrawalStep::Done
    } else {
        process::address_space_id(arena, driver)
            .and_then(|space| address_space::withdraw(arena, (space, object), current))
            .unwrap_or_else(|error| {
                panic!(
                    "register withdrawal lost a driver mapping with live threads (D12): {error:?}"
                )
            })
    };
    match step {
        WithdrawalStep::Next(next) if next != current => {
            registry::set_withdrawal(
                address,
                Some(registry::Withdrawal {
                    current: next,
                    ..withdrawal
                }),
            );
        }
        WithdrawalStep::Next(_) => {}
        WithdrawalStep::Done => registry::set_withdrawal(address, None),
        WithdrawalStep::Confirm { space, range } => {
            let access = WithdrawAccess::Registers { space, range };
            return Some(WithdrawStep::Begin { object, access });
        }
    }
    Some(WithdrawStep::Advance)
}

/// Releases the pins of a device after its confirmed reset and the fence, until none is left
/// or until the tick count has changed. Then the next turn goes on.
fn release_pins(address: pci::Address) {
    let start = clock::ticks();
    while release_pin(address) && clock::ticks() == start {
        #[cfg(feature = "device-hooks")]
        if hooks::SMALL_GROUPS.load(core::sync::atomic::Ordering::Relaxed) {
            return;
        }
    }
}

/// Drops the reference of one pin in one hold, and frees the memory outside of it if that was
/// the last one. Returns whether there was a pin.
fn release_pin(address: pci::Address) -> bool {
    let released = with_objects(|arena, _| {
        registry::take_pin(address).map(|pin| {
            arena.give_back(pin.charge);
            release_object(arena, pin.memory, (None, None))
        })
    });
    let Some(released) = released else {
        return false;
    };

    // Memory is no process, so nothing is left that ends later.
    released.finish();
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
    console::log(format_args!(
        "devices: PCI {bus:02x}:{device:02x}.{function} is stuck and stays out of use: {error}\n"
    ));
}
