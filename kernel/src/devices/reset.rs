//! The function-level reset of an assigned device. The steps are in
//! `pci::Reset`. This module gives them the clock and knows when the next one
//! is due. The registry owns the reset and calls it under its lock.

use pci::{Progress, Reset, ResetError, Survey};

use crate::arch::{self, ConfigAccess};
use crate::scheduler::clock;

const _: () = assert!(
    arch::TICK_HZ == pci::TICKS_PER_SECOND,
    "the reset counts its times in ticks"
);

/// A reset under way.
pub(super) struct DeviceReset {
    steps: Reset,
    /// The tick count from which the next step makes sense.
    due: u64,
    end: Option<Result<(), ResetError>>,
}

impl DeviceReset {
    /// `None` if the function has no reset that the kernel can confirm.
    pub(super) fn new(survey: &Survey) -> Option<Self> {
        Some(Self {
            steps: Reset::new(survey)?,
            due: 0,
            end: None,
        })
    }

    /// Whether a step has something to do now. If not, the CPU can sleep until
    /// the next tick.
    pub(super) fn is_due(&self) -> bool {
        #[cfg(feature = "device-hooks")]
        if hooks::HOLD.load(core::sync::atomic::Ordering::Relaxed) {
            return false;
        }

        self.end.is_none() && clock::ticks() >= self.due
    }

    /// How the reset has ended, if it has.
    pub(super) const fn end(&self) -> Option<Result<(), ResetError>> {
        self.end
    }

    /// Does one short step and never waits. Nothing changes after the end.
    pub(super) fn step(&mut self, config: &mut ConfigAccess) -> Progress {
        #[cfg(feature = "device-hooks")]
        let progress = self
            .steps
            .step(&mut hooks::Config::new(config), hooks::clock);
        #[cfg(not(feature = "device-hooks"))]
        let progress = self.steps.step(config, clock::ticks);

        match progress {
            Progress::Working => {}
            Progress::Waiting => self.due = clock::ticks() + 1,
            Progress::Confirmed => self.end = Some(Ok(())),
            Progress::Failed(error) => self.end = Some(Err(error)),
        }
        progress
    }
}

/// What the tests let a device do wrong in its reset.
#[cfg(feature = "device-hooks")]
pub(crate) mod hooks {
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use pci::{ConfigSpace, Register};

    use crate::arch::ConfigAccess;
    use crate::scheduler::clock;

    const CAP_EXPRESS: u8 = 0x10;
    const CAP_MSIX: u8 = 0x11;
    /// Bits of the registers that hold the MSI-X control word and the status
    /// word of the PCI Express capability.
    const MSIX_ENABLE: u32 = 1 << 31;
    const TRANSACTIONS_PENDING: u32 = 1 << 21;
    /// Bit of the control word of that capability that starts a reset.
    const START_RESET: u16 = 1 << 15;

    /// The kernel thread does no step, so a device stays where it is.
    pub(crate) static HOLD: AtomicBool = AtomicBool::new(false);
    /// Every device looks as if MSI-X stayed on through its reset. The device
    /// itself is reset and loses its BARs.
    pub(crate) static HIDE_CONFIRMATION: AtomicBool = AtomicBool::new(false);
    /// Every device looks as if its transactions never end, and the limit for
    /// that never comes. So a reset stays in this wait for as long as a test
    /// needs, and looks at the device again at each tick.
    pub(crate) static KEEP_PENDING: AtomicBool = AtomicBool::new(false);
    /// Counts the steps of all resets.
    pub(crate) static STEPS: AtomicU64 = AtomicU64::new(0);
    /// Counts the writes that start a reset.
    pub(crate) static STARTS: AtomicU64 = AtomicU64::new(0);

    /// The clock of the resets.
    pub(super) fn clock() -> u64 {
        if KEEP_PENDING.load(Ordering::Relaxed) {
            0
        } else {
            clock::ticks()
        }
    }

    /// Configuration space for one step.
    pub(super) struct Config<'a>(&'a mut ConfigAccess);

    impl<'a> Config<'a> {
        pub(super) fn new(config: &'a mut ConfigAccess) -> Self {
            #[cfg(debug_assertions)]
            assert!(
                !crate::objects::is_held_here(),
                "a step of a reset under OBJECTS (D10)"
            );
            STEPS.fetch_add(1, Ordering::Relaxed);
            Self(config)
        }

        fn is_in_capability(&mut self, register: Register, (id, offset): (u8, u8)) -> bool {
            let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
            let count = pci::capabilities(self.0, register.address, &mut list);
            list.iter()
                .take(count)
                .any(|found| found.id == id && found.offset + offset == register.offset)
        }
    }

    impl ConfigSpace for Config<'_> {
        fn read32(&mut self, register: Register) -> u32 {
            let mut value = self.0.read32(register);
            if HIDE_CONFIRMATION.load(Ordering::Relaxed)
                && self.is_in_capability(register, (CAP_MSIX, 0))
            {
                value |= MSIX_ENABLE;
            }
            if KEEP_PENDING.load(Ordering::Relaxed)
                && self.is_in_capability(register, (CAP_EXPRESS, 8))
            {
                value |= TRANSACTIONS_PENDING;
            }
            value
        }

        fn write32(&mut self, register: Register, value: u32) {
            self.0.write32(register, value);
        }

        fn write16(&mut self, register: Register, value: u16) {
            if value & START_RESET != 0 && self.is_in_capability(register, (CAP_EXPRESS, 8)) {
                STARTS.fetch_add(1, Ordering::Relaxed);
            }
            self.0.write16(register, value);
        }
    }
}
