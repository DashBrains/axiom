//! The registry: every PCI function that the boot scan found, its one owner,
//! and what the kernel knows of it. See ADR 0060.
//!
//! - **Survey:** the boot reads the settings and measures the BARs of each
//!   function once, before any driver uses one. Drivers, checks, and resets
//!   take the ranges from here and never probe a BAR again.
//! - **Owner:** a driver of the kernel claims its function before it uses it,
//!   and keeps it, also if the setup fails. The function that shows the boot
//!   screen belongs to the kernel from the start.
//! - **Assignment:** a device object owns its function from `device_assign` to
//!   its end, also during the reset before the first use. There is no moment in
//!   between in which the function is free. The entry has the only copy of the
//!   state, and it changes in three places: [`assign`], [`abandon`], and
//!   [`settle`]. A device that did not confirm a reset keeps its entry, so only
//!   another assignment, which resets it again, can take it.
//! - **MSI-X table:** it is mapped at its first use, and that mapping stays
//!   for the life of the kernel.
//! - **Locking:** `PCI` serializes all access to configuration space. It is
//!   taken after `OBJECTS` and before `MEMORY` (A6), and no interrupt handler
//!   takes it.

use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use abi::AxiomError;
use abi::device::{DeviceInfo, DeviceState};
use object_arena::ObjectId;
use pci::{
    GroupRefusal, Occupied, PageRefusal, PageRequest, Platform, PortRefusal, Progress, ResetError,
    Screen, Survey,
};

use super::information;
use super::message_interrupts::MessageMaps;
use super::reset::DeviceReset;
use crate::arch::{self, ConfigAccess};
use crate::boot::MemoryRegionKind;
use crate::console::boot_log;
use crate::memory;
use crate::synchronization::{Lock, LockName};

/// Most PCI functions recorded.
pub(crate) const MAX_FUNCTIONS: usize = 128;

static PCI: Lock<Option<Registry>> = Lock::new(LockName::Pci, None);

struct Registry {
    config: ConfigAccess,
    entries: Vec<Entry>,
    scan: pci::Scan,
}

struct Entry {
    survey: Survey,
    owner: Owner,
    message_maps: MessageMaps,
}

enum Owner {
    Nobody,
    Kernel,
    Device(Assignment),
}

/// One use of a function, from `device_assign` on.
struct Assignment {
    /// The device object. This is no reference, and an object that is gone
    /// never gets its identity back.
    object: ObjectId,
    stage: Stage,
}

enum Stage {
    Resetting {
        reset: DeviceReset,
        /// The last handle has gone. Its reference to the object is the
        /// reset's now, and the device ends without becoming ready.
        is_abandoned: bool,
    },
    Ready,
    /// The device did not confirm a reset, so nobody knows whether it still
    /// works for its last owner. The object can be gone.
    Stuck,
}

impl Owner {
    const fn state(&self) -> DeviceState {
        match self {
            Self::Nobody => DeviceState::Free,
            Self::Kernel => DeviceState::Kernel,
            Self::Device(assignment) => assignment.stage.state(),
        }
    }
}

impl Stage {
    const fn state(&self) -> DeviceState {
        match self {
            Self::Resetting {
                is_abandoned: false,
                ..
            } => DeviceState::Preparing,
            Self::Resetting {
                is_abandoned: true, ..
            } => DeviceState::Stopping,
            Self::Ready => DeviceState::Ready,
            Self::Stuck => DeviceState::Stuck,
        }
    }
}

/// Why a function cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerError {
    /// The boot scan found no function with this address.
    Unknown,
    /// The function has an owner already.
    Busy,
    /// Nobody owns the function, and this use needs an owner.
    NotClaimed,
}

/// One function, with configuration space.
pub(super) struct Device<'a> {
    pub(super) config: &'a mut ConfigAccess,
    pub(super) survey: &'a Survey,
    pub(super) message_maps: &'a mut MessageMaps,
}

/// Finds all functions, surveys them, and gives the one behind the boot
/// screen to the kernel. Runs once, at boot, before any driver.
pub(super) fn init() {
    let mut config = ConfigAccess;
    let mut found = vec![pci::Function::default(); MAX_FUNCTIONS];
    let scan = pci::enumerate(&mut config, &mut found);
    found.truncate(scan.found);

    let mut entries: Vec<_> = found
        .into_iter()
        .map(|function| Entry {
            survey: survey(&mut config, function),
            owner: Owner::Nobody,
            message_maps: MessageMaps::default(),
        })
        .collect();
    if let Some(picture) = memory::framebuffer() {
        keep_screen(&mut entries, picture);
    }

    boot_log!("Axiom: PCI: {} functions", scan.found);
    if scan.cut {
        boot_log!("Axiom: devices: more than {MAX_FUNCTIONS} PCI functions, the rest are unknown");
    }
    log_unknown_ranges(&entries);
    boot_log!("Axiom: devices: no IOMMU in use");
    *PCI.lock() = Some(Registry {
        config,
        entries,
        scan,
    });
}

/// Surveys one function. Measuring its BARs turns its decoding off for a few
/// register accesses, and the function can be the one that shows the screen or
/// a bridge in front of it. The picture stays, because the device reads its
/// own memory for it. Writes to the screen would be lost, so interrupts are
/// masked and nothing else runs meanwhile.
fn survey(config: &mut ConfigAccess, function: pci::Function) -> Survey {
    let had_interrupts = arch::interrupts_enabled();
    arch::disable_interrupts();
    let survey = Survey::take(config, function);
    if had_interrupts {
        arch::enable_interrupts();
    }

    survey
}

/// Gives every function that can be the one behind the screen to the kernel.
fn keep_screen(entries: &mut [Entry], picture: Range<u64>) {
    let screen = Screen::find(picture, entries.iter().map(|entry| &entry.survey));
    for entry in entries {
        if screen.can_be_shown_by(&entry.survey) {
            entry.owner = Owner::Kernel;
        }
    }
}

/// Says why the checks refuse the registers or ports of every device, which
/// one odd function or firmware table is enough for.
fn log_unknown_ranges(entries: &[Entry]) {
    let unknown = entries.iter().find_map(|entry| {
        let error = entry.survey.bars.first_error()?;
        Some((entry.survey.function.address, error))
    });
    if let Some((address, error)) = unknown {
        let pci::Address {
            bus,
            device,
            function,
        } = address;
        boot_log!(
            "Axiom: devices: ranges of PCI {bus:02x}:{device:02x}.{function} are unknown ({error}), \
             no registers or ports of others can be given out"
        );
    }

    let ranges = arch::firmware_ranges();
    if ranges.controllers.is_none() {
        boot_log!("Axiom: devices: MCFG cannot be used, no registers can be given out");
    }
    if ranges.ports.is_none() {
        boot_log!("Axiom: devices: FADT is missing or cannot be used, no ports can be given out");
    }
}

/// The functions found at boot, in the order of the scan. The lock is taken
/// for each one and not held between them.
pub(crate) fn functions() -> impl Iterator<Item = pci::Function> {
    (0..MAX_FUNCTIONS).map_while(|index| {
        let registry = PCI.lock();
        let entry = registry.as_ref()?.entries.get(index)?;
        Some(entry.survey.function)
    })
}

fn find(entries: &mut [Entry], address: pci::Address) -> Result<&mut Entry, OwnerError> {
    entries
        .iter_mut()
        .find(|entry| entry.survey.function.address == address)
        .ok_or(OwnerError::Unknown)
}

/// Makes the kernel the owner of a function that nobody owns.
pub(crate) fn claim(address: pci::Address) -> Result<(), OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    let Owner::Nobody = entry.owner else {
        return Err(OwnerError::Busy);
    };

    entry.owner = Owner::Kernel;
    Ok(())
}

/// Gives up a function that the kernel has claimed (test kernels).
#[cfg(feature = "device-hooks")]
pub(crate) fn release(address: pci::Address) -> Result<(), OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    entry.check_claimed()?;

    entry.owner = Owner::Nobody;
    Ok(())
}

/// Reads one register of a function, whoever owns it (test kernels).
#[cfg(feature = "device-hooks")]
pub(crate) fn read_config(address: pci::Address, offset: u8) -> Result<u32, OwnerError> {
    use pci::ConfigSpace;

    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    find(&mut registry.entries, address)?;
    Ok(registry.config.read32(address.register(offset)))
}

/// Runs `f` with a function that the kernel has claimed, under the `PCI` lock.
pub(super) fn with_device<R>(
    address: pci::Address,
    f: impl FnOnce(Device<'_>) -> R,
) -> Result<R, OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    entry.check_claimed()?;

    Ok(f(Device {
        config: &mut registry.config,
        survey: &entry.survey,
        message_maps: &mut entry.message_maps,
    }))
}

impl Entry {
    const fn check_claimed(&self) -> Result<(), OwnerError> {
        match self.owner {
            Owner::Kernel => Ok(()),
            Owner::Nobody => Err(OwnerError::NotClaimed),
            Owner::Device(_) => Err(OwnerError::Busy),
        }
    }

    /// The stage of the device `object`, unless its use of the function is
    /// over.
    fn stage_of(&mut self, object: ObjectId) -> Option<&mut Stage> {
        match &mut self.owner {
            Owner::Device(assignment) if assignment.object == object => Some(&mut assignment.stage),
            Owner::Nobody | Owner::Kernel | Owner::Device(_) => None,
        }
    }

    fn state_of(&mut self, object: ObjectId) -> DeviceState {
        self.stage_of(object)
            .map_or(DeviceState::Ended, |stage| stage.state())
    }

    fn is_due(&self) -> bool {
        matches!(
            &self.owner,
            Owner::Device(Assignment { stage: Stage::Resetting { reset, .. }, .. })
                if reset.is_due()
        )
    }

    /// Whether both functions have one device number, so that they could only
    /// be assigned together.
    fn shares_group(&self, other: &Self) -> bool {
        let (one, two) = (self.survey.function.address, other.survey.function.address);
        (one.bus, one.device) == (two.bus, two.device)
    }
}

impl Registry {
    /// The functions with the device number of `entry`, and their state: that of
    /// the first one with an owner.
    fn group_of(&self, entry: &Entry) -> information::Group {
        let mut group = information::Group {
            functions: 0,
            state: DeviceState::Free,
        };
        for member in self
            .entries
            .iter()
            .filter(|other| other.shares_group(entry))
        {
            group.functions += 1;
            if group.state == DeviceState::Free {
                group.state = member.owner.state();
            }
        }
        group
    }

    /// Whether a program can get the function. A group that is stuck has an
    /// owner and can still be assigned again.
    fn check_group(&self, address: pci::Address) -> Result<(), Refusal<GroupRefusal>> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.survey.function.address == address)
            .ok_or(Refusal::Owner(OwnerError::Unknown))?;
        match self.group_of(entry).state {
            DeviceState::Free | DeviceState::Stuck => {
                pci::check_group(&entry.survey, self.scan).map_err(Refusal::Check)
            }
            DeviceState::Kernel
            | DeviceState::Preparing
            | DeviceState::Ready
            | DeviceState::Running
            | DeviceState::Stopping
            | DeviceState::Ended => Err(Refusal::Owner(OwnerError::Busy)),
        }
    }
}

/// Why a device is not assigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssignError {
    Refused(Refusal<GroupRefusal>),
    /// The object or its handle could not be made.
    NoObject(AxiomError),
}

/// Gives a function that is free or stuck to a new device object, and lets its
/// reset begin. `make` makes the object after every check, so there is nothing
/// to undo. It runs under the `PCI` lock, in a hold of `OBJECTS`.
///
/// The object that had a stuck device before reads as ended from now on.
pub(crate) fn assign(
    address: pci::Address,
    make: impl FnOnce() -> Result<ObjectId, AxiomError>,
) -> Result<(), AssignError> {
    let unknown = AssignError::Refused(Refusal::Owner(OwnerError::Unknown));
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(unknown)?;
    registry
        .check_group(address)
        .map_err(AssignError::Refused)?;
    let entry = find(&mut registry.entries, address).map_err(|_| unknown)?;
    let reset = DeviceReset::new(&entry.survey)
        .ok_or(AssignError::Refused(Refusal::Check(GroupRefusal::NoReset)))?;

    let object = make().map_err(AssignError::NoObject)?;
    entry.owner = Owner::Device(Assignment {
        object,
        stage: Stage::Resetting {
            reset,
            is_abandoned: false,
        },
    });
    Ok(())
}

/// Takes note that the last handle to the device `object` goes, in the hold of
/// `OBJECTS` that closes it. Returns whether a reset keeps the reference of
/// that handle, until [`settle`]. A device that is ready ends at once, because
/// nothing has used it since its reset.
pub(crate) fn abandon(address: pci::Address, object: ObjectId) -> bool {
    let mut registry = PCI.lock();
    let Some(entry) = entry_in(&mut registry, address) else {
        return false;
    };

    match entry.stage_of(object) {
        Some(Stage::Resetting { is_abandoned, .. }) => {
            *is_abandoned = true;
            true
        }
        Some(Stage::Ready) => {
            entry.owner = Owner::Nobody;
            false
        }
        Some(Stage::Stuck) | None => false,
    }
}

/// What the end of a reset leaves to do for the device object.
#[derive(Debug)]
pub(crate) struct Settled {
    pub object: ObjectId,
    /// The object has lost its last handle, and its last reference has to be
    /// dropped.
    pub is_abandoned: bool,
    pub result: Result<(), ResetError>,
}

/// Lets the device leave its reset, if that has ended, in the hold of `OBJECTS`
/// that wakes those who wait for it.
pub(crate) fn settle(address: pci::Address) -> Option<Settled> {
    let mut registry = PCI.lock();
    let entry = entry_in(&mut registry, address)?;
    let Owner::Device(assignment) = &mut entry.owner else {
        return None;
    };
    let Stage::Resetting {
        reset,
        is_abandoned,
    } = &assignment.stage
    else {
        return None;
    };
    let settled = Settled {
        object: assignment.object,
        is_abandoned: *is_abandoned,
        result: reset.end()?,
    };

    match settled {
        Settled { result: Err(_), .. } => assignment.stage = Stage::Stuck,
        Settled {
            is_abandoned: false,
            ..
        } => assignment.stage = Stage::Ready,
        Settled {
            is_abandoned: true, ..
        } => entry.owner = Owner::Nobody,
    }
    Some(settled)
}

/// Whether the reset of any device has something to do now.
pub(crate) fn has_due_reset() -> bool {
    PCI.lock()
        .as_ref()
        .is_some_and(|registry| registry.entries.iter().any(Entry::is_due))
}

/// The functions whose reset has something to do now. The lock is taken for
/// each one and not held between them.
pub(crate) fn due_resets() -> impl Iterator<Item = pci::Address> {
    (0..MAX_FUNCTIONS)
        .map_while(|index| {
            let registry = PCI.lock();
            let entry = registry.as_ref()?.entries.get(index)?;
            Some(entry.is_due().then_some(entry.survey.function.address))
        })
        .flatten()
}

/// Does one short step of the reset of a function. `None` if there is none.
/// The state of the device stays until [`settle`].
pub(crate) fn step_reset(address: pci::Address) -> Option<Progress> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut()?;
    let entry = find(&mut registry.entries, address).ok()?;
    let Owner::Device(Assignment {
        stage: Stage::Resetting { reset, .. },
        ..
    }) = &mut entry.owner
    else {
        return None;
    };

    Some(reset.step(&mut registry.config))
}

/// The state of the device `object`, which had this function.
pub(crate) fn state(address: pci::Address, object: ObjectId) -> DeviceState {
    let mut registry = PCI.lock();
    entry_in(&mut registry, address).map_or(DeviceState::Ended, |entry| entry.state_of(object))
}

/// The record of function `index` of the boot scan, with the state of its
/// group.
pub(crate) fn describe(index: u32) -> Option<DeviceInfo> {
    let registry = PCI.lock();
    let registry = registry.as_ref()?;
    let entry = registry.entries.get(usize::try_from(index).ok()?)?;

    Some(information::record(&entry.survey, registry.group_of(entry)))
}

/// The record of the function that the device `object` has or had, with the
/// state of this object.
pub(crate) fn describe_object(address: pci::Address, object: ObjectId) -> Option<DeviceInfo> {
    let mut registry = PCI.lock();
    let entry = entry_in(&mut registry, address)?;
    let state = entry.state_of(object);
    // Only a function that is alone with its device number is assigned.
    let group = information::Group {
        functions: 1,
        state,
    };
    Some(information::record(&entry.survey, group))
}

fn entry_in(registry: &mut Option<Registry>, address: pci::Address) -> Option<&mut Entry> {
    find(&mut registry.as_mut()?.entries, address).ok()
}

/// Forgets the assignment of a function, whose object the test made up (test
/// kernels).
#[cfg(feature = "test-device-reset")]
pub(crate) fn forget_assignment(address: pci::Address) {
    let mut registry = PCI.lock();
    if let Some(entry) = entry_in(&mut registry, address)
        && let Owner::Device(_) = entry.owner
    {
        entry.owner = Owner::Nobody;
    }
}

/// Why a function, its registers, or its ports cannot be given out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal<E> {
    Owner(OwnerError),
    Check(E),
}

/// Runs `check` on a function that nobody owns, with all that is known of the
/// machine.
fn check<R, E>(
    address: pci::Address,
    check: impl FnOnce(&Survey, &Registry) -> Result<R, E>,
) -> Result<R, Refusal<E>> {
    let mut registry = PCI.lock();
    let registry = registry
        .as_mut()
        .ok_or(Refusal::Owner(OwnerError::Unknown))?;
    let entry = find(&mut registry.entries, address).map_err(Refusal::Owner)?;
    let Owner::Nobody = entry.owner else {
        return Err(Refusal::Owner(OwnerError::Busy));
    };

    let survey = entry.survey;
    check(&survey, registry).map_err(Refusal::Check)
}

/// Whether the function can be assigned now (test kernels).
#[cfg(feature = "test-device-reset")]
pub(crate) fn check_group(address: pci::Address) -> Result<(), Refusal<GroupRefusal>> {
    PCI.lock()
        .as_ref()
        .ok_or(Refusal::Owner(OwnerError::Unknown))?
        .check_group(address)
}

/// The physical range of whole pages of a BAR, if a program can have them.
#[cfg_attr(
    not(feature = "test-device-reset"),
    expect(dead_code, reason = "no program can use a device yet")
)]
pub(crate) fn check_pages(
    address: pci::Address,
    request: PageRequest,
) -> Result<Range<u64>, Refusal<PageRefusal>> {
    check(address, |survey, registry| {
        let regions = memory::regions().map_err(|_| PageRefusal::UnknownPlatform)?;
        let memory = regions.iter().map(|region| {
            let range = region.start..region.end;
            match region.kind {
                MemoryRegionKind::Usable
                | MemoryRegionKind::KernelReserved
                | MemoryRegionKind::FirmwareRam => Occupied::Memory(range),
                MemoryRegionKind::DeviceMemory | MemoryRegionKind::OtherReserved => {
                    Occupied::Reserved(range)
                }
            }
        });
        let screen = memory::framebuffer().map(Occupied::Memory);
        pci::check_pages(survey, request, registry.platform(memory.chain(screen)))
    })
}

/// The ports of an I/O BAR, if a program can have them.
#[cfg_attr(
    not(feature = "test-device-reset"),
    expect(dead_code, reason = "no program can use a device yet")
)]
pub(crate) fn check_ports(
    address: pci::Address,
    index: u8,
) -> Result<Range<u32>, Refusal<PortRefusal>> {
    check(address, |survey, registry| {
        pci::check_ports(survey, index, registry.platform(()))
    })
}

impl Registry {
    fn platform<M>(&self, memory: M) -> Platform<'_, impl Iterator<Item = &Survey>, M> {
        let ranges = arch::firmware_ranges();
        Platform {
            functions: self.entries.iter().map(|entry| &entry.survey),
            memory,
            controllers: ranges.controllers.as_deref(),
            ports: ranges.ports.as_deref(),
        }
    }
}
