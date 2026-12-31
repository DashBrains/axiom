//! A function-level reset as a state machine. One call does one short step
//! and never waits. The caller owns the function and calls again.

use core::fmt;

use crate::survey::{ResetMethod, quiet_command};
use crate::{
    BAR0, COMMAND_BUS_MASTER, COMMAND_IO, COMMAND_MEMORY, ConfigSpace, Function, Msi, Msix,
    Register, Settings, Survey, VENDOR_ID, command, is_wide, read8, read16, set_command,
};

/// The rate of the clock that [`Reset::step`] takes.
pub const TICKS_PER_SECOND: u32 = 100;

/// A device needs 100 ms after the start of its reset. The first tick can be
/// nearly over, and the tick can run slightly fast, up to 1%.
const SILENCE: u64 = SECOND / 10 + 2;
/// A device may take one second to finish its transactions, and to answer. At
/// 1% that is more than one tick longer, after the one that is nearly over.
const LIMIT: u64 = SECOND + 3;
const SECOND: u64 = TICKS_PER_SECOND as u64;

const ACTIVE: u16 = COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER;

const EXPRESS_CONTROL: u8 = 8;
const EXPRESS_STATUS: u8 = 10;
const EXPRESS_START: u16 = 1 << 15;
const EXPRESS_PENDING: u16 = 1 << 5;
const RELAXED_ORDERING: u16 = 1 << 4;
const NO_SNOOP: u16 = 1 << 11;

const ADVANCED_CONTROL: u8 = 4;
const ADVANCED_STATUS: u8 = 5;
const ADVANCED_START: u16 = 1;
const ADVANCED_PENDING: u8 = 1;

/// Why a reset is not confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetError {
    /// The device did not take the state that only a reset can end, so
    /// nothing could show afterwards that the reset happened.
    NoWitness,
    /// The device did not come back in time.
    NoAnswer,
    /// The device still has the state from before.
    NotCleared,
    /// The device did not take its settings back.
    NotRestored,
}

impl fmt::Display for ResetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoWitness => "device did not take the state that shows a reset",
            Self::NoAnswer => "device did not answer after its reset",
            Self::NotCleared => "device kept its state through the reset",
            Self::NotRestored => "device did not take its settings back",
        })
    }
}

impl core::error::Error for ResetError {}

/// What the caller does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Call again.
    Working,
    /// Call again at the next tick. Until then there is nothing to do.
    Waiting,
    /// The function is reset and has its settings, with decoding and bus
    /// mastering off. Further calls change nothing.
    Confirmed,
    /// The device may still work with old addresses. Further calls change
    /// nothing.
    Failed(ResetError),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Quiet,
    SetWitness,
    /// Pending transactions end, until the limit once it is known.
    Drain(Option<u64>),
    Start,
    Silence(u64),
    Answer(Option<u64>),
    Confirm,
    Restore,
    Done(Result<(), ResetError>),
}

/// The reset of one function.
#[derive(Debug)]
pub struct Reset {
    function: Function,
    settings: Settings,
    method: ResetMethod,
    msi: Option<Msi>,
    msix: Msix,
    /// The device is quiet and holds what only a reset clears.
    has_witness: bool,
    step: Step,
}

impl Reset {
    /// `None` if the function has no reset that the kernel can confirm.
    pub fn new(survey: &Survey) -> Option<Self> {
        let (msix, _) = survey.msix()?;
        Some(Self {
            function: survey.function,
            settings: survey.settings,
            method: survey.reset?,
            msi: survey.messages.ok()?.msi,
            msix,
            has_witness: false,
            step: Step::Quiet,
        })
    }

    /// Starts over, for another reset of the same function. A reset that has
    /// begun may not be cut short, because the device needs its silence.
    pub const fn restart(&mut self) {
        self.has_witness = false;
        self.step = Step::Quiet;
    }

    /// Whether the device has to be left alone: a reset has begun, and the device
    /// has not answered since. Until then nobody else may touch its configuration
    /// space, not even to read it. The reset has turned bus mastering off before.
    pub const fn needs_silence(&self) -> bool {
        matches!(
            self.step,
            Step::Silence(_) | Step::Answer(_) | Step::Done(Err(ResetError::NoAnswer))
        )
    }

    /// Whether the next step writes the reset bit.
    pub const fn starts_reset(&self) -> bool {
        matches!(self.step, Step::Start)
    }

    /// Does the next step. `clock` counts [`TICKS_PER_SECOND`] and never goes
    /// back.
    ///
    /// Every limit is checked after a look at the device that was made later
    /// than the limit, so a caller that comes late does not cut it short.
    pub fn step(&mut self, config: &mut impl ConfigSpace, clock: impl Fn() -> u64) -> Progress {
        self.step = match self.step {
            Step::Quiet => {
                self.quiet(config);
                Step::SetWitness
            }
            Step::SetWitness => {
                self.has_witness &= self.set_witness(config);
                Step::Drain(None)
            }
            Step::Drain(limit) => {
                let now = clock();
                let limit = limit.unwrap_or(now.saturating_add(LIMIT));
                if self.is_pending(config) && now < limit {
                    self.step = Step::Drain(Some(limit));
                    return Progress::Waiting;
                }
                Step::Start
            }
            Step::Start => {
                self.start(config);
                // Read the clock after the write, or the silence is too short.
                Step::Silence(clock().saturating_add(SILENCE))
            }
            Step::Silence(end) => {
                if clock() < end {
                    return Progress::Waiting;
                }
                Step::Answer(None)
            }
            Step::Answer(limit) => {
                let now = clock();
                let limit = limit.unwrap_or(now.saturating_add(LIMIT));
                if self.has_answered(config) {
                    Step::Confirm
                } else if now < limit {
                    self.step = Step::Answer(Some(limit));
                    return Progress::Waiting;
                } else {
                    Step::Done(Err(ResetError::NoAnswer))
                }
            }
            Step::Confirm => match self.confirm(config) {
                Ok(()) => Step::Restore,
                Err(error) => Step::Done(Err(error)),
            },
            Step::Restore => Step::Done(self.restore(config)),
            Step::Done(result) => Step::Done(result),
        };

        match self.step {
            Step::Done(Ok(())) => Progress::Confirmed,
            Step::Done(Err(error)) => Progress::Failed(error),
            Step::Quiet
            | Step::SetWitness
            | Step::Drain(_)
            | Step::Start
            | Step::Silence(_)
            | Step::Answer(_)
            | Step::Confirm
            | Step::Restore => Progress::Working,
        }
    }

    /// Stops the device's accesses and its answers to addresses.
    fn quiet(&mut self, config: &mut impl ConfigSpace) {
        let address = self.function.address;
        let bits = command(config, address);
        set_command(config, address, quiet_command(bits));
        if let Some(msi) = self.msi {
            msi.disable(config);
        }

        self.has_witness = command(config, address) & ACTIVE == 0;
    }

    /// Writes what only a reset clears. An earlier try can have cleared it
    /// without being confirmed, so this never relies on what is there.
    fn set_witness(&self, config: &mut impl ConfigSpace) -> bool {
        self.write_bars(config);
        self.msix.enable_masked(config);

        self.has_bars(config) && self.msix.is_enabled_masked(config)
    }

    fn is_pending(&self, config: &mut impl ConfigSpace) -> bool {
        let address = self.function.address;
        match self.method {
            ResetMethod::Express(capability) => {
                read16(config, address, capability + EXPRESS_STATUS) & EXPRESS_PENDING != 0
            }
            ResetMethod::Advanced(capability) => {
                read8(config, address, capability + ADVANCED_STATUS) & ADVANCED_PENDING != 0
            }
        }
    }

    fn start(&self, config: &mut impl ConfigSpace) {
        let address = self.function.address;
        match self.method {
            ResetMethod::Express(capability) => {
                let offset = capability + EXPRESS_CONTROL;
                let control = read16(config, address, offset);
                config.write16(address.register(offset), control | EXPRESS_START);
            }
            ResetMethod::Advanced(capability) => {
                config.write16(
                    address.register(capability + ADVANCED_CONTROL),
                    ADVANCED_START,
                );
            }
        }
    }

    fn has_answered(&self, config: &mut impl ConfigSpace) -> bool {
        let id = config.read32(self.function.address.register(VENDOR_ID));
        id == u32::from(self.function.device_id) << 16 | u32::from(self.function.vendor_id)
    }

    /// The command register alone proves nothing, because the first step
    /// cleared it.
    fn confirm(&self, config: &mut impl ConfigSpace) -> Result<(), ResetError> {
        if !self.has_witness {
            return Err(ResetError::NoWitness);
        }

        let address = self.function.address;
        let table_bar = self.msix.table_bar();
        let low = config.read32(self.bar_register(table_bar));
        let saved = self.settings.bars.get(usize::from(table_bar));
        let has_upper_half = saved.is_some_and(|&value| is_wide(value));
        let high = if has_upper_half {
            config.read32(self.bar_register(table_bar + 1))
        } else {
            0
        };
        let has_address = low & !0xf != 0 || high != 0;

        if has_address || self.msix.is_enabled(config) || command(config, address) & ACTIVE != 0 {
            return Err(ResetError::NotCleared);
        }
        Ok(())
    }

    fn restore(&self, config: &mut impl ConfigSpace) -> Result<(), ResetError> {
        let address = self.function.address;
        self.write_bars(config);
        config.write16(
            address.register(crate::HEADER_TYPE),
            self.settings.line_and_latency,
        );
        if let Some((offset, control)) = self.settings.device_control {
            let control = control & !(EXPRESS_START | NO_SNOOP | RELAXED_ORDERING);
            config.write16(address.register(offset), control);
        }
        set_command(config, address, quiet_command(self.settings.command));

        if !self.has_bars(config) {
            return Err(ResetError::NotRestored);
        }
        Ok(())
    }

    fn write_bars(&self, config: &mut impl ConfigSpace) {
        for (index, &value) in (0..).zip(&self.settings.bars) {
            config.write32(self.bar_register(index), value);
        }
    }

    fn has_bars(&self, config: &mut impl ConfigSpace) -> bool {
        (0..)
            .zip(&self.settings.bars)
            .all(|(index, &value)| config.read32(self.bar_register(index)) == value)
    }

    fn bar_register(&self, index: u8) -> Register {
        self.function.address.register(BAR0 + index * 4)
    }
}
