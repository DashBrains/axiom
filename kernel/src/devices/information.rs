//! What a program can read of a function: its number and its `DeviceInfo`
//! record. All of it comes from the survey of the boot, and none from the
//! device.

use abi::device::{
    BAR_COUNT, BAR_IO, BAR_MEMORY, BAR_PREFETCHABLE, BarInfo, DeviceInfo, DeviceState,
    FLAG_COHERENT,
};
use pci::{Bar, Function, Survey};

use crate::arch;
use crate::memory::frame::FRAME_SIZE;

/// The functions that are assigned together with the described one.
pub(super) struct Group {
    pub(super) functions: u32,
    pub(super) state: DeviceState,
    /// Pages that their drivers have pinned.
    pub(super) pinned: u64,
}

/// The device number of ADR 0060. Its segment, above bit 15, is always 0,
/// because the kernel reads only the first one.
pub(super) fn number_of(address: pci::Address) -> u64 {
    let pci::Address {
        bus,
        device,
        function,
    } = address;
    u64::from(bus) << 8 | u64::from(device) << 3 | u64::from(function)
}

/// The function with a device number. `None` for a segment that the kernel
/// does not read.
pub(crate) fn address_of(number: u64) -> Option<pci::Address> {
    let [low, bus] = u16::try_from(number).ok()?.to_le_bytes();
    pci::Address::new(bus, low >> 3, low & 0b111)
}

pub(super) fn record(survey: &Survey, group: Group) -> DeviceInfo {
    let Function {
        address,
        vendor_id,
        device_id,
        class,
        subclass,
        prog_if,
        revision,
        ..
    } = survey.function;
    let mut bars = [BarInfo::default(); BAR_COUNT];
    for (index, bar) in (0..pci::BAR_COUNT).zip(&mut bars) {
        *bar = bar_info(survey, index);
    }

    DeviceInfo {
        number: number_of(address),
        vendor: vendor_id,
        device: device_id,
        class: u32::from_be_bytes([class, subclass, prog_if, revision]),
        subsystem_vendor: survey.subsystem.vendor,
        subsystem: survey.subsystem.device,
        functions: group.functions,
        state: group.state as u32,
        flags: if arch::HAS_COHERENT_DEVICES {
            FLAG_COHERENT
        } else {
            0
        },
        pinned: group.pinned * FRAME_SIZE,
        reserved: 0,
        bars,
    }
}

/// A BAR that the boot could not measure looks like none, because nothing of
/// it can be given out.
fn bar_info(survey: &Survey, index: u8) -> BarInfo {
    let (length, flags) = match survey.bars.get(index) {
        Ok(Bar::Memory {
            size, prefetchable, ..
        }) => {
            let prefetchable = if prefetchable { BAR_PREFETCHABLE } else { 0 };
            (size, BAR_MEMORY | prefetchable)
        }
        Ok(Bar::Io { size, .. }) => (u64::from(size), BAR_IO),
        Ok(Bar::None) | Err(_) => (0, 0),
    };
    BarInfo {
        length,
        flags,
        reserved: 0,
    }
}
