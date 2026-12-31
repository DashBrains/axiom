//! Conventional PCI message capabilities, validated before programming.

use core::fmt;
use core::ops::Range;

use crate::{
    Address, BAR_COUNT, Bar, BarError, Bars, CAPABILITIES_POINTER, COMMAND, COMMAND_BUS_MASTER,
    COMMAND_INTX_DISABLE, COMMAND_MEMORY, ConfigSpace, Function, PAGE, Register,
    STATUS_CAPABILITIES, command, low_byte, read8, read16, set_command,
};

const CAP_MSI: u8 = 0x05;
const CAP_MSIX: u8 = 0x11;
const MSI_ENABLE: u16 = 1;
const MSI_MESSAGE_CAPACITY: u16 = 0b111 << 1;
const MSI_MESSAGE_COUNT: u16 = 0b111 << 4;
const MSI_64_BIT: u16 = 1 << 7;
const MSI_MASK_CAPABLE: u16 = 1 << 8;
const MSI_EXTENDED_DATA_CAPABLE: u16 = 1 << 9;
const MSI_EXTENDED_DATA_ENABLE: u16 = 1 << 10;
const MSIX_ENABLE: u16 = 1 << 15;
const MSIX_FUNCTION_MASK: u16 = 1 << 14;
const MSIX_ENTRY_MASK: u32 = 1;
const MSIX_ENTRY_BYTES: usize = 16;
const MSIX_VECTOR_CONTROL: usize = 12;

/// Why a message capability could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageError {
    UnsupportedHeader,
    InvalidPointer,
    CapabilityLoop,
    DuplicateCapability,
    InvalidCapabilityLength,
    InvalidMsiControl,
    Bar(BarError),
    InvalidBarRegion,
    OverlappingMsixRegions,
    InvalidEntry,
    MaskUnsupported,
    MessageDoesNotFit,
    TableReadback,
}

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self {
            Self::UnsupportedHeader => "message setup requires a PCI endpoint",
            Self::InvalidPointer => "invalid PCI capability pointer",
            Self::CapabilityLoop => "loop in PCI capabilities",
            Self::DuplicateCapability => "duplicate PCI message capability",
            Self::InvalidCapabilityLength => "cut or overlapping PCI message capability",
            Self::InvalidMsiControl => "invalid MSI message capacity",
            Self::Bar(error) => return write!(f, "message capability BAR: {error}"),
            Self::InvalidBarRegion => "MSI-X region outside an assigned memory BAR",
            Self::OverlappingMsixRegions => "MSI-X table and pending bits overlap",
            Self::InvalidEntry => "MSI-X entry index out of range",
            Self::MaskUnsupported => "MSI mask bits are unavailable",
            Self::MessageDoesNotFit => "message does not fit the MSI capability",
            Self::TableReadback => "MSI-X table readback did not match",
        };
        f.write_str(description)
    }
}

impl core::error::Error for MessageError {}

/// Address and data supplied by the platform for a device to send verbatim.
pub struct Message {
    pub address: u64,
    pub data: u32,
}

/// The requested state of a mask bit.
#[derive(Clone, Copy)]
pub enum Mask {
    Masked,
    Unmasked,
}

impl Mask {
    fn bit(self) -> u32 {
        match self {
            Self::Masked => 1,
            Self::Unmasked => 0,
        }
    }
}

/// The two validated capabilities of an endpoint, either of which may be absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageCapabilities {
    pub msi: Option<Msi>,
    pub msix: Option<Msix>,
}

impl MessageCapabilities {
    /// Stops INTx and bus mastering before reading the capability list, then
    /// turns off both message modes on a valid list. The caller has already
    /// quiesced the device's own interrupt sources.
    ///
    /// # Errors
    ///
    /// Refuses other header types without writing to them. Rejects invalid
    /// pointers, loops, duplicates and cut or overlapping message capabilities.
    pub fn quiet(config: &mut impl ConfigSpace, function: Function) -> Result<Self, MessageError> {
        if function.header_type != 0 {
            return Err(MessageError::UnsupportedHeader);
        }

        let address = function.address;
        let bits = command(config, address);
        set_command(
            config,
            address,
            (bits | COMMAND_INTX_DISABLE) & !COMMAND_BUS_MASTER,
        );

        let capabilities = Self::read(config, address)?;
        if let Some(msi) = capabilities.msi {
            msi.location.update(config, |bits| bits & !MSI_ENABLE);
        }
        if let Some(msix) = capabilities.msix {
            msix.location.update(config, |bits| bits & !MSIX_ENABLE);
        }
        Ok(capabilities)
    }

    /// Walks the complete list before returning any programmable capability.
    /// Other capabilities are validated as headers only.
    pub(crate) fn read(
        config: &mut impl ConfigSpace,
        address: Address,
    ) -> Result<Self, MessageError> {
        let mut found = Self {
            msi: None,
            msix: None,
        };
        if config.read32(address.register(COMMAND)) & STATUS_CAPABILITIES == 0 {
            return Ok(found);
        }

        let mut pointer = read8(config, address, CAPABILITIES_POINTER) & !3;
        let mut headers = 0u64;
        let mut occupied = 0u64;
        while pointer != 0 {
            if pointer < 0x40 {
                return Err(MessageError::InvalidPointer);
            }
            let header_bit = 1u64 << (pointer / 4);
            if headers & header_bit != 0 {
                return Err(MessageError::CapabilityLoop);
            }

            let location = Location { address, pointer };
            let header = config.read32(address.register(pointer));
            let mut dwords = 1;
            match low_byte(header) {
                CAP_MSI => {
                    if found.msi.is_some() {
                        return Err(MessageError::DuplicateCapability);
                    }
                    let (msi, length) = Msi::decode(location, crate::low_word(header >> 16))?;
                    dwords = length;
                    found.msi = Some(msi);
                }
                CAP_MSIX => {
                    if found.msix.is_some() {
                        return Err(MessageError::DuplicateCapability);
                    }
                    dwords = 3;
                    let table = location.field(4)?;
                    let pending = location.field(8)?;
                    found.msix = Some(Msix {
                        location,
                        entries: usize::from(crate::low_word(header >> 16) & 0x7ff) + 1,
                        table: config.read32(address.register(table)),
                        pending: config.read32(address.register(pending)),
                    });
                }
                _ => {}
            }

            location.field(4 * (dwords - 1))?;
            let footprint = ((1u64 << dwords) - 1) << (pointer / 4);
            if footprint & occupied != 0 {
                return Err(MessageError::InvalidCapabilityLength);
            }
            occupied |= footprint;
            headers |= header_bit;
            pointer = low_byte(header >> 8) & !3;
        }
        Ok(found)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Location {
    address: Address,
    pointer: u8,
}

impl Location {
    fn field(self, offset: u8) -> Result<u8, MessageError> {
        self.pointer
            .checked_add(offset)
            .ok_or(MessageError::InvalidCapabilityLength)
    }

    fn update(self, config: &mut impl ConfigSpace, change: impl FnOnce(u16) -> u16) {
        let offset = self.pointer + 2;
        let control = read16(config, self.address, offset);
        config.write16(self.address.register(offset), change(control));
    }

    fn enable_command(self, config: &mut impl ConfigSpace, bits: u16) {
        let current = command(config, self.address);
        set_command(config, self.address, current | bits);
    }
}

/// Validated MSI configuration offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msi {
    location: Location,
    data: u8,
    high_address: Option<u8>,
    mask: Option<u8>,
    extended_data: bool,
}

impl Msi {
    fn decode(location: Location, control: u16) -> Result<(Self, u8), MessageError> {
        let capacity = (control & MSI_MESSAGE_CAPACITY) >> 1;
        if capacity > 5 {
            return Err(MessageError::InvalidMsiControl);
        }

        let wide = control & MSI_64_BIT != 0;
        let data_offset = if wide { 12 } else { 8 };
        let high_address = if wide { Some(location.field(8)?) } else { None };
        let masked = control & MSI_MASK_CAPABLE != 0;
        let mask = if masked {
            Some(location.field(data_offset + 4)?)
        } else {
            None
        };
        let dwords = data_offset / 4 + if masked { 3 } else { 1 };

        Ok((
            Self {
                location,
                data: location.field(data_offset)?,
                high_address,
                mask,
                extended_data: control & MSI_EXTENDED_DATA_CAPABLE != 0,
            },
            dwords,
        ))
    }

    /// Programs one message on a quiet endpoint, then enables delivery.
    ///
    /// # Errors
    ///
    /// Refuses a message that does not fit the capability's wire fields.
    pub fn enable(
        &self,
        config: &mut impl ConfigSpace,
        Message { address, data }: Message,
    ) -> Result<(), MessageError> {
        let high = u32::try_from(address >> 32).map_err(|_| MessageError::MessageDoesNotFit)?;
        let low = u32::try_from(address & u64::from(u32::MAX))
            .map_err(|_| MessageError::MessageDoesNotFit)?;
        let data = u16::try_from(data).map_err(|_| MessageError::MessageDoesNotFit)?;
        if self.high_address.is_none() && high != 0 {
            return Err(MessageError::MessageDoesNotFit);
        }

        if let Some(register) = self.mask_register() {
            Self::write_mask(config, register, Mask::Masked);
        }
        let mut clear = MSI_MESSAGE_COUNT;
        if self.extended_data {
            clear |= MSI_EXTENDED_DATA_ENABLE;
        }
        self.location.update(config, |bits| bits & !clear);

        let function = self.location.address;
        config.write32(function.register(self.location.pointer + 4), low);
        if let Some(offset) = self.high_address {
            config.write32(function.register(offset), high);
        }
        config.write16(function.register(self.data), data);

        self.location.enable_command(config, COMMAND_BUS_MASTER);
        self.location.update(config, |bits| bits | MSI_ENABLE);
        if let Some(register) = self.mask_register() {
            Self::write_mask(config, register, Mask::Unmasked);
        }
        Ok(())
    }

    /// Changes the mask on the one programmed message, leaving other bits alone.
    ///
    /// # Errors
    ///
    /// Returns `MaskUnsupported` when the endpoint lacks mask registers.
    pub fn set_masked(
        &self,
        config: &mut impl ConfigSpace,
        mask: Mask,
    ) -> Result<(), MessageError> {
        let register = self.mask_register().ok_or(MessageError::MaskUnsupported)?;
        Self::write_mask(config, register, mask);
        Ok(())
    }

    fn mask_register(&self) -> Option<Register> {
        self.mask
            .map(|offset| self.location.address.register(offset))
    }

    fn write_mask(config: &mut impl ConfigSpace, register: Register, mask: Mask) {
        let saved = config.read32(register);
        config.write32(register, (saved & !1) | mask.bit());
    }

    /// Stops new MSI delivery. One already in flight may still arrive.
    pub fn disable(&self, config: &mut impl ConfigSpace) {
        if let Some(register) = self.mask_register() {
            Self::write_mask(config, register, Mask::Masked);
        }
        self.location.update(config, |bits| bits & !MSI_ENABLE);
    }
}

/// An exact physical extent of a validated MSI-X region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarRegion {
    pub physical: u64,
    pub bytes: usize,
}

impl BarRegion {
    fn pages(&self) -> Option<Range<u64>> {
        let end = self.physical.checked_add(self.bytes as u64)?;
        Some(self.physical & !(PAGE - 1)..end.checked_next_multiple_of(PAGE)?)
    }
}

/// Physical regions an MSI-X capability uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MsixLayout {
    pub table: BarRegion,
    pub pending: BarRegion,
}

/// The caller maps the validated regions; the PCI layer supplies aligned
/// offsets and owns every access to the message table and pending bits.
pub trait MsixTable {
    fn read32(&mut self, offset: usize) -> u32;
    fn write32(&mut self, offset: usize, value: u32);
}

/// The endpoint configuration, mapped table, and message for MSI-X setup.
pub struct MsixSetup<'a, C, T> {
    pub config: &'a mut C,
    pub table: &'a mut T,
    pub message: Message,
}

/// The register of an entry that has its mask, and its whole values with the message off
/// and on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryControl {
    /// From the start of the table.
    pub offset: usize,
    pub masked: u32,
    pub unmasked: u32,
}

/// Validated MSI-X offsets and entry count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msix {
    location: Location,
    entries: usize,
    table: u32,
    pending: u32,
}

impl MsixLayout {
    /// The whole pages to map for the table and for the pending bits. If the
    /// two share a page, both are the same range, and one mapping is enough.
    /// `None` if a page ends behind the last address.
    pub fn pages(&self) -> Option<[Range<u64>; 2]> {
        let table = self.table.pages()?;
        let pending = self.pending.pages()?;
        if table.start < pending.end && pending.start < table.end {
            let both = table.start.min(pending.start)..table.end.max(pending.end);
            return Some([both.clone(), both]);
        }
        Some([table, pending])
    }
}

impl Msix {
    /// Checks both physical ranges against the measured BARs of the function.
    ///
    /// # Errors
    ///
    /// Rejects bad BARs or ranges that overlap, including across different BARs.
    pub fn layout(&self, bars: &Bars) -> Result<MsixLayout, MessageError> {
        let region = |field, bytes| {
            let index = low_byte(field & 7);
            if index >= BAR_COUNT {
                return Err(MessageError::InvalidBarRegion);
            }
            let Bar::Memory { base, size, .. } = bars.get(index).map_err(MessageError::Bar)? else {
                return Err(MessageError::InvalidBarRegion);
            };

            let offset = u64::from(field & !7);
            if base == 0 || offset + bytes as u64 > size {
                return Err(MessageError::InvalidBarRegion);
            }
            Ok(BarRegion {
                physical: base + offset,
                bytes,
            })
        };

        let table = region(self.table, self.entries * MSIX_ENTRY_BYTES)?;
        let pending = region(self.pending, self.entries.div_ceil(64) * 8)?;
        let table_end = table.physical + table.bytes as u64;
        let pending_end = pending.physical + pending.bytes as u64;
        if table.physical < pending_end && pending.physical < table_end {
            return Err(MessageError::OverlappingMsixRegions);
        }
        Ok(MsixLayout { table, pending })
    }

    /// The BAR that holds the table.
    pub(crate) fn table_bar(&self) -> u8 {
        low_byte(self.table & 7)
    }

    /// Turns the function's messages on with all of them masked, a state that
    /// only a reset ends by itself.
    pub(crate) fn enable_masked(&self, config: &mut impl ConfigSpace) {
        self.location
            .update(config, |bits| bits | MSIX_ENABLE | MSIX_FUNCTION_MASK);
    }

    pub(crate) fn is_enabled_masked(&self, config: &mut impl ConfigSpace) -> bool {
        let both = MSIX_ENABLE | MSIX_FUNCTION_MASK;
        self.control(config) & both == both
    }

    pub(crate) fn is_enabled(&self, config: &mut impl ConfigSpace) -> bool {
        self.control(config) & MSIX_ENABLE != 0
    }

    fn control(&self, config: &mut impl ConfigSpace) -> u16 {
        read16(config, self.location.address, self.location.pointer + 2)
    }

    /// Turns messages on with every entry masked. The function answers to its table and
    /// cannot use memory yet.
    ///
    /// Returns whether the function took it. If not, the caller calls [`Self::stop`].
    pub(crate) fn start(&self, config: &mut impl ConfigSpace, table: &mut impl MsixTable) -> bool {
        self.stop(config);
        if !(0..self.entries).all(|index| Self::is_kept_masked(table, index * MSIX_ENTRY_BYTES)) {
            return false;
        }

        self.location.update(config, |bits| bits | MSIX_ENABLE);
        self.location
            .update(config, |bits| bits & !MSIX_FUNCTION_MASK);
        self.control(config) & (MSIX_ENABLE | MSIX_FUNCTION_MASK) == MSIX_ENABLE
    }

    /// Turns messages off. One that is on its way can still arrive.
    pub(crate) fn stop(&self, config: &mut impl ConfigSpace) {
        self.location
            .update(config, |bits| (bits & !MSIX_ENABLE) | MSIX_FUNCTION_MASK);
    }

    /// Whether the entry is masked, as after a reset, or takes the mask now. One read is
    /// enough for each entry of a function that was reset.
    fn is_kept_masked(table: &mut impl MsixTable, entry_offset: usize) -> bool {
        let offset = entry_offset + MSIX_VECTOR_CONTROL;
        if table.read32(offset) & MSIX_ENTRY_MASK != 0 {
            return true;
        }

        Self::write_mask(table, entry_offset, Mask::Masked);
        table.read32(offset) & MSIX_ENTRY_MASK != 0
    }

    /// Writes the message of one entry and leaves the entry masked. The function answers to
    /// its table. The caller unmasks the entry with the values that this returns.
    ///
    /// # Errors
    ///
    /// `InvalidEntry` when the index falls outside the table, and `TableReadback` if the
    /// function does not keep the mask or the message. The entry has its old message then.
    /// Without the mask nothing of the new one was written, because the function could
    /// already use it.
    pub fn program(
        &self,
        table: &mut impl MsixTable,
        (index, message): (usize, Message),
    ) -> Result<EntryControl, MessageError> {
        let start = self.entry_offset(index)?;
        let offset = start + MSIX_VECTOR_CONTROL;
        let words = [start, start + 4, start + 8];
        Self::write_mask(table, start, Mask::Masked);
        let control = table.read32(offset);
        if control & MSIX_ENTRY_MASK == 0 {
            return Err(MessageError::TableReadback);
        }

        let before = words.map(|word| table.read32(word));
        let [low, high] = address_words(message.address);
        let wanted = [low, high, message.data];
        for (word, value) in words.into_iter().zip(wanted) {
            table.write32(word, value);
        }
        if words.map(|word| table.read32(word)) != wanted {
            for (word, value) in words.into_iter().zip(before) {
                table.write32(word, value);
            }
            return Err(MessageError::TableReadback);
        }

        Ok(EntryControl {
            offset,
            masked: control,
            unmasked: control & !MSIX_ENTRY_MASK,
        })
    }

    /// Whether the table has an entry with this index.
    pub const fn has_entry(&self, index: usize) -> bool {
        index < self.entries
    }

    /// Programs entry zero on a quiet endpoint, after masking every entry.
    ///
    /// # Errors
    ///
    /// Leaves the function disabled and masked if the table readback fails.
    pub fn enable(
        &self,
        MsixSetup {
            config,
            table,
            message,
        }: MsixSetup<'_, impl ConfigSpace, impl MsixTable>,
    ) -> Result<(), MessageError> {
        self.location.enable_command(config, COMMAND_MEMORY);
        self.location
            .update(config, |bits| (bits & !MSIX_ENABLE) | MSIX_FUNCTION_MASK);
        for index in 0..self.entries {
            Self::write_mask(table, index * MSIX_ENTRY_BYTES, Mask::Masked);
        }

        let [low, high] = address_words(message.address);
        table.write32(0, low);
        table.write32(4, high);
        table.write32(8, message.data);
        let readback = [table.read32(0), table.read32(4), table.read32(8)];
        if readback != [low, high, message.data] {
            return Err(MessageError::TableReadback);
        }

        self.location.enable_command(config, COMMAND_BUS_MASTER);
        self.location.update(config, |bits| bits | MSIX_ENABLE);
        Self::write_mask(table, 0, Mask::Unmasked);
        self.location
            .update(config, |bits| bits & !MSIX_FUNCTION_MASK);
        Ok(())
    }

    /// Masks a single entry without changing its reserved bits. A message
    /// already in flight may still arrive after this returns.
    ///
    /// # Errors
    ///
    /// Returns `InvalidEntry` when the index falls outside the table.
    pub fn mask_entry(&self, table: &mut impl MsixTable, index: usize) -> Result<(), MessageError> {
        let offset = self.entry_offset(index)?;
        Self::mask_and_flush(table, offset);
        Ok(())
    }

    /// Unmasks a single entry without changing its reserved bits.
    ///
    /// # Errors
    ///
    /// Returns `InvalidEntry` when the index falls outside the table.
    pub fn unmask_entry(
        &self,
        table: &mut impl MsixTable,
        index: usize,
    ) -> Result<(), MessageError> {
        let offset = self.entry_offset(index)?;
        Self::write_mask(table, offset, Mask::Unmasked);
        Ok(())
    }

    /// Reads a single pending bit through aligned dword access.
    ///
    /// # Errors
    ///
    /// Returns `InvalidEntry` when the bit falls outside the table.
    pub fn pending(
        &self,
        registers: &mut impl MsixTable,
        index: usize,
    ) -> Result<bool, MessageError> {
        self.entry_offset(index)?;
        let bits = registers.read32((index / 32) * 4);
        Ok(bits & (1 << (index % 32)) != 0)
    }

    fn entry_offset(&self, index: usize) -> Result<usize, MessageError> {
        if index >= self.entries {
            return Err(MessageError::InvalidEntry);
        }
        Ok(index * MSIX_ENTRY_BYTES)
    }

    fn write_mask(table: &mut impl MsixTable, entry_offset: usize, mask: Mask) {
        let offset = entry_offset + MSIX_VECTOR_CONTROL;
        let saved = table.read32(offset);
        table.write32(offset, (saved & !MSIX_ENTRY_MASK) | mask.bit());
    }

    fn mask_and_flush(table: &mut impl MsixTable, entry_offset: usize) {
        Self::write_mask(table, entry_offset, Mask::Masked);

        // Reading the same device flushes the posted write to Vector Control.
        let _control = table.read32(entry_offset + MSIX_VECTOR_CONTROL);
    }

    /// Masks the function and the programmed entry, then stops new delivery.
    /// A message already in flight may still arrive after this returns.
    pub fn disable(&self, config: &mut impl ConfigSpace, table: &mut impl MsixTable) {
        self.location
            .update(config, |bits| bits | MSIX_FUNCTION_MASK);
        Self::mask_and_flush(table, 0);
        self.location.update(config, |bits| bits & !MSIX_ENABLE);
    }
}

fn address_words(address: u64) -> [u32; 2] {
    let [a, b, c, d, e, f, g, h] = address.to_le_bytes();
    [
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    ]
}
