//! Kernel-owned PCI message setup under the configuration lock.

use pci::{
    BarRegion, Mask, Message, MessageCapabilities, MessageError, Msi, Msix, MsixSetup, MsixTable,
};

use crate::arch::{self, InterruptMessage, MessageInterrupt, MessageInterruptError};
use crate::memory::MemoryError;
use crate::memory::frame::FRAME_SIZE;
use crate::memory::mmio::{self, MmioRegion};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupError {
    PciUnavailable,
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
    Msix {
        capability: Msix,
        table: Region,
        pending: Region,
    },
}

/// A device's active message source. Disabling it consumes this handle but
/// leaves the vector reserved so a message already in flight remains valid.
pub(crate) struct DeviceInterrupt {
    binding: MessageInterrupt,
    source: Source,
}

impl DeviceInterrupt {
    pub(crate) fn deliveries(&self) -> u64 {
        self.binding.deliveries()
    }

    pub(crate) fn set_masked(&mut self, mask: Mask) -> Result<(), SetupError> {
        super::with_config(|config| match &mut self.source {
            Source::Msi(msi) => msi.set_masked(config, mask),
            Source::Msix {
                capability, table, ..
            } => match mask {
                Mask::Masked => capability.mask_entry(table, 0),
                Mask::Unmasked => capability.unmask_entry(table, 0),
            },
        })
        .ok_or(SetupError::PciUnavailable)?
        .map_err(SetupError::Pci)
    }

    #[cfg(feature = "test-apic")]
    pub(crate) fn pending(&mut self) -> Result<bool, SetupError> {
        super::with_config(|_| match &mut self.source {
            Source::Msi(_) => Err(MessageError::MaskUnsupported),
            Source::Msix {
                capability,
                pending,
                ..
            } => capability.pending(pending, 0),
        })
        .ok_or(SetupError::PciUnavailable)?
        .map_err(SetupError::Pci)
    }

    pub(crate) fn disable(mut self) -> Result<MessageInterrupt, SetupError> {
        super::with_config(|config| match &mut self.source {
            Source::Msi(msi) => msi.disable(config),
            Source::Msix {
                capability, table, ..
            } => capability.disable(config, table),
        })
        .ok_or(SetupError::PciUnavailable)?;

        Ok(self.binding)
    }
}

/// Binds and enables one message for a PCI endpoint. The caller owns the
/// endpoint exclusively, has quiesced its device-specific sources and DMA,
/// and keeps them quiet until this returns successfully.
pub(crate) fn enable(function: pci::Function, mode: Mode) -> Result<DeviceInterrupt, SetupError> {
    super::with_config(|config| {
        let capabilities = MessageCapabilities::read(config, function).map_err(SetupError::Pci)?;
        let binding = arch::message_interrupt().map_err(SetupError::Bind)?;
        capabilities.quiet(config);

        let InterruptMessage { address, data } = binding.message();
        let message = Message { address, data };
        let source = match mode {
            Mode::Msi => {
                let capability = capabilities.msi.ok_or(SetupError::MissingCapability)?;
                capability
                    .enable(config, message)
                    .map_err(SetupError::Pci)?;
                Source::Msi(capability)
            }
            Mode::Msix => {
                let capability = capabilities.msix.ok_or(SetupError::MissingCapability)?;
                let layout = capability.layout(config).map_err(SetupError::Pci)?;
                let mut table = Region::map(layout.table).map_err(SetupError::Memory)?;
                let pending = Region::map(layout.pending).map_err(SetupError::Memory)?;
                capability
                    .enable(MsixSetup {
                        config,
                        table: &mut table,
                        message,
                    })
                    .map_err(SetupError::Pci)?;
                Source::Msix {
                    capability,
                    table,
                    pending,
                }
            }
        };

        Ok(DeviceInterrupt { binding, source })
    })
    .ok_or(SetupError::PciUnavailable)?
}

struct Region(MmioRegion);

impl Region {
    fn map(region: BarRegion) -> Result<Self, MemoryError> {
        let page = region.physical & !(FRAME_SIZE - 1);
        let offset = region.physical - page;
        let len = offset + region.bytes as u64;

        mmio::map(page, len)?
            .region(offset, region.bytes)
            .map(Self)
            .ok_or(MemoryError::NotDeviceMemory)
    }
}

impl MsixTable for Region {
    fn read32(&mut self, offset: usize) -> u32 {
        self.0.read32(offset)
    }

    fn write32(&mut self, offset: usize, value: u32) {
        self.0.write32(offset, value);
    }
}

#[cfg(feature = "test-apic")]
pub(crate) fn map_test_registers(
    function: pci::Function,
    bytes: usize,
) -> Result<MmioRegion, SetupError> {
    super::with_config(|config| {
        let addr = function.address;
        let pci::Bar::Memory { base, size, .. } =
            pci::bar(config, addr, 0).map_err(|error| SetupError::Pci(MessageError::Bar(error)))?
        else {
            return Err(SetupError::Pci(MessageError::InvalidBarRegion));
        };
        if base == 0 || bytes as u64 > size {
            return Err(SetupError::Pci(MessageError::InvalidBarRegion));
        }

        let bits = pci::command(config, addr);
        pci::set_command(
            config,
            addr,
            bits | pci::COMMAND_MEMORY | pci::COMMAND_INTX_DISABLE,
        );
        Region::map(BarRegion {
            physical: base,
            bytes,
        })
        .map(|region| region.0)
        .map_err(SetupError::Memory)
    })
    .ok_or(SetupError::PciUnavailable)?
}
