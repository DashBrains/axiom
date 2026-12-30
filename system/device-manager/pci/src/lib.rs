//! PCI discovery: bounded enumeration, BAR decoding, and capability walking
//! over a [`ConfigSpace`] that the platform provides (the kernel uses x86
//! configuration mechanism #1).
//!
//! Everything a device reports is untrusted:
//! - enumeration visits at most 256 buses × 32 devices × 8 functions and
//!   stops at the caller's buffer;
//! - BAR sizes come from the standard write-ones probe, done with decoding
//!   disabled and the original values restored;
//! - capability lists are followed for at most [`MAX_CAPABILITIES`] entries,
//!   only through dword-aligned pointers past the standard header, so a
//!   cycle or a wild pointer ends the walk instead of looping.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod message;

use core::fmt;

pub use message::{
    BarRegion, Mask, Message, MessageCapabilities, MessageError, Msi, Msix, MsixLayout, MsixSetup,
    MsixTable,
};

/// Location of one PCI function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

/// Access to configuration space (the first 256 bytes of each function).
/// Offsets are aligned to the access width; implementations may assume it.
pub trait ConfigSpace {
    fn read32(&mut self, register: Register) -> u32;
    fn write32(&mut self, register: Register, value: u32);

    /// Writes one aligned word at its byte offset, without writing its neighbor.
    fn write16(&mut self, register: Register, value: u16);
}

const VENDOR_ID: u8 = 0x00;
const COMMAND: u8 = 0x04;
const CLASS: u8 = 0x08;
const HEADER_TYPE: u8 = 0x0c;
const BAR0: u8 = 0x10;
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    pub address: Address,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    /// The header layout (0 = endpoint, 1 = PCI-to-PCI bridge), without the
    /// multi-function bit.
    pub header_type: u8,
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
pub fn read8(config: &mut impl ConfigSpace, address: Address, offset: u8) -> u8 {
    let dword = config.read32(address.register(offset & !3));
    low_byte(dword >> ((offset & 3) * 8))
}

/// Reads the word at `offset` (2-byte aligned) through a dword access.
pub fn read16(config: &mut impl ConfigSpace, address: Address, offset: u8) -> u16 {
    let dword = config.read32(address.register(offset & !3));
    low_word(dword >> ((offset & 2) * 8))
}

fn probe(config: &mut impl ConfigSpace, address: Address) -> Option<Function> {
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
        header_type: low_byte(header >> 16) & 0x7f,
    })
}

fn is_multifunction(config: &mut impl ConfigSpace, address: Address) -> bool {
    config.read32(address.register(HEADER_TYPE)) & (0x80 << 16) != 0
}

/// Fills `out` with every present function, in bus/device/function order,
/// and returns how many it found (at most `out.len()`).
pub fn enumerate(config: &mut impl ConfigSpace, out: &mut [Function]) -> usize {
    let mut found = 0;

    for bus in 0..=u8::MAX {
        for device in 0..32 {
            for number in 0..8 {
                let Some(address) = Address::new(bus, device, number) else {
                    continue;
                };
                let Some(function) = probe(config, address) else {
                    if number == 0 {
                        break;
                    }
                    continue;
                };

                let Some(slot) = out.get_mut(found) else {
                    return found;
                };
                *slot = function;
                found += 1;

                if number == 0 && !is_multifunction(config, address) {
                    break;
                }
            }
        }
    }

    found
}

/// The command register.
pub fn command(config: &mut impl ConfigSpace, address: Address) -> u16 {
    low_word(config.read32(address.register(COMMAND)))
}

/// Sets the command register, leaving the status half untouched (its bits
/// are write-one-to-clear).
pub fn set_command(config: &mut impl ConfigSpace, address: Address, value: u16) {
    config.write32(address.register(COMMAND), u32::from(value));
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

/// Why a BAR could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarError {
    /// Index 6 or more, or a 64-bit BAR starting in slot 5.
    BadIndex,
    /// A memory BAR with a reserved type (1 or 3).
    ReservedType,
    /// The size probe returned an impossible mask, or base + size overflows.
    BadSize,
}

impl fmt::Display for BarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadIndex => f.write_str("no such BAR"),
            Self::ReservedType => f.write_str("BAR has a reserved memory type"),
            Self::BadSize => f.write_str("BAR size is impossible"),
        }
    }
}

impl core::error::Error for BarError {}

/// Decodes BAR `index` of a type-0 function, sizing it with decoding
/// disabled and restoring the original values afterwards. The upper half of
/// a 64-bit BAR is [`Bar::None`], and is not probed.
///
/// # Errors
///
/// Returns [`BarError`] if `index` is not a BAR (or a 64-bit BAR starts in
/// the last slot), the BAR has a reserved memory type, or its probed size is
/// not a power of two or runs past the end of the address space.
pub fn bar(config: &mut impl ConfigSpace, address: Address, index: u8) -> Result<Bar, BarError> {
    if index >= BAR_COUNT {
        return Err(BarError::BadIndex);
    }
    if is_upper_half(config, address, index) {
        return Ok(Bar::None);
    }

    let saved_command = command(config, address);
    set_command(
        config,
        address,
        saved_command & !(COMMAND_IO | COMMAND_MEMORY),
    );

    let result = decode(config, address, index);

    set_command(config, address, saved_command);
    result
}

/// Whether BAR `index` is the upper dword of a 64-bit BAR. Walks the BARs
/// from the first, because an upper half holds an address that can look like
/// a BAR of any type. Reads only: nothing is probed or written.
fn is_upper_half(config: &mut impl ConfigSpace, address: Address, index: u8) -> bool {
    let mut slot = 0;
    while slot < index {
        let value = config.read32(address.register(BAR0 + slot * 4));
        let is_memory = value & 1 == 0;
        let is_64 = is_memory && (value >> 1) & 0x3 == 2;
        if !is_64 {
            slot += 1;
            continue;
        }

        if slot + 1 == index {
            return true;
        }
        slot += 2;
    }
    false
}

/// The standard sizing probe: writes all ones to the BAR dword at `register`,
/// reads back which bits stuck, and restores `original`.
fn probe_mask(config: &mut impl ConfigSpace, register: Register, original: u32) -> u32 {
    config.write32(register, u32::MAX);
    let mask = config.read32(register);
    config.write32(register, original);

    mask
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

fn decode(config: &mut impl ConfigSpace, address: Address, index: u8) -> Result<Bar, BarError> {
    let register = address.register(BAR0 + index * 4);
    let original = config.read32(register);
    let mask = probe_mask(config, register, original);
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

    let size = (!mask).wrapping_add(1) & 0xffff;
    if size == 0 || !size.is_power_of_two() {
        return Err(BarError::BadSize);
    }
    Ok(Bar::Io {
        base: low.original & !0x3,
        size,
    })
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
    if low.index + 1 >= BAR_COUNT {
        return Err(BarError::BadIndex);
    }

    let high_register = address.register(low.offset() + 4);
    let high_original = config.read32(high_register);
    let high_mask = probe_mask(config, high_register, high_original);
    let mask = (u64::from(high_mask) << 32) | u64::from(low.mask & !0xf);
    if mask == 0 {
        return Ok(Bar::None);
    }

    check(Bar::Memory {
        base: (u64::from(high_original) << 32) | u64::from(low.original & !0xf),
        size: (!mask).wrapping_add(1),
        prefetchable: low.original & 0x8 != 0,
        is_64: true,
    })
}

/// Refuses a memory BAR whose size is not a power of two or whose end
/// overflows.
fn check(bar: Bar) -> Result<Bar, BarError> {
    if let Bar::Memory { base, size, .. } = bar
        && (size == 0 || !size.is_power_of_two() || base.checked_add(size).is_none())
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
    config: &mut impl ConfigSpace,
    address: Address,
    out: &mut [Capability],
) -> usize {
    let command_and_status = config.read32(address.register(COMMAND));
    if command_and_status & STATUS_CAPABILITIES == 0 {
        return 0;
    }

    let mut pointer = read8(config, address, CAPABILITIES_POINTER) & !3;
    let mut count = 0;
    while pointer >= 0x40 && count < MAX_CAPABILITIES {
        let header = config.read32(address.register(pointer));
        let Some(slot) = out.get_mut(count) else {
            break;
        };
        *slot = Capability {
            id: low_byte(header),
            offset: pointer,
        };
        count += 1;
        pointer = low_byte(header >> 8) & !3;
    }
    count
}

#[cfg(test)]
mod tests;
