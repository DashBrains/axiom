//! The function-level reset of a device that the kernel does not own. The
//! steps are in `pci::Reset`. This module gives them configuration space and
//! the clock.

use pci::{Progress, Reset};

use super::registry::{self, Owner, OwnerError};
use crate::arch;
use crate::scheduler::clock;

const _: () = assert!(
    arch::TICK_HZ == pci::TICKS_PER_SECOND,
    "the reset counts its times in ticks"
);

/// Why a reset cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartError {
    /// The function does not exist, or the kernel owns it.
    Owner(OwnerError),
    /// The function has no reset that the kernel can confirm.
    Unsupported,
}

/// A reset under way. Whoever has it keeps drivers away from the function
/// until it is confirmed, and longer if it fails.
pub(crate) struct DeviceReset {
    address: pci::Address,
    steps: Reset,
    #[cfg(feature = "test-device-reset")]
    is_hidden: bool,
}

impl DeviceReset {
    pub(crate) fn new(address: pci::Address) -> Result<Self, StartError> {
        let steps =
            registry::with_device(address, Owner::Nobody, |device| Reset::new(device.survey))
                .map_err(StartError::Owner)?
                .ok_or(StartError::Unsupported)?;

        Ok(Self {
            address,
            steps,
            #[cfg(feature = "test-device-reset")]
            is_hidden: false,
        })
    }

    /// Does one short step under the `PCI` lock and never waits. The caller
    /// calls again as [`Progress`] says. If the kernel has claimed the
    /// function meanwhile, nothing happens and the reset cannot go on.
    pub(crate) fn step(&mut self) -> Result<Progress, OwnerError> {
        registry::with_device(self.address, Owner::Nobody, |device| {
            #[cfg(feature = "test-device-reset")]
            if self.is_hidden {
                let mut config = hidden::Config::new(device);
                return self.steps.step(&mut config, clock::ticks);
            }

            self.steps.step(device.config, clock::ticks)
        })
    }

    /// Lets the device look as if MSI-X stayed on through the reset (test
    /// kernels). The device itself is reset and loses its BARs.
    #[cfg(feature = "test-device-reset")]
    pub(crate) fn hide_confirmation(&mut self) {
        self.is_hidden = true;
    }
}

#[cfg(feature = "test-device-reset")]
mod hidden {
    use pci::{ConfigSpace, Register};

    use super::super::registry::Device;
    use crate::arch::ConfigAccess;

    const CAP_MSIX: u8 = 0x11;
    const MSIX_ENABLE: u32 = 1 << 31;

    pub(super) struct Config<'a> {
        config: &'a mut ConfigAccess,
        control: Option<Register>,
    }

    impl<'a> Config<'a> {
        pub(super) fn new(device: Device<'a>) -> Self {
            let address = device.survey.function.address;
            let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
            let count = pci::capabilities(device.config, address, &mut list);
            let control = list
                .iter()
                .take(count)
                .find(|capability| capability.id == CAP_MSIX)
                .map(|capability| address.register(capability.offset));
            Self {
                config: device.config,
                control,
            }
        }
    }

    impl ConfigSpace for Config<'_> {
        fn read32(&mut self, register: Register) -> u32 {
            let value = self.config.read32(register);
            if Some(register) == self.control {
                value | MSIX_ENABLE
            } else {
                value
            }
        }

        fn write32(&mut self, register: Register, value: u32) {
            self.config.write32(register, value);
        }

        fn write16(&mut self, register: Register, value: u16) {
            self.config.write16(register, value);
        }
    }
}
