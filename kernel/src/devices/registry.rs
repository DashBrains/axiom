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
//!   its end, also during the resets before and after its use. There is no
//!   moment in between in which the function is free. The entry owns the state
//!   and publishes the parts that readers can use without `PCI`. [`assign`],
//!   [`start`], and [`settle`] change it, as does [`Entry::stop`] whenever a use
//!   ends. A device that
//!   did not confirm a reset keeps its entry, so only another assignment, which
//!   resets it again, can take it.
//! - **Registers:** [`registers`] checks the pages of a BAR for the driver. The
//!   device answers to its addresses from [`start`] until its reset.
//! - **Memory and messages:** the device can use memory and send its messages from
//!   [`start`] until [`Entry::stop`]. [`create_interrupt`] gives an entry of its MSI-X
//!   table a vector, which [`settle`] takes back.
//! - **Pins:** [`pin`] keeps a reference to memory that the device can write.
//!   [`take_pin`] gives it back, only after a confirmed reset and its fence.
//! - **Teardown:** [`Entry::stop`] is its first step. Then the registers leave the
//!   address space of the driver ([`withdrawal`]). Only after that come the steps of
//!   the reset with its fence ([`step_reset`]), then the pins go, and [`settle`] is the
//!   last one.
//! - **MSI-X table:** it is mapped at the first assignment or use, and that mapping
//!   stays for the life of the kernel.
//! - **Locking:** `PCI` serializes all access to configuration space. It is
//!   taken after `OBJECTS` and before `MEMORY` (A6), and no interrupt handler
//!   takes it.

use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Once;

use abi::AxiomError;
use abi::device::{DeviceInfo, DeviceState};
use object_arena::ObjectId;
use pci::{
    Decoding, GroupRefusal, Occupied, PageRefusal, PageRequest, Platform, PortRefusal, Progress,
    ResetError, Screen, Survey,
};

pub(crate) use super::assigned_interrupts::InterruptError;
use super::assigned_interrupts::{InterruptObjects, Interrupts};
use super::information;
use super::message_interrupts::{MessageMaps, MessageTable, SetupError};
pub(crate) use super::pins::Pin;
use super::pins::Pins;
use super::reset::DeviceReset;
#[cfg(feature = "device-hooks")]
use super::reset::hooks;
use crate::arch::{self, ConfigAccess, InterruptSource};
use crate::boot::MemoryRegionKind;
use crate::console::boot_log;
use crate::memory;
use crate::objects::address_space::Withdrawn;
use crate::synchronization::{Lock, LockName};

/// Most PCI functions recorded.
pub(crate) const MAX_FUNCTIONS: usize = 128;

static PCI: Lock<Option<Registry>> = Lock::new(LockName::Pci, None);

/// Read-only function identities, with the facts used by wait rounds, the idle
/// loop and reboot. The writers publish under PCI.
static PUBLISHED: Once<Vec<Published>> = Once::new();
const NO_RESET: u64 = u64::MAX;
const RESET_FINISHED: u64 = u64::MAX - 1;

struct Published {
    function: pci::Function,
    assignment: AtomicU64,
    reset_due: AtomicU64,
    quiet_on_reboot: AtomicBool,
}

impl Published {
    fn new(function: pci::Function) -> Self {
        Self {
            function,
            assignment: AtomicU64::new(0),
            reset_due: AtomicU64::new(NO_RESET),
            quiet_on_reboot: AtomicBool::new(false),
        }
    }

    fn state(&self, object: Option<ObjectId>) -> Option<DeviceState> {
        let assignment = self.assignment.load(Ordering::Acquire);
        let raw = assignment >> 32;
        if object.is_some_and(|id| u64::from(id.to_raw()) != raw) {
            return None;
        }
        DeviceState::from_raw(assignment & u64::from(u32::MAX))
    }
}

fn published() -> &'static [Published] {
    PUBLISHED.get().map_or(&[], Vec::as_slice)
}

struct Registry {
    config: ConfigAccess,
    entries: Vec<Entry>,
    scan: pci::Scan,
}

struct Entry {
    published: &'static Published,
    survey: Survey,
    owner: Owner,
    /// Set while the driver can still have registers of the stopped device. The
    /// reset does not begin before that is over.
    withdrawal: Option<Withdrawal>,
    message_maps: MessageMaps,
    /// Those of the driver, and the vectors that the device still has after a use whose
    /// reset has not succeeded.
    interrupts: Interrupts,
    /// The memory that the device can still write, in the same way.
    pins: Pins,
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
    /// The reset before the use, and then the one after it.
    reset: DeviceReset,
    /// What the device answers to while it is in use. The surveys never change, so
    /// this was decided before the assignment.
    decoding: Decoding,
    stage: Stage,
}

/// How far the registers have left the address space of the last driver.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Withdrawal {
    /// The device object.
    pub object: ObjectId,
    /// This is no reference, and the process can be gone.
    pub driver: ObjectId,
    pub current: Option<Withdrawn>,
    /// The old port bitmap can be in use until this root is confirmed.
    pub port_root: Option<core::num::NonZeroU64>,
    /// A ticket being polled by the boot CPU between reset rounds.
    pub waiting: Option<crate::objects::device::WithdrawalWait>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The first reset runs. The device is ready after it.
    Preparing,
    Ready,
    /// One process uses the device. This is no reference. The process stops the
    /// device when it ends, before its identity can become stale.
    Running {
        driver: ObjectId,
    },
    /// A reset runs, and the assignment ends with it. It is the first one if the
    /// device had not become ready.
    Stopping {
        /// The last handle has gone, and its reference to the object is the
        /// entry's now.
        has_reference: bool,
    },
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
            Self::Preparing => DeviceState::Preparing,
            Self::Ready => DeviceState::Ready,
            Self::Running { .. } => DeviceState::Running,
            Self::Stopping { .. } => DeviceState::Stopping,
            Self::Stuck => DeviceState::Stuck,
        }
    }

    const fn is_in_reset(&self) -> bool {
        matches!(self, Self::Preparing | Self::Stopping { .. })
    }
}

/// What the end of a use leaves to the caller.
#[derive(Default)]
pub(crate) struct Stopped {
    /// A reset runs now that ends the assignment.
    pub is_in_reset: bool,
    /// The interrupt objects whose waits are over.
    pub interrupts: InterruptObjects,
    /// The driver and its device object, whose port ranges must be closed.
    pub ports: Option<(ObjectId, ObjectId)>,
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

    let published = PUBLISHED.call_once(|| found.into_iter().map(Published::new).collect());
    let mut entries: Vec<_> = published
        .iter()
        .map(|published| Entry {
            published,
            survey: survey(&mut config, published.function),
            owner: Owner::Nobody,
            withdrawal: None,
            message_maps: MessageMaps::default(),
            interrupts: Interrupts::default(),
            pins: Pins::default(),
        })
        .collect();
    if let Some(picture) = memory::framebuffer() {
        keep_screen(&mut entries, picture);
    }

    for entry in &entries {
        entry.publish();
    }

    boot_log!("Axiom: PCI: {} functions", scan.found);
    if scan.cut {
        boot_log!("Axiom: devices: more than {MAX_FUNCTIONS} PCI functions, the rest are unknown");
    }
    log_unknown_ranges(&entries);
    boot_log!("Axiom: devices: no IOMMU in use, drivers are trusted with all memory");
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
    entry.publish();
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
    entry.publish();
    Ok(())
}

/// Reads one register of a function, whoever owns it (test kernels).
#[cfg(feature = "device-hooks")]
pub(crate) fn read_config(address: pci::Address, offset: u8) -> Result<u32, OwnerError> {
    use pci::ConfigRead;

    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    find(&mut registry.entries, address)?;
    Ok(registry.config.read32(address.register(offset)))
}

/// Lets a function do what these command bits allow, and neither answer nor use
/// memory otherwise, whoever owns it (test kernels).
#[cfg(feature = "device-hooks")]
pub(crate) fn set_activity(address: pci::Address, active: u16) -> Result<(), OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    find(&mut registry.entries, address)?;
    let every = pci::COMMAND_IO | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER;
    let bits = pci::command(&mut registry.config, address) & !every;
    pci::set_command(&mut registry.config, address, bits | active);
    Ok(())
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

    /// The assignment to the device `object`, unless its use of the function is
    /// over.
    fn assigned_to(&mut self, object: ObjectId) -> Option<&mut Assignment> {
        match &mut self.owner {
            Owner::Device(assignment) if assignment.object == object => Some(assignment),
            Owner::Nobody | Owner::Kernel | Owner::Device(_) => None,
        }
    }

    /// The MSI-X table, which the first call maps for good.
    fn message_table(&mut self) -> Result<MessageTable, SetupError> {
        self.message_maps.message_table(&self.survey)
    }

    fn state_of(&mut self, object: ObjectId) -> DeviceState {
        self.assigned_to(object)
            .map_or(DeviceState::Ended, |assignment| assignment.stage.state())
    }

    fn publish(&self) {
        let (identity, due, quiet) = match &self.owner {
            Owner::Nobody => (u64::from(DeviceState::Free as u32), NO_RESET, false),
            Owner::Kernel => (u64::from(DeviceState::Kernel as u32), NO_RESET, false),
            Owner::Device(assignment) => {
                let raw = u64::from(assignment.object.to_raw()) << 32;
                let state = u64::from(assignment.stage.state() as u32);
                let due = if !assignment.stage.is_in_reset() {
                    NO_RESET
                } else if assignment.reset.end().is_some() {
                    RESET_FINISHED
                } else {
                    assignment.reset.due()
                };
                (raw | state, due, !assignment.reset.needs_silence())
            }
        };
        self.published.assignment.store(identity, Ordering::Release);
        self.published.reset_due.store(due, Ordering::Release);
        self.published
            .quiet_on_reboot
            .store(quiet, Ordering::Release);
    }

    /// Whether the device has a step to do. A withdrawal always has one, because its
    /// reset has not begun. So does a device whose reset is over, until its pins are gone
    /// and [`settle`] has all its vectors back.
    fn is_due(&self) -> bool {
        matches!(
            &self.owner,
            Owner::Device(Assignment { reset, stage, .. })
                if stage.is_in_reset() && (reset.is_due() || reset.end().is_some())
        )
    }

    /// Whether the process `caller` drives the device of the assignment.
    fn check_driver(&self, caller: ObjectId) -> Result<(), UseError> {
        match &self.owner {
            Owner::Device(Assignment {
                stage: Stage::Running { driver },
                ..
            }) if *driver == caller => Ok(()),
            Owner::Device(Assignment {
                stage: Stage::Running { .. },
                ..
            }) => Err(UseError::NotDriver),
            Owner::Device(_) | Owner::Nobody | Owner::Kernel => Err(UseError::NotRunning),
        }
    }

    fn is_driven_by(&self, process: ObjectId) -> bool {
        matches!(
            self.owner,
            Owner::Device(Assignment { stage: Stage::Running { driver }, .. }) if driver == process
        )
    }

    /// Begins the end of an assignment, whatever the reason. From here on nobody
    /// can use the device, and a driver's device begins no DMA and sends no message.
    /// Writes that it has begun can still land until the fence. It still answers to
    /// its addresses, because the driver can have its registers until they are
    /// withdrawn. The reset turns that off.
    ///
    /// The caller wakes the threads that wait for one of the interrupts, in the same
    /// hold of `OBJECTS`. A device that is ready ends at once, because nothing has used
    /// it since its reset.
    fn stop(&mut self, config: &mut ConfigAccess) -> Stopped {
        let mut stopped = Stopped::default();
        let Owner::Device(assignment) = &mut self.owner else {
            return stopped;
        };

        match assignment.stage {
            Stage::Ready => {
                self.owner = Owner::Nobody;
                return stopped;
            }
            Stage::Stuck => return stopped,
            Stage::Stopping { .. } => {
                stopped.is_in_reset = true;
                return stopped;
            }
            // The first reset goes on. A second one never starts inside it.
            Stage::Preparing => {}
            Stage::Running { driver } => {
                stopped.ports = Some((driver, assignment.object));
                stopped.interrupts = self.interrupts.silence();
                self.survey.stop_sending(config);
                assignment.reset.restart();
                self.withdrawal = Some(Withdrawal {
                    object: assignment.object,
                    driver,
                    current: None,
                    port_root: None,
                    waiting: None,
                });
                #[cfg(feature = "device-hooks")]
                hooks::note(hooks::Event::Closed);
            }
        }
        assignment.stage = Stage::Stopping {
            has_reference: false,
        };
        stopped.is_in_reset = true;
        stopped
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
            pinned: 0,
        };
        for member in self
            .entries
            .iter()
            .filter(|other| other.shares_group(entry))
        {
            group.functions += 1;
            group.pinned += member.pins.pages();
            if group.state == DeviceState::Free {
                group.state = member.owner.state();
            }
        }
        group
    }

    /// Whether a program can get the function. A group that is stuck has an
    /// owner and can still be assigned again.
    /// Returns what it may answer to.
    fn check_group(&self, address: pci::Address) -> Result<Decoding, Refusal<GroupRefusal>> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.survey.function.address == address)
            .ok_or(Refusal::Owner(OwnerError::Unknown))?;
        match self.group_of(entry).state {
            DeviceState::Free | DeviceState::Stuck => {
                pci::check_group(&entry.survey, self.scan, self.surveys()).map_err(Refusal::Check)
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
    /// The MSI-X table could not be mapped.
    NoTable(SetupError),
    /// The object or its handle could not be made.
    NoObject(AxiomError),
}

/// Gives a function that is free or stuck to a new device object, and lets its
/// reset begin. `make` makes the object after every check, so there is no object
/// to undo. It runs under the `PCI` lock, in a hold of `OBJECTS`.
///
/// The first assignment maps the MSI-X table, so a start needs no room. If `make` fails
/// then, the mapping stays, once for each function. No program sees it, and the next
/// assignment takes it.
///
/// The object that had a stuck device before reads as ended from now on. The pins and
/// vectors of that device stay with it until this reset, because it may still write memory
/// and send messages.
pub(crate) fn assign(
    address: pci::Address,
    make: impl FnOnce() -> Result<ObjectId, AxiomError>,
) -> Result<(), AssignError> {
    let unknown = AssignError::Refused(Refusal::Owner(OwnerError::Unknown));
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(unknown)?;
    let decoding = registry
        .check_group(address)
        .map_err(AssignError::Refused)?;
    let entry = find(&mut registry.entries, address).map_err(|_| unknown)?;
    let reset = DeviceReset::new(&entry.survey)
        .ok_or(AssignError::Refused(Refusal::Check(GroupRefusal::NoReset)))?;

    entry.message_table().map_err(AssignError::NoTable)?;
    let object = make().map_err(AssignError::NoObject)?;
    entry.owner = Owner::Device(Assignment {
        object,
        reset,
        decoding,
        stage: Stage::Preparing,
    });
    entry.publish();
    Ok(())
}

/// Why a device is not started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    /// Its state, which is not ready.
    State(DeviceState),
    /// It does not take one of the values that turn it on. It is ready as before.
    Refused,
}

/// Makes the process `driver` the one that uses the device `object`. A thread of
/// it makes the call, so it has not ended, and [`stop_one_of`] comes later. From now on
/// the device answers to its addresses and can use memory. Its messages are on, and every
/// entry of its table is masked.
pub(crate) fn start(
    (address, object): (pci::Address, ObjectId),
    driver: ObjectId,
) -> Result<(), StartError> {
    let ended = StartError::State(DeviceState::Ended);
    let mut registry = PCI.lock();
    let Registry {
        config, entries, ..
    } = registry.as_mut().ok_or(ended)?;
    let entry = find(entries, address).map_err(|_| ended)?;
    let state = entry.state_of(object);
    if state != DeviceState::Ready {
        return Err(StartError::State(state));
    }

    #[cfg(feature = "device-hooks")]
    let config = &mut hooks::Answers(config);
    let survey = entry.survey;
    // The assignment has mapped it.
    let mut table = entry.message_table().map_err(|_| StartError::Refused)?;
    let assignment = entry.assigned_to(object).ok_or(ended)?;
    if !survey.start_decoding(config, assignment.decoding)
        || !survey.start_sending(config, &mut table.table)
    {
        return Err(StartError::Refused);
    }
    assignment.stage = Stage::Running { driver };
    entry.publish();
    Ok(())
}

/// Ends the use of the device `object`, unless it is over or the device is stuck.
pub(crate) fn stop(address: pci::Address, object: ObjectId) -> Stopped {
    with_assigned((address, object), Entry::stop).unwrap_or_default()
}

/// Takes note that the last handle to the device `object` goes, in the hold of
/// `OBJECTS` that closes it. If a reset runs then, it keeps the reference of that
/// handle, until [`settle`].
pub(crate) fn abandon(address: pci::Address, object: ObjectId) -> Stopped {
    let stopped = with_assigned((address, object), |entry, config| {
        let stopped = entry.stop(config);
        if stopped.is_in_reset
            && let Owner::Device(assignment) = &mut entry.owner
        {
            assignment.stage = Stage::Stopping {
                has_reference: true,
            };
        }
        stopped
    });
    stopped.unwrap_or_default()
}

/// Stops one of the devices that the process `driver` uses, whose last thread has
/// stopped. Returns the grants and interrupt objects that the caller needs
/// to update in the same hold.
pub(crate) fn stop_one_of(driver: ObjectId) -> Option<Stopped> {
    let mut registry = PCI.lock();
    let Registry {
        config, entries, ..
    } = registry.as_mut()?;
    let entry = entries
        .iter_mut()
        .find(|entry| entry.is_driven_by(driver))?;

    let stopped = entry.stop(config);
    entry.publish();
    Some(stopped)
}

/// Runs `f` on the entry of the device `object`. `None` if its use of the
/// function is over.
fn with_assigned<R>(
    (address, object): (pci::Address, ObjectId),
    f: impl FnOnce(&mut Entry, &mut ConfigAccess) -> R,
) -> Option<R> {
    let mut registry = PCI.lock();
    let Registry {
        config, entries, ..
    } = registry.as_mut()?;
    let entry = find(entries, address).ok()?;
    entry.assigned_to(object)?;

    let result = f(entry, config);
    entry.publish();
    Some(result)
}

/// Why a process cannot use a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UseError {
    NotRunning,
    /// Another process is the driver.
    NotDriver,
}

/// Runs `f` with configuration space for the driver of the device `object`.
/// `caller` has to be this driver.
pub(crate) fn with_running<R>(
    (address, object): (pci::Address, ObjectId),
    caller: ObjectId,
    f: impl FnOnce(&mut ConfigAccess) -> R,
) -> Result<R, UseError> {
    with_assigned((address, object), |entry, config| {
        entry.check_driver(caller)?;
        Ok(f(config))
    })
    .unwrap_or(Err(UseError::NotRunning))
}

/// Why [`create_interrupt`] makes none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CreateError {
    Use(UseError),
    Interrupt(InterruptError),
}

/// Makes an interrupt of entry `index` of the MSI-X table for `caller`, the driver of the
/// device `object`. `make` makes the interrupt object after every other check. It runs
/// under the `PCI` lock, in a hold of `OBJECTS`. If the device refuses its message, the
/// caller takes the object back.
pub(crate) fn create_interrupt(
    (address, object): (pci::Address, ObjectId),
    (caller, index): (ObjectId, u32),
    make: impl FnOnce(InterruptSource) -> Result<ObjectId, AxiomError>,
) -> Result<(), CreateError> {
    let not_running = CreateError::Use(UseError::NotRunning);
    with_assigned((address, object), |entry, _| {
        entry.check_driver(caller).map_err(CreateError::Use)?;
        let mut table = entry.message_table().map_err(|_| not_running)?;
        entry
            .interrupts
            .create((&mut table, index), make)
            .map_err(CreateError::Interrupt)
    })
    .unwrap_or(Err(not_running))
}

/// Takes note that the interrupt object `interrupt` of the device `object` goes, in the
/// hold of `OBJECTS` that frees it. If the device is still running for the same object,
/// the entry is masked.
pub(crate) fn close_interrupt(address: pci::Address, object: ObjectId, interrupt: ObjectId) {
    with_assigned((address, object), |entry, _| {
        if entry.state_of(object) == DeviceState::Running {
            entry.interrupts.close(interrupt);
        }
    });
}

/// Why a driver cannot pin memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PinError {
    Use(UseError),
    /// Something about the memory itself.
    Memory(AxiomError),
    /// A limit of the device.
    NoRoom,
}

/// Checks whether `caller`, the driver of the device `object`, can pin `pages` more pages.
/// `check` looks at the memory, after the checks of the device and before its limits. It
/// runs under the `PCI` lock, in a hold of `OBJECTS`.
pub(crate) fn check_pin(
    (address, object): (pci::Address, ObjectId),
    (caller, pages): (ObjectId, u64),
    check: impl FnOnce() -> Result<(), AxiomError>,
) -> Result<(), PinError> {
    with_assigned((address, object), |entry, _| {
        entry.check_driver(caller).map_err(PinError::Use)?;
        check().map_err(PinError::Memory)?;
        if !entry.pins.has_room(pages) {
            return Err(PinError::NoRoom);
        }
        Ok(())
    })
    .unwrap_or(Err(PinError::Use(UseError::NotRunning)))
}

/// Keeps `pin`, with its reference, until the device `object` has been reset. The caller
/// has passed [`check_pin`] in the same hold of `OBJECTS`.
///
/// # Panics
///
/// If the device is not running for this object. Nobody would release the pin then.
pub(crate) fn pin((address, object): (pci::Address, ObjectId), pin: Pin) {
    let is_kept = with_assigned((address, object), |entry, _| {
        assert_eq!(
            entry.state_of(object),
            DeviceState::Running,
            "a device that is not running gets a pin (D14)"
        );
        entry.pins.add(pin);
    });
    assert!(
        is_kept.is_some(),
        "a device that is not running gets a pin (D14)"
    );
}

/// Takes one pin from a function whose reset is confirmed and whose fence is over, in the
/// hold of `OBJECTS` that drops its reference. `None` if it has none, and while the device
/// can still write.
pub(crate) fn take_pin(address: pci::Address) -> Option<Pin> {
    let mut registry = PCI.lock();
    let entry = entry_in(&mut registry, address)?;
    let Owner::Device(Assignment { reset, stage, .. }) = &entry.owner else {
        return None;
    };
    if !stage.is_in_reset() || reset.end() != Some(Ok(())) {
        return None;
    }

    let pin = entry.pins.take()?;
    #[cfg(feature = "device-hooks")]
    if entry.pins.is_empty() {
        hooks::note(hooks::Event::Unpinned);
    }
    Some(pin)
}

/// Walks every PCI entry's pins and detached device work under `OBJECTS` -> `PCI`,
/// returning total pinned bytes derived from the pin records.
#[cfg(feature = "job-recount")]
pub(crate) fn recount_devices(arena: &crate::objects::ObjectArena) -> usize {
    use job_accounting::Usage;

    let registry = PCI.lock();
    let Some(registry) = registry.as_ref() else {
        return 0;
    };

    let mut pinned_bytes = 0usize;
    for entry in &registry.entries {
        for pin in entry.pins.iter() {
            let memory = arena
                .get(pin.memory)
                .ok()
                .and_then(|object| object.as_memory().ok())
                .unwrap_or_else(|| panic!("a pin lost its memory object (D14)"));
            assert!(
                memory.pages().is_some(),
                "a pin names non-anonymous memory (D14)"
            );
            let bytes = memory::to_usize(pin.pages) * memory::frame::FRAME_BYTES;
            assert_eq!(
                pin.charge.usage(),
                Usage::pinned(bytes),
                "a pin's charge differs from its pinned pages"
            );
            pinned_bytes = pinned_bytes
                .checked_add(bytes)
                .unwrap_or_else(|| panic!("pinned bytes fit"));
        }

        if let Owner::Device(assignment) = &entry.owner {
            match assignment.stage {
                Stage::Stopping {
                    has_reference: true,
                } => {
                    assert!(
                        arena
                            .get(assignment.object)
                            .ok()
                            .and_then(|object| object.as_device().ok())
                            .is_some(),
                        "a stopping device lost its detached object"
                    );
                    assert_eq!(
                        arena.references(assignment.object),
                        Ok(1),
                        "a detached stopping device must keep one reference"
                    );
                }
                Stage::Preparing
                | Stage::Ready
                | Stage::Running { .. }
                | Stage::Stopping {
                    has_reference: false,
                } => {
                    assert!(
                        arena
                            .get(assignment.object)
                            .ok()
                            .and_then(|object| object.as_device().ok())
                            .is_some(),
                        "an active device assignment lost its object"
                    );
                }
                Stage::Stuck => {}
            }
        }

        if let Some(withdrawal) = entry.withdrawal {
            assert!(
                matches!(
                    &entry.owner,
                    Owner::Device(Assignment {
                        object,
                        stage: Stage::Stopping { .. },
                        ..
                    }) if *object == withdrawal.object
                ),
                "a device withdrawal outlived its stopping assignment"
            );
        }
    }
    pinned_bytes
}

/// The source of an entry that has a vector, and whether the entry is masked in the table,
/// which answers while the device runs (test kernels).
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-negative",
    feature = "test-udev-set"
))]
pub(crate) fn interrupt_entry(
    address: pci::Address,
    entry: u16,
) -> Option<(InterruptSource, bool)> {
    let mut registry = PCI.lock();
    let function = entry_in(&mut registry, address)?;
    let source = function.interrupts.source(entry)?;
    Some((source, function.message_table().ok()?.is_masked(entry)))
}

/// Why a driver does not get registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegistersError {
    Use(UseError),
    Refused(PageRefusal),
}

/// The physical range of whole pages of a BAR, for `caller`, the driver of the
/// device `object`. `bar` is the function times 256 plus the number of the BAR.
pub(crate) fn registers(
    (address, object): (pci::Address, ObjectId),
    caller: ObjectId,
    (bar, offset, length): (u32, u64, u64),
) -> Result<Range<u64>, RegistersError> {
    let mut registry = PCI.lock();
    let not_running = RegistersError::Use(UseError::NotRunning);
    let registry = registry.as_mut().ok_or(not_running)?;
    let entry = find(&mut registry.entries, address).map_err(|_| not_running)?;
    entry.assigned_to(object).ok_or(not_running)?;
    entry.check_driver(caller).map_err(RegistersError::Use)?;

    // A device is one function until the kernel can assign several, so a number
    // above 255 names no BAR of it.
    let bar = u8::try_from(bar).map_err(|_| RegistersError::Refused(PageRefusal::NoBar))?;
    let request = PageRequest {
        bar,
        offset,
        length,
    };
    let survey = entry.survey;
    registry
        .check_pages(&survey, request)
        .map_err(RegistersError::Refused)
}

/// Why a driver does not get an I/O BAR.
#[derive(Clone, Copy)]
pub(crate) enum PortsError {
    Use(UseError),
    Refused(PortRefusal),
}

#[cfg(feature = "test-udev-negative")]
pub(crate) static HIDE_FIRMWARE_PORTS: AtomicBool = AtomicBool::new(false);

/// Checks one I/O BAR for the running assignment, using the boot survey.
pub(crate) fn ports(
    (address, object): (pci::Address, ObjectId),
    caller: ObjectId,
    bar: u32,
) -> Result<Range<u32>, PortsError> {
    let mut registry = PCI.lock();
    let not_running = PortsError::Use(UseError::NotRunning);
    let registry = registry.as_mut().ok_or(not_running)?;
    let entry = find(&mut registry.entries, address).map_err(|_| not_running)?;
    let decoding = entry.assigned_to(object).ok_or(not_running)?.decoding;
    entry.check_driver(caller).map_err(PortsError::Use)?;

    let bar = u8::try_from(bar).map_err(|_| PortsError::Refused(PortRefusal::NoBar))?;
    let survey = entry.survey;
    let platform = registry.platform(());
    #[cfg(feature = "test-udev-negative")]
    let platform = Platform {
        ports: if HIDE_FIRMWARE_PORTS.load(Ordering::Relaxed) {
            None
        } else {
            platform.ports
        },
        ..platform
    };
    let ports = pci::check_ports(&survey, bar, platform).map_err(PortsError::Refused)?;
    if !decoding.ports() {
        // Even a good BAR stays off when another I/O BAR of this function
        // prevents device_start from enabling I/O decoding.
        return Err(PortsError::Refused(PortRefusal::Range));
    }

    Ok(ports)
}

/// Turns bus mastering off in every assigned device, also in one that is stuck,
/// so that none of them writes to memory while the machine restarts. The devices
/// of the kernel stay as they are, and so does one that needs the silence of its
/// reset, which has turned bus mastering off already. A device whose reset has not
/// begun can still have it on from the firmware.
///
/// For the thread that restarts the machine, which holds no lock and does not give
/// up the CPU before that. It takes `PCI`, so it cannot run after a halt of other
/// CPUs that can hold it (ADR 0062).
#[cfg(feature = "test-udev-stop")]
pub(crate) fn quiet_assigned() {
    let _held = PCI.lock();
    quiet_assigned_for_reboot();
}

/// Runs after the stop protocol sends an NMI to each peer that needs one.
/// A halted CPU may still own PCI, so read the published decisions. Each config
/// access selects its own address. The command read-back checks the write.
pub(crate) fn quiet_assigned_for_reboot() {
    let mut config = ConfigAccess;
    for entry in published() {
        if entry.quiet_on_reboot.load(Ordering::Acquire) {
            pci::stop_bus_master_for_reboot(&mut config, entry.function.address);
        }
    }
}

#[cfg(feature = "device-hooks")]
pub(super) fn will_quiet_on_reboot(address: pci::Address) -> bool {
    published()
        .iter()
        .find(|entry| entry.function.address == address)
        .is_some_and(|entry| entry.quiet_on_reboot.load(Ordering::Acquire))
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn hold_pci_for_cpu_start(f: impl FnOnce()) {
    let _held = PCI.lock();
    f();
}

#[cfg(any(feature = "test-udev-restart", feature = "test-cpu-start"))]
pub(crate) fn published_state(address: pci::Address) -> Option<DeviceState> {
    published()
        .iter()
        .find(|entry| entry.function.address == address)?
        .state(None)
}

/// What the end of a reset leaves to do for the device object.
#[derive(Debug)]
pub(crate) struct Settled {
    pub object: ObjectId,
    /// The object has lost its last handle, and the caller drops the reference
    /// of that one.
    pub has_reference: bool,
    pub result: Result<(), ResetError>,
}

/// Lets the device leave its reset, if that has ended, in the hold of `OBJECTS`
/// that wakes those who wait for it. In a teardown this is the last step, after
/// which the function is free or stuck. The vectors come back in it, also those of an
/// assignment before that left the device stuck. While the device has a pin
/// ([`take_pin`]), or the CPU still has a message of a vector to take, the device stays as
/// it is, and the kernel thread comes again.
pub(crate) fn settle(address: pci::Address) -> Option<Settled> {
    let mut registry = PCI.lock();
    let entry = entry_in(&mut registry, address)?;
    let Owner::Device(assignment) = &mut entry.owner else {
        return None;
    };
    let has_reference = match assignment.stage {
        Stage::Preparing => false,
        Stage::Stopping { has_reference } => has_reference,
        Stage::Ready | Stage::Running { .. } | Stage::Stuck => return None,
    };
    let settled = Settled {
        object: assignment.object,
        has_reference,
        result: assignment.reset.end()?,
    };
    if settled.result.is_ok() && !(entry.pins.is_empty() && entry.interrupts.release()) {
        return None;
    }

    if settled.result.is_err() {
        assignment.stage = Stage::Stuck;
    } else if assignment.stage == Stage::Preparing {
        assignment.stage = Stage::Ready;
    } else {
        entry.owner = Owner::Nobody;
        #[cfg(feature = "device-hooks")]
        hooks::note(hooks::Event::Released);
    }
    entry.publish();
    Some(settled)
}

/// The withdrawal of the registers of a function, if it is not over.
pub(crate) fn withdrawal(address: pci::Address) -> Option<Withdrawal> {
    let mut registry = PCI.lock();
    let entry = entry_in(&mut registry, address)?;
    entry.withdrawal
}

/// Stores how far the withdrawal is, in the hold of `OBJECTS` that has done a step
/// of it. With `None` the reset can begin.
pub(crate) fn set_withdrawal(address: pci::Address, next: Option<Withdrawal>) {
    let mut registry = PCI.lock();
    if let Some(entry) = entry_in(&mut registry, address)
        && matches!(entry.owner, Owner::Device(_))
    {
        entry.withdrawal = next;
        #[cfg(feature = "device-hooks")]
        if next.is_none() {
            hooks::note(hooks::Event::Withdrawn);
        }
    }
}

/// Whether the teardown or the reset of any device has something to do now.
pub(crate) fn has_due_reset() -> bool {
    let now = crate::scheduler::clock::ticks();
    #[cfg(feature = "device-hooks")]
    let held = hooks::HOLD.load(Ordering::Relaxed);

    published().iter().any(|entry| {
        let due = entry.reset_due.load(Ordering::Acquire);
        if due == RESET_FINISHED {
            return true;
        }
        #[cfg(feature = "device-hooks")]
        if held {
            return false;
        }
        due <= now
    })
}

/// The functions whose teardown or reset has something to do now. The lock is taken for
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

/// Does one short step of the reset of a function. `None` if there is none, or if
/// the driver can still have registers of the device.
/// The state of the device stays until [`settle`].
pub(crate) fn step_reset(address: pci::Address) -> Option<Progress> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut()?;
    let entry = find(&mut registry.entries, address).ok()?;
    let Owner::Device(Assignment { reset, stage, .. }) = &mut entry.owner else {
        return None;
    };

    if !stage.is_in_reset() || entry.withdrawal.is_some() {
        return None;
    }

    if reset.starts_reset() {
        // The reboot path must leave the function alone even if it stops
        // this CPU immediately after the write that initiates the reset.
        // Complete publication before the subsequent port I/O.
        entry
            .published
            .quiet_on_reboot
            .store(false, Ordering::SeqCst);
    }
    let result = reset.step(&mut registry.config);
    entry.publish();
    Some(result)
}

/// The state of the device `object`, which had this function.
pub(crate) fn state(address: pci::Address, object: ObjectId) -> DeviceState {
    #[cfg(feature = "device-hooks")]
    hooks::LOOKS.fetch_add(1, Ordering::Relaxed);
    published()
        .iter()
        .find(|entry| entry.function.address == address)
        .and_then(|entry| entry.state(Some(object)))
        .unwrap_or(DeviceState::Ended)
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
        // A later object has what an ended one left.
        pinned: if state == DeviceState::Ended {
            0
        } else {
            entry.pins.pages()
        },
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
        entry.publish();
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
#[cfg(feature = "test-device-reset")]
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
        .map(|_| ())
}

/// The physical range of whole pages of a BAR of a function that nobody owns, if a
/// driver can have them (test kernels).
#[cfg(feature = "test-device-reset")]
pub(crate) fn check_pages(
    address: pci::Address,
    request: PageRequest,
) -> Result<Range<u64>, Refusal<PageRefusal>> {
    check(address, |survey, registry| {
        registry.check_pages(survey, request)
    })
}

/// The ports of an I/O BAR, if a program can have them.
#[cfg(feature = "test-device-reset")]
pub(crate) fn check_ports(
    address: pci::Address,
    index: u8,
) -> Result<Range<u32>, Refusal<PortRefusal>> {
    check(address, |survey, registry| {
        pci::check_ports(survey, index, registry.platform(()))
    })
}

/// The end of the physical addresses of the CPU.
fn physical_end() -> u64 {
    #[cfg(feature = "device-hooks")]
    if hooks::NO_ADDRESSES.load(Ordering::Relaxed) {
        return 0;
    }
    arch::paging::physical_end()
}

impl Registry {
    /// The physical range of whole pages of a BAR of the function that `survey`
    /// describes, if a driver can have them.
    fn check_pages(
        &self,
        survey: &Survey,
        request: PageRequest,
    ) -> Result<Range<u64>, PageRefusal> {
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
        pci::check_pages(survey, request, self.platform(memory.chain(screen)))
    }

    fn platform<M>(&self, memory: M) -> Platform<'_, impl Iterator<Item = &Survey>, M> {
        let ranges = arch::firmware_ranges();
        Platform {
            functions: self.surveys(),
            memory,
            controllers: ranges.controllers.as_deref(),
            ports: ranges.ports.as_deref(),
            physical_end: physical_end(),
        }
    }

    fn surveys(&self) -> impl Iterator<Item = &Survey> {
        self.entries.iter().map(|entry| &entry.survey)
    }
}
