//! The registry: every PCI function that the boot scan found, its one owner,
//! and what the kernel knows of it. See ADR 0060.
//!
//! - **Survey:** the boot reads the settings and measures the BARs of each
//!   function once, before any driver uses one. Drivers, checks, and resets
//!   take the ranges from here and never probe a BAR again.
//! - **Owner:** a driver of the kernel claims its function before it uses it,
//!   and keeps it, also if the setup fails. The function that shows the boot
//!   screen belongs to the kernel from the start.
//!   A reset owns its function too, from its start to its end.
//! - **MSI-X table:** it is mapped at its first use, and that mapping stays
//!   for the life of the kernel.
//! - **Locking:** `PCI` serializes all access to configuration space. It is
//!   taken before `MEMORY` (A6), and no interrupt handler takes it.

use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use pci::{
    GroupRefusal, Occupied, PageRefusal, PageRequest, Platform, PortRefusal, Screen, Survey,
};
use spin::Mutex;

use super::message_interrupts::MessageMaps;
use crate::arch::{self, ConfigAccess};
use crate::boot::MemoryRegionKind;
use crate::console::boot_log;
use crate::memory;

/// Most PCI functions recorded.
pub(crate) const MAX_FUNCTIONS: usize = 128;

static PCI: Mutex<Option<Registry>> = Mutex::new(None);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Nobody,
    Kernel,
    /// A reset is under way.
    Reset,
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
    take(address, Owner::Kernel)
}

/// Gives a function that nobody owns to `owner`.
pub(super) fn take(address: pci::Address, owner: Owner) -> Result<(), OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    if entry.owner != Owner::Nobody {
        return Err(OwnerError::Busy);
    }

    entry.owner = owner;
    Ok(())
}

/// Gives up a function that the kernel has claimed (test kernels).
#[cfg(feature = "test-device-reset")]
pub(crate) fn release(address: pci::Address) -> Result<(), OwnerError> {
    give_up(address, Owner::Kernel)
}

/// Leaves a function that belongs to `owner` without one.
pub(super) fn give_up(address: pci::Address, owner: Owner) -> Result<(), OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    check_owner(entry, owner)?;

    entry.owner = Owner::Nobody;
    Ok(())
}

/// Reads one register of a function, whoever owns it (test kernels).
#[cfg(feature = "test-device-reset")]
pub(crate) fn read_config(address: pci::Address, offset: u8) -> Result<u32, OwnerError> {
    use pci::ConfigSpace;

    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    find(&mut registry.entries, address)?;
    Ok(registry.config.read32(address.register(offset)))
}

/// Runs `f` with a function that has this owner, under the `PCI` lock.
pub(super) fn with_device<R>(
    address: pci::Address,
    owner: Owner,
    f: impl FnOnce(Device<'_>) -> R,
) -> Result<R, OwnerError> {
    let mut registry = PCI.lock();
    let registry = registry.as_mut().ok_or(OwnerError::Unknown)?;
    let entry = find(&mut registry.entries, address)?;
    check_owner(entry, owner)?;

    Ok(f(Device {
        config: &mut registry.config,
        survey: &entry.survey,
        message_maps: &mut entry.message_maps,
    }))
}

fn check_owner(entry: &Entry, owner: Owner) -> Result<(), OwnerError> {
    if entry.owner == owner {
        return Ok(());
    }
    match entry.owner {
        Owner::Nobody => Err(OwnerError::NotClaimed),
        Owner::Kernel | Owner::Reset => Err(OwnerError::Busy),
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
    if entry.owner != Owner::Nobody {
        return Err(Refusal::Owner(OwnerError::Busy));
    }

    let survey = entry.survey;
    check(&survey, registry).map_err(Refusal::Check)
}

/// Whether the function can be given to a program.
#[cfg_attr(
    not(feature = "test-device-reset"),
    expect(dead_code, reason = "no program can get a device yet")
)]
pub(crate) fn check_group(address: pci::Address) -> Result<(), Refusal<GroupRefusal>> {
    check(address, |survey, registry| {
        pci::check_group(survey, registry.scan)
    })
}

/// The physical range of whole pages of a BAR, if a program can have them.
#[cfg_attr(
    not(feature = "test-device-reset"),
    expect(dead_code, reason = "no program can get a device yet")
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
    expect(dead_code, reason = "no program can get a device yet")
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
