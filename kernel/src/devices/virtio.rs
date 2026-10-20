//! Kernel glue shared by the VirtIO drivers (M13, M19; ADR 0016, ADR 0022):
//! MMIO register regions, the capability walk that maps them, and the
//! drivers' DMA pages. The device logic is in `virtio-core` and the device
//! crates.

use pci::ConfigSpace;
use virtio_core::{CAP_COMMON, CAP_DEVICE, CAP_NOTIFY, Capability, DmaPage, Regions, Registers};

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
    /// A required VirtIO capability is missing or malformed.
    Capability,
    /// A BAR could not be decoded, is not memory, or a region lies outside
    /// it.
    Bar,
    Memory(MemoryError),
}

/// Enables the function and maps the regions its VirtIO capabilities name;
/// the device-specific region must hold `device_config` bytes.
pub(crate) fn regions(
    config: &mut crate::arch::PciConfig,
    address: pci::Address,
    device_config: usize,
) -> Result<Regions<Region>, SetupError> {
    let command = pci::command(config, address);
    pci::set_command(
        config,
        address,
        (command | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER | pci::COMMAND_INTX_DISABLE)
            & !pci::COMMAND_IO,
    );
    let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
    let count = pci::capabilities(config, address, &mut list);
    let mut found: [Option<Capability>; 5] = [None; 5];
    for capability in list.iter().take(count).filter(|c| c.id == CAP_VENDOR) {
        // The structure is 20 bytes; it must fit in configuration space.
        if usize::from(capability.offset) + 20 > 256 {
            continue;
        }
        let dwords: [u32; 5] = core::array::from_fn(|i| {
            config.read32(address.register(capability.offset + 4 * i as u8))
        });
        if let Some(parsed) = Capability::parse(dwords)
            && let Some(slot) = found.get_mut(usize::from(parsed.cfg_type))
            && slot.is_none()
        {
            *slot = Some(parsed);
        }
    }
    let [Some(common), Some(notify), Some(device)] = [CAP_COMMON, CAP_NOTIFY, CAP_DEVICE]
        .map(|kind| found.get(usize::from(kind)).copied().flatten())
    else {
        return Err(SetupError::Capability);
    };
    let mut mapped: [Option<(MmioRange, u64)>; pci::BAR_COUNT as usize] = [None; 6];
    let mut region = |capability: Capability, minimum: usize| -> Result<Region, SetupError> {
        let slot = mapped
            .get_mut(usize::from(capability.bar))
            .ok_or(SetupError::Bar)?;
        if slot.is_none() {
            let pci::Bar::Memory { base, size, .. } =
                pci::bar(config, address, capability.bar).map_err(|_| SetupError::Bar)?
            else {
                return Err(SetupError::Bar);
            };
            let range = mmio::map(base, size).map_err(SetupError::Memory)?;
            *slot = Some((range, size));
        }
        let (range, size) = slot.ok_or(SetupError::Bar)?;
        let (offset, len) = capability.region_in(size, minimum).ok_or(SetupError::Bar)?;
        range.region(offset, len).map(Region).ok_or(SetupError::Bar)
    };
    Ok(Regions {
        common: region(common, virtio_core::common::LENGTH)?,
        notify: region(notify, 2)?,
        notify_multiplier: notify.notify_multiplier,
        device: region(device, device_config)?,
    })
}

/// A permanent DMA page for a driver.
pub(crate) fn dma_page() -> Result<DmaPage, MemoryError> {
    dma::allocate().map(|page| DmaPage {
        virt: core::ptr::with_exposed_provenance_mut(page.virt as usize),
        phys: page.phys,
    })
}
