//! Kernel glue shared by the VirtIO drivers: MMIO register regions, the
//! capability walk that maps them, and the drivers' DMA pages. The device
//! logic is in `virtio-core` and the device crates.

use pci::{ConfigSpace, Survey};
use virtio_core::{CAP_COMMON, CAP_DEVICE, CAP_NOTIFY, Capability, DmaPage, Regions, Registers};

use super::registry::{self, Device, Owner, OwnerError};
use crate::arch::{self, ConfigAccess};
use crate::memory::mmio::{self, MmioRange, MmioRegion};
use crate::memory::{MemoryError, dma};

/// The VirtIO PCI vendor ID.
pub(crate) const VIRTIO_VENDOR: u16 = 0x1af4;
/// PCI vendor-specific capability ID (VirtIO structures).
const CAP_VENDOR: u8 = 0x09;

/// The kernel's view of the device-register regions.
pub(crate) struct Region(MmioRegion);

impl Registers for Region {
    fn read8(&self, offset: usize) -> u8 {
        self.0.read8(offset)
    }
    fn read16(&self, offset: usize) -> u16 {
        self.0.read16(offset)
    }
    fn read32(&self, offset: usize) -> u32 {
        self.0.read32(offset)
    }
    fn write8(&self, offset: usize, value: u8) {
        self.0.write8(offset, value);
    }
    fn write16(&self, offset: usize, value: u16) {
        self.0.write16(offset, value);
    }
    fn write32(&self, offset: usize, value: u32) {
        self.0.write32(offset, value);
    }
    fn size(&self) -> usize {
        self.0.len()
    }
}

/// Why binding failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupError {
    /// The kernel cannot have the function.
    Owner(OwnerError),
    /// A required VirtIO capability is missing or malformed.
    Capability,
    /// A BAR could not be measured, is not memory, or a region lies outside
    /// it.
    Bar,
    Memory(MemoryError),
}

/// Claims the function for a driver of the kernel, maps the regions that its
/// VirtIO capabilities name, and then enables it. The device-specific region
/// must hold `device_config` bytes.
pub(crate) fn claim(
    address: pci::Address,
    device_config: usize,
) -> Result<Regions<Region>, SetupError> {
    registry::claim(address).map_err(SetupError::Owner)?;
    registry::with_device(address, Owner::Kernel, |device| {
        regions(device, device_config)
    })
    .map_err(SetupError::Owner)?
}

fn regions(device: Device<'_>, device_config: usize) -> Result<Regions<Region>, SetupError> {
    let Device { config, survey, .. } = device;
    let address = survey.function.address;
    let found = find_capabilities(config, address);

    let [Some(common), Some(notify), Some(device)] = [CAP_COMMON, CAP_NOTIFY, CAP_DEVICE]
        .map(|kind| found.get(usize::from(kind)).copied().flatten())
    else {
        return Err(SetupError::Capability);
    };

    let mut bars = BarMaps {
        survey,
        mapped: [None; pci::BAR_COUNT as usize],
    };
    let regions = Regions {
        common: bars.region(common, virtio_core::common::LENGTH)?,
        notify: bars.region(notify, 2)?,
        notify_multiplier: notify.notify_multiplier,
        device: bars.region(device, device_config)?,
    };

    enable_function(config, address);
    Ok(regions)
}

/// Enables a function that the kernel has claimed (test kernels).
#[cfg(feature = "test-device-reset")]
pub(super) fn enable(address: pci::Address) -> Result<(), SetupError> {
    registry::with_device(address, Owner::Kernel, |device| {
        enable_function(device.config, address);
    })
    .map_err(SetupError::Owner)
}

/// Turns on memory decoding and bus mastering, and turns off I/O decoding
/// and legacy interrupts.
fn enable_function(config: &mut ConfigAccess, address: pci::Address) {
    let command = pci::command(config, address);
    let enabled =
        (command | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER | pci::COMMAND_INTX_DISABLE)
            & !pci::COMMAND_IO;

    pci::set_command(config, address, enabled);
}

/// The first VirtIO capability of each configuration type, indexed by type.
fn find_capabilities(config: &mut ConfigAccess, address: pci::Address) -> [Option<Capability>; 5] {
    let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
    let count = pci::capabilities(config, address, &mut list);
    let mut found: [Option<Capability>; 5] = [None; 5];

    for capability in list.iter().take(count).filter(|c| c.id == CAP_VENDOR) {
        // The structure is 20 bytes; it must fit in configuration space.
        if usize::from(capability.offset) + 20 > 256 {
            continue;
        }

        let dwords = [0u8, 4, 8, 12, 16]
            .map(|delta| config.read32(address.register(capability.offset + delta)));
        if let Some(parsed) = Capability::parse(dwords)
            && let Some(slot) = found.get_mut(usize::from(parsed.cfg_type))
            && slot.is_none()
        {
            *slot = Some(parsed);
        }
    }

    found
}

/// The BARs of one function that have been mapped so far, each with its
/// size, so several capabilities in one BAR share one mapping.
struct BarMaps<'a> {
    survey: &'a Survey,
    mapped: [Option<(MmioRange, u64)>; pci::BAR_COUNT as usize],
}

impl BarMaps<'_> {
    /// The register region `capability` names, at least `minimum` bytes,
    /// mapping its BAR on first use.
    fn region(&mut self, capability: Capability, minimum: usize) -> Result<Region, SetupError> {
        let slot = self
            .mapped
            .get_mut(usize::from(capability.bar))
            .ok_or(SetupError::Bar)?;

        if slot.is_none() {
            let Ok(pci::Bar::Memory { base, size, .. }) = self.survey.bars.get(capability.bar)
            else {
                return Err(SetupError::Bar);
            };
            let range = mmio::map(base, size).map_err(SetupError::Memory)?;
            *slot = Some((range, size));
        }

        let (range, size) = slot.ok_or(SetupError::Bar)?;
        let (offset, len) = capability.region_in(size, minimum).ok_or(SetupError::Bar)?;

        range.region(offset, len).map(Region).ok_or(SetupError::Bar)
    }
}

/// A permanent DMA page for a driver.
pub(crate) fn dma_page() -> Result<DmaPage, MemoryError> {
    dma::allocate().map(|page| DmaPage {
        virt: arch::pointer_at(page.virt),
        phys: page.phys,
    })
}
