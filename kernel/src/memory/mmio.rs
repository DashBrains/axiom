//! Device memory (D1): uncached, permanent mappings of device registers in
//! a dedicated kernel window, and bounds-checked volatile access to them.

use super::{FRAME_SIZE, KERNEL_MANAGED_START, MEMORY, MemoryError};
use crate::arch::paging::DevicePage;

/// The MMIO window: level-4 entry 510, 2 GiB in (the heap is at its start,
/// the ring-0 stack pool 1 GiB in, the DMA window 3 GiB in).
pub(crate) const MMIO_BASE: u64 = KERNEL_MANAGED_START + 0x8000_0000;
/// 64 MiB of mappings at most.
pub(crate) const MMIO_PAGES: u64 = 16 * 1024;

/// A mapped range of device memory. Mappings are permanent, like the heap:
/// kernel paging only adds mappings.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MmioRange {
    virt: u64,
    len: u64,
}

/// Maps `[phys, phys + len)` of device memory, uncached. Refuses ranges
/// that are not page-aligned, overflow, overlap RAM (any `Usable` or
/// `Bootloader` region), or do not fit the window (D1).
pub(crate) fn map(phys: u64, len: u64) -> Result<MmioRange, MemoryError> {
    let end = phys.checked_add(len).ok_or(MemoryError::NotDeviceMemory)?;
    if len == 0 || !phys.is_multiple_of(FRAME_SIZE) {
        return Err(MemoryError::NotDeviceMemory);
    }
    let pages = len.div_ceil(FRAME_SIZE);

    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    let overlaps_ram = memory.regions.iter().any(|region| {
        use bootloader_api::info::MemoryRegionKind::{Bootloader, Usable};
        matches!(region.kind, Usable | Bootloader) && region.start < end && phys < region.end
    });
    if overlaps_ram {
        return Err(MemoryError::NotDeviceMemory);
    }
    if memory.mmio_pages + pages > MMIO_PAGES {
        return Err(MemoryError::WindowFull);
    }

    let virt = MMIO_BASE + memory.mmio_pages * FRAME_SIZE;
    for page in 0..pages {
        let device_page = DevicePage {
            virt: virt + page * FRAME_SIZE,
            phys: phys + page * FRAME_SIZE,
        };
        memory
            .page_table
            .map_mmio_page(device_page, &mut memory.frames)?;
        memory.mmio_pages += 1;
    }
    Ok(MmioRange { virt, len })
}

impl MmioRange {
    /// A view of `len` bytes at `offset`, if it lies inside the range.
    pub(crate) fn region(&self, offset: u64, len: usize) -> Option<MmioRegion> {
        let end = offset.checked_add(u64::try_from(len).ok()?)?;
        if end > self.len {
            return None;
        }
        let base = self.virt.checked_add(offset)?;
        Some(MmioRegion { base, len })
    }
}

/// A window onto device registers. Accesses outside it, or misaligned,
/// read as all-ones and are not written, like an absent device: the kernel
/// never turns a bad offset into a stray access.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MmioRegion {
    base: u64,
    len: usize,
}

impl MmioRegion {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The pointer to a `T` at `offset`, if it lies inside the region and
    /// its absolute address is naturally aligned: a region may start at any
    /// offset of its range, so alignment within the region is not enough.
    fn pointer<T>(&self, offset: usize) -> Option<*mut T> {
        let width = size_of::<T>();
        let end = offset.checked_add(width)?;
        if end > self.len {
            return None;
        }
        let address = usize::try_from(self.base).ok()?.checked_add(offset)?;
        if !address.is_multiple_of(width) {
            return None;
        }
        Some(core::ptr::with_exposed_provenance_mut(address))
    }

    fn read<T: Copy>(&self, offset: usize, absent: T) -> T {
        match self.pointer::<T>(offset) {
            // SAFETY: the pointer lies inside a permanent, uncached MMIO
            // mapping made by `map` and is naturally aligned (`pointer`);
            // volatile keeps the access exactly as written, as device
            // registers require.
            Some(pointer) => unsafe { core::ptr::read_volatile(pointer) },
            None => absent,
        }
    }

    fn write<T>(&self, offset: usize, value: T) {
        if let Some(pointer) = self.pointer::<T>(offset) {
            // SAFETY: as for `read`.
            unsafe { core::ptr::write_volatile(pointer, value) }
        }
    }

    pub(crate) fn read8(&self, offset: usize) -> u8 {
        self.read(offset, u8::MAX)
    }

    pub(crate) fn read16(&self, offset: usize) -> u16 {
        self.read(offset, u16::MAX)
    }

    pub(crate) fn read32(&self, offset: usize) -> u32 {
        self.read(offset, u32::MAX)
    }

    pub(crate) fn write8(&self, offset: usize, value: u8) {
        self.write(offset, value);
    }

    pub(crate) fn write16(&self, offset: usize, value: u16) {
        self.write(offset, value);
    }

    pub(crate) fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }
}
