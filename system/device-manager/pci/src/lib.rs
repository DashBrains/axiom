//! PCI discovery, the checks before a function is given out, and its reset,
//! over a [`ConfigSpace`] that the platform provides (the kernel uses x86
//! configuration mechanism #1).
//!
//! - [`enumerate`] finds the functions, and [`Survey`] keeps what is known of
//!   one of them from the boot.
//! - [`check_group`], [`check_pages`] and [`check_ports`] decide from surveys
//!   alone, so an answer does not change when a device does.
//! - [`Reset`] is a function-level reset in steps that never wait, and
//!   [`Survey::start_decoding`] lets the function answer again after it, to what
//!   [`check_group`] allowed, and [`Survey::start_sending`] lets it use memory and send
//!   messages. [`Survey::stop_sending`] takes the last two away again.
//! - [`ConfigField`] is a part of configuration space that a driver can read.
//! - [`VirtioStructures`] says where a VirtIO device has its registers. It needs only a
//!   [`ConfigRead`], so the kernel and a driver outside it find them with the same code.
//!
//! Everything a device reports is untrusted:
//! - enumeration visits at most 256 buses × 32 devices × 8 functions. It stops
//!   at the caller's buffer and says so;
//! - BAR sizes come from the standard write-ones probe, done with decoding
//!   disabled and the original values restored;
//! - capability lists are followed for at most [`MAX_CAPABILITIES`] entries,
//!   only through dword-aligned pointers past the standard header, so a
//!   cycle or a wild pointer ends the walk instead of looping.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod checks;
mod field;
mod message;
mod reset;
mod screen;
mod survey;
mod virtio;

use core::fmt;
use core::ops::Range;

pub use checks::{
    GroupRefusal, Occupied, PageRefusal, PageRequest, Platform, PortRefusal, check_group,
    check_pages, check_ports,
};
pub use field::ConfigField;
pub use message::{
    BarRegion, EntryControl, Mask, Message, MessageCapabilities, MessageError, Msi, Msix,
    MsixLayout, MsixSetup, MsixTable,
};
pub use reset::{Progress, Reset, ResetError, TICKS_PER_SECOND};
pub use screen::Screen;
pub use survey::{Bars, Decoding, Settings, Subsystem, Survey};
pub use virtio::{VirtioStructure, VirtioStructures};

/// Location of one PCI function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Address {
    pub bus: u8,
    /// 0–31.
    pub device: u8,
    /// 0–7.
    pub function: u8,
}

impl Address {
    /// `None` if `device` or `function` is out of range.
    pub const fn new(bus: u8, device: u8, function: u8) -> Option<Self> {
        if device < 32 && function < 8 {
            Some(Self {
                bus,
                device,
                function,
            })
        } else {
            None
        }
    }
}

impl Address {
    /// The configuration register at `offset` in this function.
    pub const fn register(self, offset: u8) -> Register {
        Register {
            address: self,
            offset,
        }
    }
}

/// A register in a function's configuration space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Register {
    pub address: Address,
    /// Byte offset in the function's first 256 bytes.
    pub offset: u8,
}

/// Reads of configuration space (the first 256 bytes of each function), which is all that
/// a driver outside the kernel has. Offsets are aligned to the access width;
/// implementations may assume it.
pub trait ConfigRead {
    fn read32(&mut self, register: Register) -> u32;
}

/// Access to configuration space for its owner, who can also write.
pub trait ConfigSpace: ConfigRead {
    fn write32(&mut self, register: Register, value: u32);

    /// Writes one aligned word at its byte offset, without writing its neighbor.
    fn write16(&mut self, register: Register, value: u16);
}

/// The size of the pages that registers are mapped in.
const PAGE: u64 = 4096;

const VENDOR_ID: u8 = 0x00;
const COMMAND: u8 = 0x04;
const CLASS: u8 = 0x08;
const HEADER_TYPE: u8 = 0x0c;
const BAR0: u8 = 0x10;
/// The subsystem's vendor and number, in the header of an endpoint.
const SUBSYSTEM: u8 = 0x2c;
const CAPABILITIES_POINTER: u8 = 0x34;
/// The status register's capabilities-list bit, as seen in the dword that
/// holds the command register (status is the upper half).
const STATUS_CAPABILITIES: u32 = 1 << 20;
const INVALID_VENDOR: u16 = 0xffff;

/// Command-register bits.
pub const COMMAND_IO: u16 = 1 << 0;
pub const COMMAND_MEMORY: u16 = 1 << 1;
pub const COMMAND_BUS_MASTER: u16 = 1 << 2;
pub const COMMAND_INTX_DISABLE: u16 = 1 << 10;

/// Most capabilities followed in one list.
pub const MAX_CAPABILITIES: usize = 48;
/// Standard BARs in a type-0 header.
pub const BAR_COUNT: u8 = 6;

/// One present function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Function {
    pub address: Address,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    /// The header layout (0 = endpoint, 1 = PCI-to-PCI bridge), without the
    /// multi-function bit.
    pub header_type: u8,
    /// The multi-function bit of function 0 of this device number, so every
    /// function of the device carries the same value.
    pub multi_function: bool,
}

/// The lowest byte of `value`.
fn low_byte(value: u32) -> u8 {
    let [byte, ..] = value.to_le_bytes();
    byte
}

/// The lowest 16 bits of `value`.
fn low_word(value: u32) -> u16 {
    let [low, high, ..] = value.to_le_bytes();
    u16::from_le_bytes([low, high])
}

/// Reads the byte at `offset` through a dword access.
pub fn read8(config: &mut impl ConfigRead, address: Address, offset: u8) -> u8 {
    let dword = config.read32(address.register(offset & !3));
    low_byte(dword >> ((offset & 3) * 8))
}

/// Reads the word at `offset` (2-byte aligned) through a dword access.
pub fn read16(config: &mut impl ConfigRead, address: Address, offset: u8) -> u16 {
    let dword = config.read32(address.register(offset & !3));
    low_word(dword >> ((offset & 2) * 8))
}

fn probe(config: &mut impl ConfigRead, address: Address) -> Option<Function> {
    let id = config.read32(address.register(VENDOR_ID));
    let vendor_id = low_word(id);
    if vendor_id == INVALID_VENDOR || vendor_id == 0 {
        return None;
    }

    let class = config.read32(address.register(CLASS));
    let header = config.read32(address.register(HEADER_TYPE));

    Some(Function {
        address,
        vendor_id,
        device_id: low_word(id >> 16),
        class: low_byte(class >> 24),
        subclass: low_byte(class >> 16),
        prog_if: low_byte(class >> 8),
        revision: low_byte(class),
        header_type: low_byte(header >> 16) & 0x7f,
        multi_function: header & (0x80 << 16) != 0,
    })
}

/// What a scan of the bus found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scan {
    /// How many functions it wrote to the buffer.
    pub found: usize,
    /// There was a function that did not fit. Nobody knows then which
    /// functions share a device number or a page with those in the buffer.
    pub cut: bool,
}

/// Fills `out` with every present function, in bus/device/function order.
pub fn enumerate(config: &mut impl ConfigRead, out: &mut [Function]) -> Scan {
    let mut found = 0;

    for bus in 0..=u8::MAX {
        for device in 0..32 {
            let mut multi_function = false;
            for number in 0..8 {
                let Some(address) = Address::new(bus, device, number) else {
                    continue;
                };
                let Some(mut function) = probe(config, address) else {
                    if number == 0 {
                        break;
                    }
                    continue;
                };
                if number == 0 {
                    multi_function = function.multi_function;
                }
                function.multi_function = multi_function;

                let Some(slot) = out.get_mut(found) else {
                    return Scan { found, cut: true };
                };
                *slot = function;
                found += 1;

                if !multi_function {
                    break;
                }
            }
        }
    }

    Scan { found, cut: false }
}

/// The command register.
pub fn command(config: &mut impl ConfigRead, address: Address) -> u16 {
    low_word(config.read32(address.register(COMMAND)))
}

/// Sets the command register, leaving the status half untouched (its bits
/// are write-one-to-clear).
pub fn set_command(config: &mut impl ConfigSpace, address: Address, value: u16) {
    config.write32(address.register(COMMAND), u32::from(value));
}

/// Turns bus mastering off and leaves the rest as it is, so the device still
/// answers to its addresses.
pub fn stop_bus_master(config: &mut impl ConfigSpace, address: Address) {
    let bits = command(config, address);
    set_command(config, address, bits & !COMMAND_BUS_MASTER);
}

/// Turns off bus mastering before reboot, reads back the command register to
/// complete the access, and retries once if the device still has it enabled.
pub fn stop_bus_master_for_reboot(config: &mut impl ConfigSpace, address: Address) {
    stop_bus_master(config, address);
    let bits = command(config, address);
    if bits & COMMAND_BUS_MASTER != 0 {
        set_command(config, address, bits & !COMMAND_BUS_MASTER);
        command(config, address);
    }
}

/// A decoded base address register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bar {
    /// Not implemented (size 0), or the upper half of a 64-bit BAR.
    None,
    Memory {
        base: u64,
        size: u64,
        prefetchable: bool,
        is_64: bool,
    },
    Io {
        base: u32,
        size: u32,
    },
}

impl Bar {
    /// The memory it answers to. `None` for I/O, and for a BAR to which the
    /// firmware gave no address.
    pub fn memory(&self) -> Option<Range<u64>> {
        match *self {
            Self::Memory { base, size, .. } if base != 0 => Some(base..base.checked_add(size)?),
            Self::Memory { .. } | Self::Io { .. } | Self::None => None,
        }
    }

    /// The ports it answers to, in the same way.
    pub fn ports(&self) -> Option<Range<u32>> {
        match *self {
            Self::Io { base, size } if base != 0 => Some(base..base.checked_add(size)?),
            Self::Io { .. } | Self::Memory { .. } | Self::None => None,
        }
    }
}

/// Why a BAR could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarError {
    /// Index 6 or more.
    BadIndex,
    /// A 64-bit BAR starts in the last slot.
    NoUpperHalf,
    /// A memory BAR with a reserved type (1 or 3).
    ReservedType,
    /// The size probe returned an impossible mask, the address is no multiple
    /// of the size, or the end overflows.
    BadSize,
    /// The header has a type whose BARs are not known.
    UnknownHeader,
    /// Measuring needs decoding off, and this function must not lose it or
    /// did not turn it off.
    NotMeasured,
    /// The function names ranges in an Enhanced Allocation capability, which
    /// is not read.
    EnhancedAllocation,
}

impl fmt::Display for BarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadIndex => f.write_str("no such BAR"),
            Self::NoUpperHalf => f.write_str("64-bit BAR has no upper half"),
            Self::ReservedType => f.write_str("BAR has a reserved memory type"),
            Self::BadSize => f.write_str("BAR address or size is impossible"),
            Self::UnknownHeader => f.write_str("header type has unknown BARs"),
            Self::NotMeasured => f.write_str("BAR cannot be measured"),
            Self::EnhancedAllocation => f.write_str("Enhanced Allocation is not read"),
        }
    }
}

impl core::error::Error for BarError {}

/// The standard sizing probe: writes `ones` to the BAR dword at `register`,
/// reads back which bits stuck, and restores the value from before. Returns
/// that value and the bits.
fn probe_mask(config: &mut impl ConfigSpace, register: Register, ones: u32) -> (u32, u32) {
    let original = config.read32(register);
    config.write32(register, ones);
    let mask = config.read32(register);
    config.write32(register, original);

    (original, mask)
}

/// A BAR dword as read and probed.
struct BarDword {
    /// The BAR's index, 0–5.
    index: u8,
    /// The value before probing.
    original: u32,
    /// The bits that stuck when all ones were written.
    mask: u32,
}

impl BarDword {
    fn offset(&self) -> u8 {
        BAR0 + self.index * 4
    }
}

/// Whether the BAR dword `value` begins a 64-bit BAR.
fn is_wide(value: u32) -> bool {
    value & 0b111 == 0b100
}

/// Decodes the BAR that starts in slot `index`. The caller has turned decoding
/// off, and a 64-bit BAR has its upper half in the next slot.
fn decode(config: &mut impl ConfigSpace, address: Address, index: u8) -> Result<Bar, BarError> {
    let register = address.register(BAR0 + index * 4);
    let (original, mask) = probe_mask(config, register, u32::MAX);
    let low = BarDword {
        index,
        original,
        mask,
    };
    if original & 1 == 1 {
        return decode_io(&low);
    }

    let kind = (original >> 1) & 0x3;
    match kind {
        0 => decode_memory_32(&low),
        2 => decode_memory_64(config, address, &low),
        _ => Err(BarError::ReservedType),
    }
}

fn decode_io(low: &BarDword) -> Result<Bar, BarError> {
    let mask = low.mask & !0x3;
    if mask == 0 {
        return Ok(Bar::None);
    }

    let base = low.original & !0x3;
    let size = (!mask).wrapping_add(1) & 0xffff;
    if !size.is_power_of_two() || !base.is_multiple_of(size) || base.checked_add(size).is_none() {
        return Err(BarError::BadSize);
    }
    Ok(Bar::Io { base, size })
}

fn decode_memory_32(low: &BarDword) -> Result<Bar, BarError> {
    let mask = low.mask & !0xf;
    if mask == 0 {
        return Ok(Bar::None);
    }

    check(Bar::Memory {
        base: u64::from(low.original & !0xf),
        size: u64::from((!mask).wrapping_add(1)),
        prefetchable: low.original & 0x8 != 0,
        is_64: false,
    })
}

fn decode_memory_64(
    config: &mut impl ConfigSpace,
    address: Address,
    low: &BarDword,
) -> Result<Bar, BarError> {
    let high_register = address.register(low.offset() + 4);
    let (high_original, high_mask) = probe_mask(config, high_register, u32::MAX);
    let mask = (u64::from(high_mask) << 32) | u64::from(low.mask & !0xf);
    if mask == 0 {
        return Ok(Bar::None);
    }

    // A device can have fixed address bits above those that it decodes, so
    // only the lowest bit that stuck says something about the size.
    check(Bar::Memory {
        base: (u64::from(high_original) << 32) | u64::from(low.original & !0xf),
        size: mask.isolate_lowest_one(),
        prefetchable: low.original & 0x8 != 0,
        is_64: true,
    })
}

/// Refuses a memory BAR whose size is not a power of two, whose address is no
/// multiple of its size, or whose end overflows. A 32-bit BAR that passes ends
/// at 4 GiB at most, because its size divides that too.
fn check(bar: Bar) -> Result<Bar, BarError> {
    if let Bar::Memory { base, size, .. } = bar
        && (!size.is_power_of_two()
            || !base.is_multiple_of(size)
            || base.checked_add(size).is_none())
    {
        return Err(BarError::BadSize);
    }
    Ok(bar)
}

/// One entry in a function's capability list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub id: u8,
    /// Offset of the capability in configuration space.
    pub offset: u8,
}

/// The function's capabilities, in list order: at most `out.len()` and
/// [`MAX_CAPABILITIES`]. Returns the count.
pub fn capabilities(
    config: &mut impl ConfigRead,
    address: Address,
    out: &mut [Capability],
) -> usize {
    let mut count = 0;
    walk_capabilities(config, (address, out.len()), |_, offset, header| {
        if let Some(slot) = out.get_mut(count) {
            *slot = Capability {
                id: low_byte(header),
                offset,
            };
            count += 1;
        }
    });
    count
}

/// Visits each capability with the same header read that links it into the list.
fn walk_capabilities<C: ConfigRead>(
    config: &mut C,
    (address, limit): (Address, usize),
    mut visit: impl FnMut(&mut C, u8, u32),
) {
    let command_and_status = config.read32(address.register(COMMAND));
    if command_and_status & STATUS_CAPABILITIES == 0 {
        return;
    }

    let mut pointer = read8(config, address, CAPABILITIES_POINTER) & !3;
    for _ in 0..limit.min(MAX_CAPABILITIES) {
        if pointer < 0x40 {
            break;
        }
        let header = config.read32(address.register(pointer));
        visit(config, pointer, header);
        pointer = low_byte(header >> 8) & !3;
    }
}

#[cfg(test)]
mod tests;
