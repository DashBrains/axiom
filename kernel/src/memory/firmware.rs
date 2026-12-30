//! Checked copies of firmware RAM through the permanent physical alias.

use alloc::vec::Vec;
use core::ops::Range;

use crate::arch;
use crate::boot::{MemoryRegion, MemoryRegionKind};

use super::MEMORY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirmwareCopyError {
    NotInitialized,
    InvalidRange,
    OutOfMemory,
}

/// Copies only bytes covered by firmware RAM. A conflicting region or a
/// gap is refused before the physical alias is dereferenced.
pub(crate) fn copy_firmware(address: u64, length: usize) -> Result<Vec<u8>, FirmwareCopyError> {
    let invalid = FirmwareCopyError::InvalidRange;
    let physical_end = address.checked_add(length as u64).ok_or(invalid)?;
    if address == 0 || length == 0 || isize::try_from(length).is_err() {
        return Err(invalid);
    }

    let range = address..physical_end;
    let virtual_start = {
        let memory = MEMORY.lock();
        let memory = memory.as_ref().ok_or(FirmwareCopyError::NotInitialized)?;
        if memory
            .framebuffer
            .as_ref()
            .is_some_and(|display| display.start < range.end && range.start < display.end)
            || !covered_by_firmware(memory.regions.iter(), &range)
        {
            return Err(invalid);
        }
        let end = memory
            .physical_memory_offset
            .checked_add(physical_end)
            .ok_or(invalid)?;
        end - length as u64
    };

    let mut copy = Vec::new();
    copy.try_reserve_exact(length)
        .map_err(|_| FirmwareCopyError::OutOfMemory)?;
    copy.resize(length, 0);

    // SAFETY: the bootloader's permanent alias covers the entire validated
    // range. The firmware never shares these frames with the heap. The
    // destination is an independent allocation of exactly these bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(arch::pointer_at(virtual_start), copy.as_mut_ptr(), length)
    };
    Ok(copy)
}

fn covered_by_firmware(
    regions: impl Iterator<Item = MemoryRegion> + Clone,
    range: &Range<u64>,
) -> bool {
    if regions.clone().any(|region| {
        region.kind != MemoryRegionKind::FirmwareRam
            && region.start < region.end
            && region.start < range.end
            && range.start < region.end
    }) {
        return false;
    }

    let mut covered = range.start;
    while covered < range.end {
        let next = regions
            .clone()
            .filter(|region| {
                region.kind == MemoryRegionKind::FirmwareRam
                    && region.start <= covered
                    && covered < region.end
            })
            .map(|region| region.end)
            .max();
        let Some(end) = next else {
            return false;
        };
        covered = end;
    }
    true
}

#[cfg(feature = "test-memory")]
pub(crate) fn test_firmware_coverage() {
    use MemoryRegionKind::{FirmwareRam, OtherReserved};

    let first = MemoryRegion {
        start: 0x1000,
        end: 0x2000,
        kind: FirmwareRam,
    };
    let second = MemoryRegion {
        start: 0x2000,
        end: 0x3000,
        kind: FirmwareRam,
    };
    let range = 0x1fff..0x2001;
    assert!(covered_by_firmware([second, first].into_iter(), &range));

    let gap = MemoryRegion {
        start: 0x2001,
        ..second
    };
    assert!(!covered_by_firmware([first, gap].into_iter(), &range));

    let conflict = MemoryRegion {
        start: 0x2000,
        end: 0x2001,
        kind: OtherReserved,
    };
    assert!(!covered_by_firmware(
        [first, second, conflict].into_iter(),
        &range
    ));
}
