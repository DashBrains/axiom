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

enum Capability {
    Msi(Msi),
    Msix(Msix),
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

    /// A message already in flight may still arrive after masking returns.
    pub(crate) fn set_masked(&mut self, mask: Mask) -> Result<(), SetupError> {
        let result = match &mut self.source {
            Source::Msi(msi) => super::with_config(|config| msi.set_masked(config, mask))
                .ok_or(SetupError::PciUnavailable)?,
            Source::Msix {
                capability, table, ..
            } => match mask {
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
            Source::Msix {
                capability,
                pending,
                ..
            } => capability.pending(pending, 0),
        };
        result.map_err(SetupError::Pci)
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
/// and keeps them quiet until this returns successfully. On refusal, an
/// endpoint's INTx and bus mastering stay off.
pub(crate) fn enable(function: pci::Function, mode: Mode) -> Result<DeviceInterrupt, SetupError> {
    super::with_config(|config| {
        let capabilities = MessageCapabilities::quiet(config, function).map_err(SetupError::Pci)?;
        let capability = match mode {
            Mode::Msi => capabilities.msi.map(Capability::Msi),
            Mode::Msix => capabilities.msix.map(Capability::Msix),
        }
        .ok_or(SetupError::MissingCapability)?;
        let binding = arch::message_interrupt().map_err(SetupError::Bind)?;

        let InterruptMessage { address, data } = binding.message();
        let message = Message { address, data };
        let source = match capability {
            Capability::Msi(capability) => {
                capability
                    .enable(config, message)
                    .map_err(SetupError::Pci)?;
                Source::Msi(capability)
            }
            Capability::Msix(capability) => {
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
pub(crate) fn verify_missing_msix_leaves_endpoint_quiet(function: pci::Function) {
    let address = function.address;
    let command_bits = pci::COMMAND_BUS_MASTER | pci::COMMAND_INTX_DISABLE;

    // EDU has no DMA request running. Write the opposite command bits so
    // the test can see whether a refusal changes each one.
    let before = super::with_config(|config| {
        let bits = pci::command(config, address);
        pci::set_command(
            config,
            address,
            (bits & !command_bits) | pci::COMMAND_BUS_MASTER,
        );
        pci::command(config, address) & command_bits
    });
    assert_eq!(before, Some(pci::COMMAND_BUS_MASTER));
    assert!(matches!(
        enable(function, Mode::Msix),
        Err(SetupError::MissingCapability)
    ));

    let after = super::with_config(|config| pci::command(config, address) & command_bits);
    assert_eq!(
        after,
        Some(pci::COMMAND_INTX_DISABLE),
        "EDU MSI-X refusal did not quiet the PCI command register"
    );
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
