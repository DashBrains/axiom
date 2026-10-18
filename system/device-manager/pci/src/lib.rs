//! PCI discovery (M13; ADR 0016): bounded enumeration, BAR decoding, and
//! capability walking over a [`ConfigSpace`] that the platform provides
//! (the kernel uses x86 configuration mechanism #1).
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

/// Access to configuration space (the first 256 bytes of each function).
/// Offsets are dword-aligned; implementations may assume it.
pub trait ConfigSpace {
    fn read32(&mut self, address: Address, offset: u8) -> u32;
    fn write32(&mut self, address: Address, offset: u8, value: u32);
}

const VENDOR_ID: u8 = 0x00;
const COMMAND: u8 = 0x04;
const CLASS: u8 = 0x08;
const HEADER_TYPE: u8 = 0x0c;
const BAR0: u8 = 0x10;
const CAPABILITIES_POINTER: u8 = 0x34;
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

/// Reads an aligned byte, word, or dword through dword accesses.
pub fn read8(config: &mut impl ConfigSpace, address: Address, offset: u8) -> u8 {
    (config.read32(address, offset & !3) >> ((offset & 3) * 8)) as u8
}

pub fn read16(config: &mut impl ConfigSpace, address: Address, offset: u8) -> u16 {
    (config.read32(address, offset & !3) >> ((offset & 2) * 8)) as u16
}

fn probe(config: &mut impl ConfigSpace, address: Address) -> Option<Function> {
    let id = config.read32(address, VENDOR_ID);
    let vendor_id = id as u16;
    if vendor_id == INVALID_VENDOR || vendor_id == 0 {
        return None;
    }
    let class = config.read32(address, CLASS);
    let header = config.read32(address, HEADER_TYPE);
    Some(Function {
        address,
        vendor_id,
        device_id: (id >> 16) as u16,
        class: (class >> 24) as u8,
        subclass: (class >> 16) as u8,
        prog_if: (class >> 8) as u8,
        header_type: ((header >> 16) as u8) & 0x7f,
    })
}

fn is_multifunction(config: &mut impl ConfigSpace, address: Address) -> bool {
    config.read32(address, HEADER_TYPE) & (0x80 << 16) != 0
}

/// Fills `out` with every present function, in bus/device/function order,
/// and returns how many it found (at most `out.len()`).
pub fn enumerate(config: &mut impl ConfigSpace, out: &mut [Function]) -> usize {
    let mut found = 0;
    for bus in 0..=u8::MAX {
        for device in 0..32 {
            let Some(first) = Address::new(bus, device, 0) else {
                continue;
            };
            let Some(function) = probe(config, first) else {
                continue;
            };
            let functions = if is_multifunction(config, first) {
                8
            } else {
                1
            };
            let mut record = |function: Function| match out.get_mut(found) {
                Some(slot) => {
                    *slot = function;
                    found += 1;
                    true
                }
                None => false,
            };
            if !record(function) {
                return found;
            }
            for number in 1..functions {
                let Some(address) = Address::new(bus, device, number) else {
                    continue;
                };
                if let Some(function) = probe(config, address)
                    && !record(function)
                {
                    return found;
                }
            }
        }
    }
    found
}

pub fn command(config: &mut impl ConfigSpace, address: Address) -> u16 {
    config.read32(address, COMMAND) as u16
}

/// Sets the command register, leaving the status half untouched (its bits
/// are write-one-to-clear).
pub fn set_command(config: &mut impl ConfigSpace, address: Address, value: u16) {
    config.write32(address, COMMAND, u32::from(value));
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

/// Decodes BAR `index` of a type-0 function, sizing it with decoding
/// disabled and restoring the original values afterwards. The upper half of
/// a 64-bit BAR is [`Bar::None`], and is not probed.
pub fn bar(config: &mut impl ConfigSpace, address: Address, index: u8) -> Result<Bar, BarError> {
    if index >= BAR_COUNT {
        return Err(BarError::BadIndex);
    }
    if is_upper_half(config, address, index) {
        return Ok(Bar::None);
    }

    let offset = BAR0 + index * 4;
    let original = config.read32(address, offset);
    let saved_command = command(config, address);
    set_command(
        config,
        address,
        saved_command & !(COMMAND_IO | COMMAND_MEMORY),
    );
    let result = decode(config, address, offset, original, index);
    set_command(config, address, saved_command);
    result
}

/// Whether BAR `index` is the upper dword of a 64-bit BAR. Walks the BARs
/// from the first, because an upper half holds an address that can look like
/// a BAR of any type. Reads only: nothing is probed or written.
fn is_upper_half(config: &mut impl ConfigSpace, address: Address, index: u8) -> bool {
    let mut slot = 0;
    while slot < index {
        let value = config.read32(address, BAR0 + slot * 4);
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

fn decode(
    config: &mut impl ConfigSpace,
    address: Address,
    offset: u8,
    original: u32,
    index: u8,
) -> Result<Bar, BarError> {
    config.write32(address, offset, u32::MAX);
    let mask = config.read32(address, offset);
    config.write32(address, offset, original);
    if original & 1 == 1 {
        let mask = mask & !0x3;
        if mask == 0 {
            return Ok(Bar::None);
        }
        let size = (!mask).wrapping_add(1) & 0xffff;
        if size == 0 || !size.is_power_of_two() {
            return Err(BarError::BadSize);
        }
        return Ok(Bar::Io {
            base: original & !0x3,
            size,
        });
    }
    let kind = (original >> 1) & 0x3;
    let prefetchable = original & 0x8 != 0;
    match kind {
        0 => {
            let mask = mask & !0xf;
            if mask == 0 {
                return Ok(Bar::None);
            }
            let size = u64::from((!mask).wrapping_add(1));
            let base = u64::from(original & !0xf);
            check(Bar::Memory {
                base,
                size,
                prefetchable,
                is_64: false,
            })
        }
        2 => {
            if index + 1 >= BAR_COUNT {
                return Err(BarError::BadIndex);
            }
            let high_offset = offset + 4;
            let high_original = config.read32(address, high_offset);
            config.write32(address, high_offset, u32::MAX);
            let high_mask = config.read32(address, high_offset);
            config.write32(address, high_offset, high_original);
            let mask = (u64::from(high_mask) << 32) | u64::from(mask & !0xf);
            if mask == 0 {
                return Ok(Bar::None);
            }
            let size = (!mask).wrapping_add(1);
            let base = (u64::from(high_original) << 32) | u64::from(original & !0xf);
            check(Bar::Memory {
                base,
                size,
                prefetchable,
                is_64: true,
            })
        }
        _ => Err(BarError::ReservedType),
    }
}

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
    let status = config.read32(address, COMMAND);
    if status & STATUS_CAPABILITIES == 0 {
        return 0;
    }
    let mut pointer = read8(config, address, CAPABILITIES_POINTER) & !3;
    let mut count = 0;
    while pointer >= 0x40 && count < MAX_CAPABILITIES {
        let header = config.read32(address, pointer);
        let Some(slot) = out.get_mut(count) else {
            break;
        };
        *slot = Capability {
            id: header as u8,
            offset: pointer,
        };
        count += 1;
        pointer = ((header >> 8) as u8) & !3;
    }
    count
}

#[cfg(test)]
mod tests;
