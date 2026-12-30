//! Kernel-owned PCI message setup under the configuration lock.

use core::ops::Range;

use pci::{
    BarRegion, Mask, Message, MessageCapabilities, MessageError, Msi, Msix, MsixSetup, MsixTable,
    Survey,
};

use super::registry::{self, Owner, OwnerError};
use crate::arch::{self, InterruptMessage, MessageInterrupt, MessageInterruptError};
use crate::memory::MemoryError;
use crate::memory::mmio::{self, MmioRange, MmioRegion};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupError {
    /// The kernel has not claimed the function.
    Owner(OwnerError),
    MissingCapability,
    Bind(MessageInterruptError),
    Pci(MessageError),
    Memory(MemoryError),
}

/// Selects the message capability the device owner intends to use.
pub(crate) enum Mode {
    Msi,
    Msix,
}

enum Source {
    Msi(Msi),
    Msix(MessageTable),
}

/// The mapped pages of the MSI-X table and the pending bits of one function.
/// The registry keeps them, each from the moment that it is made, so a setup
/// that fails after the first one leaves nothing that a later one maps again.
#[derive(Default)]
pub(super) struct MessageMaps {
    table: Option<Pages>,
    /// Pages of the pending bits alone. If they share one with the table,
    /// `table` holds both.
    pending: Option<Pages>,
}

impl MessageMaps {
    fn message_table(&mut self, survey: &Survey) -> Result<MessageTable, SetupError> {
        let unusable = SetupError::Pci(MessageError::InvalidBarRegion);
        let (capability, layout) = survey.msix().ok_or(unusable)?;
        let [table_pages, pending_pages] = layout.pages().ok_or(unusable)?;

        let shares_pages = table_pages == pending_pages;
        let table = Pages::map_once(&mut self.table, table_pages)?;
        let pending = if shares_pages {
            table
        } else {
            Pages::map_once(&mut self.pending, pending_pages)?
        };
        Ok(MessageTable {
            capability,
            table: table.region(layout.table)?,
            pending: pending.region(layout.pending)?,
        })
    }
}

/// Mapped pages of device memory.
#[derive(Clone, Copy)]
struct Pages {
    physical: u64,
    mapping: MmioRange,
}

impl Pages {
    fn map(range: Range<u64>) -> Result<Self, SetupError> {
        let mapping =
            mmio::map(range.start, range.end - range.start).map_err(SetupError::Memory)?;
        Ok(Self {
            physical: range.start,
            mapping,
        })
    }

    /// The pages in `slot`, which are always the same for one function. Maps
    /// them if that did not happen yet.
    fn map_once(slot: &mut Option<Self>, range: Range<u64>) -> Result<Self, SetupError> {
        match slot {
            Some(pages) => Ok(*pages),
            None => Ok(*slot.insert(Self::map(range)?)),
        }
    }

    fn region(&self, region: BarRegion) -> Result<Region, SetupError> {
        region
            .physical
            .checked_sub(self.physical)
            .and_then(|offset| self.mapping.region(offset, region.bytes))
            .map(Region)
            .ok_or(SetupError::Memory(MemoryError::NotDeviceMemory))
    }
}

/// The MSI-X table and pending bits of one function.
#[derive(Clone, Copy)]
struct MessageTable {
    capability: Msix,
    table: Region,
    pending: Region,
}

/// A device's active message source. Disabling it consumes this handle but
/// leaves the vector reserved so a message already in flight remains valid.
pub(crate) struct DeviceInterrupt {
    address: pci::Address,
    binding: MessageInterrupt,
    source: Source,
}

impl DeviceInterrupt {
    pub(crate) fn deliveries(&self) -> u64 {
        self.binding.deliveries()
    }

    /// A message already in flight may still arrive after masking returns.
    pub(crate) fn set_masked(&mut self, mask: Mask) -> Result<(), SetupError> {
        let result = match &mut self.source {
            Source::Msi(msi) => registry::with_device(self.address, Owner::Kernel, |device| {
                msi.set_masked(device.config, mask)
            })
            .map_err(SetupError::Owner)?,
            Source::Msix(MessageTable {
                capability, table, ..
            }) => match mask {
                Mask::Masked => capability.mask_entry(table, 0),
                Mask::Unmasked => capability.unmask_entry(table, 0),
            },
        };
        result.map_err(SetupError::Pci)
    }

    #[cfg(feature = "test-apic")]
    pub(crate) fn pending(&mut self) -> Result<bool, SetupError> {
        let result = match &mut self.source {
            Source::Msi(_) => Err(MessageError::MaskUnsupported),
            Source::Msix(MessageTable {
                capability,
                pending,
                ..
            }) => capability.pending(pending, 0),
        };
        result.map_err(SetupError::Pci)
    }

    pub(crate) fn disable(mut self) -> Result<MessageInterrupt, SetupError> {
        registry::with_device(self.address, Owner::Kernel, |device| {
            match &mut self.source {
                Source::Msi(msi) => msi.disable(device.config),
                Source::Msix(MessageTable {
                    capability, table, ..
                }) => capability.disable(device.config, table),
            }
        })
        .map_err(SetupError::Owner)?;

        Ok(self.binding)
    }
}

/// Binds and enables one message for a PCI endpoint that the kernel has
/// claimed. The caller has quiesced its device-specific sources and DMA,
/// and keeps them quiet until this returns successfully. On refusal, an
/// endpoint's INTx and bus mastering stay off.
pub(crate) fn enable(address: pci::Address, mode: Mode) -> Result<DeviceInterrupt, SetupError> {
    registry::with_device(address, Owner::Kernel, |device| {
        let config = device.config;
        let capabilities =
            MessageCapabilities::quiet(config, device.survey.function).map_err(SetupError::Pci)?;
        let mut source = match mode {
            Mode::Msi => Source::Msi(capabilities.msi.ok_or(SetupError::MissingCapability)?),
            Mode::Msix => {
                capabilities.msix.ok_or(SetupError::MissingCapability)?;
                Source::Msix(device.message_maps.message_table(device.survey)?)
            }
        };
        let binding = arch::message_interrupt().map_err(SetupError::Bind)?;

        let InterruptMessage { address: to, data } = binding.message();
        let message = Message { address: to, data };
        match &mut source {
            Source::Msi(capability) => capability.enable(config, message),
            Source::Msix(MessageTable {
                capability, table, ..
            }) => capability.enable(MsixSetup {
                config,
                table,
                message,
            }),
        }
        .map_err(SetupError::Pci)?;

        Ok(DeviceInterrupt {
            address,
            binding,
            source,
        })
    })
    .map_err(SetupError::Owner)?
}

#[derive(Clone, Copy)]
struct Region(MmioRegion);

impl MsixTable for Region {
    fn read32(&mut self, offset: usize) -> u32 {
        self.0.read32(offset)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        self.0.write32(offset, value);
    }
}

#[cfg(feature = "test-apic")]
pub(crate) fn verify_missing_msix_leaves_endpoint_quiet(address: pci::Address) {
    let command_bits = pci::COMMAND_BUS_MASTER | pci::COMMAND_INTX_DISABLE;

    // EDU has no DMA request running. Write the opposite command bits so
    // the test can see whether a refusal changes each one.
    let before = registry::with_device(address, Owner::Kernel, |device| {
        let config = device.config;
        let bits = pci::command(config, address);
        pci::set_command(
            config,
            address,
            (bits & !command_bits) | pci::COMMAND_BUS_MASTER,
        );
        pci::command(config, address) & command_bits
    });
    assert_eq!(before, Ok(pci::COMMAND_BUS_MASTER));
    assert!(matches!(
        enable(address, Mode::Msix),
        Err(SetupError::MissingCapability)
    ));

    let after = registry::with_device(address, Owner::Kernel, |device| {
        pci::command(device.config, address) & command_bits
    });
    assert_eq!(
        after,
        Ok(pci::COMMAND_INTX_DISABLE),
        "EDU MSI-X refusal did not quiet the PCI command register"
    );
}

/// Claims the function and maps its first BAR (test kernels).
#[cfg(feature = "test-apic")]
pub(crate) fn map_test_registers(
    function: pci::Function,
    bytes: usize,
) -> Result<MmioRegion, SetupError> {
    let address = function.address;
    registry::claim(address).map_err(SetupError::Owner)?;
    registry::with_device(address, Owner::Kernel, |device| {
        let bar = device.survey.bars.get(0);
        let Ok(pci::Bar::Memory { base, size, .. }) = bar else {
            return Err(SetupError::Pci(MessageError::InvalidBarRegion));
        };
        if base == 0 || bytes as u64 > size {
            return Err(SetupError::Pci(MessageError::InvalidBarRegion));
        }

        let bits = pci::command(device.config, address);
        pci::set_command(
            device.config,
            address,
            bits | pci::COMMAND_MEMORY | pci::COMMAND_INTX_DISABLE,
        );
        mmio::map(base, bytes as u64)
            .map_err(SetupError::Memory)?
            .region(0, bytes)
            .ok_or(SetupError::Memory(MemoryError::NotDeviceMemory))
    })
    .map_err(SetupError::Owner)?
}
