//! What is known of one function from the boot: the ranges it answers to, the
//! settings to put back after a reset, and how it can be reset.

use core::ops::Range;

use crate::{
    Address, BAR_COUNT, BAR0, Bar, BarError, COMMAND_BUS_MASTER, COMMAND_INTX_DISABLE, COMMAND_IO,
    COMMAND_MEMORY, Capability, ConfigSpace, Function, HEADER_TYPE, MAX_CAPABILITIES,
    MessageCapabilities, MessageError, Msix, MsixLayout, MsixTable, Register, SUBSYSTEM,
    capabilities, command, decode, is_wide, low_word, probe_mask, read8, read16, set_command,
    stop_bus_master,
};

const DECODING: u16 = COMMAND_IO | COMMAND_MEMORY;

const CLASS_BRIDGE: u8 = 0x06;
const SUBCLASS_HOST: u8 = 0x00;

const ROM_ENABLE: u32 = 1;
const ROM_ADDRESS: u32 = !0x7ff;

const CAP_POWER: u8 = 0x01;
const CAP_EXPRESS: u8 = 0x10;
const CAP_ADVANCED: u8 = 0x13;
const CAP_ENHANCED_ALLOCATION: u8 = 0x14;
/// How long the capability for conventional devices says that it is.
const ADVANCED_LENGTH: u8 = 6;

pub(crate) const HEADER_CARDBUS: u8 = 2;

/// The measured base address registers of one function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bars {
    slots: [Result<Bar, BarError>; BAR_COUNT as usize],
    /// The expansion ROM, only if it is enabled.
    rom: Result<Bar, BarError>,
}

impl Bars {
    const NONE: Self = Self {
        slots: [Ok(Bar::None); BAR_COUNT as usize],
        rom: Ok(Bar::None),
    };

    /// Measures every BAR and an enabled expansion ROM, with decoding off
    /// from the first write to the last, and leaves each register as it was.
    ///
    /// Nothing may use the function meanwhile. For a bridge that includes
    /// everything behind it. The caller sees to that.
    ///
    /// Two kinds of functions get no write at all. A bridge whose registers
    /// name no address has nothing to measure. A host bridge keeps its
    /// decoding, because the memory of the machine can lie behind it.
    ///
    /// A function can have a fixed decoding bit. If it is no bridge, then only
    /// the registers of that kind are unknown, and only those with an address.
    pub fn measure(config: &mut impl ConfigSpace, function: &Function) -> Self {
        let Some(mut header) = Header::read(config, function) else {
            return Self::unknown(BarError::UnknownHeader);
        };
        if header.has_enhanced_allocation(config) {
            return Self::unknown(BarError::EnhancedAllocation);
        }
        let is_bridge = function.class == CLASS_BRIDGE;
        if is_bridge {
            if !header.is_in_use() {
                return Self::NONE;
            }
            if function.subclass == SUBCLASS_HOST {
                return Self::unknown(BarError::NotMeasured);
            }
        }

        let address = function.address;
        let saved = command(config, address);
        if saved & DECODING != 0 {
            set_command(config, address, saved & !DECODING);
        }
        header.fixed = command(config, address) & DECODING;
        let bars = if is_bridge && header.fixed != 0 {
            Self::unknown(BarError::NotMeasured)
        } else {
            header.measure(config)
        };
        if saved & DECODING != 0 {
            set_command(config, address, saved);
        }

        bars
    }

    fn unknown(error: BarError) -> Self {
        Self {
            slots: [Err(error); BAR_COUNT as usize],
            rom: Err(error),
        }
    }

    /// BAR `index`. The upper half of a 64-bit BAR is [`Bar::None`].
    ///
    /// # Errors
    ///
    /// Returns the [`BarError`] of the measurement, or `BadIndex` if there is
    /// no BAR with this number.
    pub fn get(&self, index: u8) -> Result<Bar, BarError> {
        self.slots
            .get(usize::from(index))
            .copied()
            .unwrap_or(Err(BarError::BadIndex))
    }

    /// Every BAR and the enabled ROM. An error stands for a range that the
    /// function can answer to and that nobody knows.
    pub(crate) fn all(&self) -> impl Iterator<Item = Result<Bar, BarError>> + '_ {
        self.slots.iter().copied().chain(core::iter::once(self.rom))
    }

    /// Why not all ranges of the function are known, if so.
    pub fn first_error(&self) -> Option<BarError> {
        self.all().find_map(Result::err)
    }

    pub(crate) fn rom(&self) -> Result<Bar, BarError> {
        self.rom
    }

    /// Whether a memory BAR contains all of `range`.
    pub fn contain(&self, range: &Range<u64>) -> bool {
        self.slots
            .iter()
            .filter_map(|slot| slot.ok()?.memory())
            .any(|memory| memory.start <= range.start && range.end <= memory.end)
    }
}

/// The BARs of a header as they are before the measurement.
struct Header {
    address: Address,
    header_type: u8,
    /// The registers that hold BARs, from the first one.
    values: [u32; BAR_COUNT as usize],
    /// How many of them there are.
    bars: u8,
    /// The register of the expansion ROM and its value, only if the ROM is
    /// enabled.
    rom: Option<(Register, u32)>,
    /// The decoding bits that stay on.
    fixed: u16,
}

/// A slot in which a BAR begins.
struct Slot {
    index: u8,
    value: u32,
    /// The value of the next slot, if the BAR has 64 bits and there is one.
    upper: Option<u32>,
}

impl Slot {
    /// Whether the register holds an address, and not only the bits that tell
    /// its type.
    fn has_address(&self) -> bool {
        if self.value & 1 == 1 {
            self.value & !0x3 != 0
        } else {
            self.value & !0xf != 0 || self.upper.is_some_and(|value| value != 0)
        }
    }

    /// The command bit that makes the function answer to this BAR.
    fn decoding(&self) -> u16 {
        if self.value & 1 == 1 {
            COMMAND_IO
        } else {
            COMMAND_MEMORY
        }
    }
}

impl Header {
    /// `None` for a header type that does not exist.
    fn read(config: &mut impl ConfigSpace, function: &Function) -> Option<Self> {
        let address = function.address;
        let (bars, rom) = match function.header_type {
            0 => (BAR_COUNT, Some(address.register(0x30))),
            1 => (2, Some(address.register(0x38))),
            2 => (1, None),
            _ => return None,
        };
        let mut values = [0; BAR_COUNT as usize];
        for (index, value) in (0..bars).zip(&mut values) {
            *value = config.read32(address.register(BAR0 + index * 4));
        }
        let rom = rom
            .map(|register| (register, config.read32(register)))
            .filter(|(_, value)| value & ROM_ENABLE != 0);

        Some(Self {
            address,
            header_type: function.header_type,
            values,
            bars,
            rom,
            fixed: 0,
        })
    }

    /// Whether the function names ranges outside of its BARs.
    fn has_enhanced_allocation(&self, config: &mut impl ConfigSpace) -> bool {
        // A CardBus bridge has its list at another place, and the capability
        // is not defined for it.
        if self.header_type == HEADER_CARDBUS {
            return false;
        }
        let mut list = [Capability { id: 0, offset: 0 }; MAX_CAPABILITIES];
        let count = capabilities(config, self.address, &mut list);
        list.iter()
            .take(count)
            .any(|capability| capability.id == CAP_ENHANCED_ALLOCATION)
    }

    /// Every slot in which a BAR begins. The upper half of a 64-bit BAR holds
    /// an address that can look like any BAR, so it is skipped and never
    /// decoded by itself.
    fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        let mut values = (0..self.bars).zip(self.values);
        core::iter::from_fn(move || {
            let (index, value) = values.next()?;
            let upper = if is_wide(value) {
                values.next().map(|(_, upper)| upper)
            } else {
                None
            };
            Some(Slot {
                index,
                value,
                upper,
            })
        })
    }

    fn is_in_use(&self) -> bool {
        self.rom_has_address() || self.slots().any(|slot| slot.has_address())
    }

    fn rom_has_address(&self) -> bool {
        self.rom.is_some_and(|(_, value)| value & ROM_ADDRESS != 0)
    }

    /// Probes every BAR and the ROM, except those that the function still
    /// answers to.
    fn measure(&self, config: &mut impl ConfigSpace) -> Bars {
        let mut bars = Bars::NONE;
        for slot in self.slots() {
            if let Some(bar) = bars.slots.get_mut(usize::from(slot.index)) {
                *bar = self.measure_bar(config, &slot);
            }
        }
        bars.rom = self.measure_rom(config);

        bars
    }

    fn measure_bar(&self, config: &mut impl ConfigSpace, slot: &Slot) -> Result<Bar, BarError> {
        if is_wide(slot.value) && slot.upper.is_none() {
            return Err(BarError::NoUpperHalf);
        }
        if self.fixed != 0 && !slot.has_address() {
            return Ok(Bar::None);
        }
        if self.fixed & slot.decoding() != 0 {
            return Err(BarError::NotMeasured);
        }
        decode(config, self.address, slot.index)
    }

    fn measure_rom(&self, config: &mut impl ConfigSpace) -> Result<Bar, BarError> {
        let Some((register, _)) = self.rom else {
            return Ok(Bar::None);
        };
        if self.fixed != 0 && !self.rom_has_address() {
            return Ok(Bar::None);
        }
        if self.fixed & COMMAND_MEMORY != 0 {
            return Err(BarError::NotMeasured);
        }
        let (value, mask) = probe_mask(config, register, ROM_ADDRESS);
        decode_rom(value, mask)
    }
}

fn decode_rom(value: u32, mask: u32) -> Result<Bar, BarError> {
    let mask = mask & ROM_ADDRESS;
    if mask == 0 {
        return Ok(Bar::None);
    }

    let base = u64::from(value & ROM_ADDRESS);
    let size = u64::from((!mask).wrapping_add(1));
    crate::check(Bar::Memory {
        base,
        size,
        prefetchable: false,
        is_64: false,
    })
}

/// How a function announces a function-level reset, with the offset of the
/// capability. Its registers lie below offset 256.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResetMethod {
    Express(u8),
    /// The capability for conventional devices.
    Advanced(u8),
}

/// The registers of an endpoint that the kernel puts back after a reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub(crate) bars: [u32; BAR_COUNT as usize],
    pub(crate) command: u16,
    /// Cache line size, and the latency timer in the same word.
    pub(crate) line_and_latency: u16,
    /// The offset and the value of the PCI Express device control register.
    pub(crate) device_control: Option<(u8, u16)>,
}

impl Settings {
    const NONE: Self = Self {
        bars: [0; BAR_COUNT as usize],
        command: 0,
        line_and_latency: 0,
        device_control: None,
    };
}

/// The kinds of BARs that a function in use answers to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Decoding {
    pub(crate) memory: bool,
    pub(crate) ports: bool,
}

impl Decoding {
    /// Whether the function may answer to its I/O BARs.
    pub const fn ports(self) -> bool {
        self.ports
    }

    /// Its bits of the command register.
    const fn bits(self) -> u16 {
        let memory = if self.memory { COMMAND_MEMORY } else { 0 };
        let ports = if self.ports { COMMAND_IO } else { 0 };
        memory | ports
    }
}

/// The product that the function is part of, as its maker numbers it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Subsystem {
    pub vendor: u16,
    pub device: u16,
}

/// One function as the boot found it. The checks and the reset use this copy
/// and never ask the device again, so a device that failed or lies gets the
/// same answer as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Survey {
    pub function: Function,
    /// 0 for a bridge, whose header has it elsewhere or not at all.
    pub subsystem: Subsystem,
    pub bars: Bars,
    pub settings: Settings,
    pub(crate) messages: Result<MessageCapabilities, MessageError>,
    pub(crate) reset: Option<ResetMethod>,
    pub(crate) is_powered: bool,
}

impl Survey {
    /// Reads the function's settings and capabilities and measures its BARs.
    /// The condition of [`Bars::measure`] applies. Every register has its old
    /// value afterwards.
    pub fn take(config: &mut impl ConfigSpace, function: Function) -> Self {
        let mut survey = Self {
            function,
            subsystem: Subsystem::default(),
            bars: Bars::NONE,
            settings: Settings::NONE,
            messages: Err(MessageError::UnsupportedHeader),
            reset: None,
            is_powered: false,
        };
        if function.header_type == 0 {
            survey.read_endpoint(config);
        }
        survey.bars = Bars::measure(config, &function);

        survey
    }

    fn read_endpoint(&mut self, config: &mut impl ConfigSpace) {
        let address = self.function.address;
        let subsystem = config.read32(address.register(SUBSYSTEM));
        self.subsystem = Subsystem {
            vendor: low_word(subsystem),
            device: low_word(subsystem >> 16),
        };
        self.settings.command = command(config, address);
        self.settings.line_and_latency = low_word(config.read32(address.register(HEADER_TYPE)));
        for (index, bar) in (0..BAR_COUNT).zip(&mut self.settings.bars) {
            *bar = config.read32(address.register(BAR0 + index * 4));
        }

        // A list that this walk refuses names no other capability either.
        self.messages = MessageCapabilities::read(config, address);
        if self.messages.is_err() {
            return;
        }

        let mut list = [Capability { id: 0, offset: 0 }; MAX_CAPABILITIES];
        let count = capabilities(config, address, &mut list);
        let list = list.get(..count).unwrap_or(&[]);

        let Ok(power) = find(list, CAP_POWER, 8) else {
            return;
        };
        self.is_powered =
            power.is_none_or(|offset| read16(config, address, offset + 4) & 0b11 == 0);

        let Ok(express) = find(list, CAP_EXPRESS, 12) else {
            return;
        };
        self.settings.device_control =
            express.map(|offset| (offset + 8, read16(config, address, offset + 8)));

        let has_express_reset = express
            .filter(|offset| config.read32(address.register(offset + 4)) & (1 << 28) != 0)
            .map(ResetMethod::Express);
        self.reset = has_express_reset.or_else(|| {
            // Bit 0 announces the pending bit, which the reset waits for.
            find(list, CAP_ADVANCED, 8)
                .ok()?
                .filter(|offset| read8(config, address, offset + 2) >= ADVANCED_LENGTH)
                .filter(|offset| read8(config, address, offset + 3) & 0b11 == 0b11)
                .map(ResetMethod::Advanced)
        });
    }

    /// Every BAR and the enabled ROM, with whether it is for ports. The register says
    /// that also for a BAR that was not measured.
    pub(crate) fn kinds(&self) -> impl Iterator<Item = (Result<Bar, BarError>, bool)> + '_ {
        let is_io = self.settings.bars.iter().map(|value| value & 1 == 1);
        self.bars.all().zip(is_io.chain(core::iter::once(false)))
    }

    /// Lets the function answer to what `decoding` has, which
    /// [`check_group`](crate::check_group) returned for it. Bus mastering and
    /// everything else stay as they are.
    ///
    /// Returns whether the function took the command. If not, the register has its
    /// old value again.
    #[must_use]
    pub fn start_decoding(&self, config: &mut impl ConfigSpace, decoding: Decoding) -> bool {
        let bits = decoding.bits();
        let address = self.function.address;
        let before = command(config, address);
        set_command(config, address, before | bits);
        let is_taken = command(config, address) & bits == bits;
        if !is_taken {
            set_command(config, address, before);
        }
        is_taken
    }

    /// Lets the function send, for a driver: its messages are on with every entry of
    /// `table` masked, and it can use memory. The function answers to its addresses, and
    /// `table` is the one that [`Self::msix`] describes.
    ///
    /// Returns whether the function took all of it. If not, messages are off, and it
    /// neither uses memory nor answers any more.
    #[must_use]
    pub fn start_sending(&self, config: &mut impl ConfigSpace, table: &mut impl MsixTable) -> bool {
        const ACTIVE: u16 = COMMAND_IO | COMMAND_MEMORY | COMMAND_BUS_MASTER;
        let address = self.function.address;
        let Some((msix, _)) = self.msix() else {
            let inactive = command(config, address) & !ACTIVE;
            set_command(config, address, inactive);
            return false;
        };

        // Messages are writes to memory, so none leaves the device before the last step.
        let is_taken = msix.start(config, table) && {
            let active = command(config, address) | COMMAND_BUS_MASTER;
            set_command(config, address, active);
            command(config, address) & COMMAND_BUS_MASTER != 0
        };
        if !is_taken {
            msix.stop(config);
            let inactive = command(config, address) & !ACTIVE;
            set_command(config, address, inactive);
        }
        is_taken
    }

    /// Turns off the function's use of memory and its messages. It still answers to its
    /// addresses.
    pub fn stop_sending(&self, config: &mut impl ConfigSpace) {
        stop_bus_master(config, self.function.address);
        if let Some((msix, _)) = self.msix() {
            msix.stop(config);
        }
    }

    /// The MSI-X capability and where its table and pending bits lie, if both
    /// lie in memory BARs that have an address.
    pub fn msix(&self) -> Option<(Msix, MsixLayout)> {
        let msix = self.messages.ok()?.msix?;
        let layout = msix.layout(&self.bars).ok()?;
        Some((msix, layout))
    }

    /// Whether the kernel can reset the function and tell that it did.
    pub fn can_reset(&self) -> bool {
        self.reset.is_some() && self.msix().is_some()
    }
}

/// The offset of the one capability `id`, whose first `length` bytes lie below
/// offset 256. An error means that there are several, or that it is cut.
fn find(list: &[Capability], id: u8, length: u8) -> Result<Option<u8>, ()> {
    let mut matching = list.iter().filter(|capability| capability.id == id);
    let Some(capability) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some() || capability.offset.checked_add(length - 1).is_none() {
        return Err(());
    }
    Ok(Some(capability.offset))
}

/// The command register after a reset: as the boot found it, but without
/// decoding, bus mastering and legacy interrupts.
pub(crate) fn quiet_command(command: u16) -> u16 {
    (command | COMMAND_INTX_DISABLE) & !(DECODING | COMMAND_BUS_MASTER)
}
