//! Device memory (M13; ADR 0016; D1): uncached, permanent mappings of
//! device registers in a dedicated kernel window, and bounds-checked
//! volatile access to them.

use super::{FRAME_SIZE, KERNEL_MANAGED_START, MEMORY, MemoryError};

/// The MMIO window: level-4 entry 510, 2 GiB in (the heap is at its start,
/// the ring-0 stack pool 1 GiB in, the DMA window 3 GiB in).
pub const MMIO_BASE: u64 = KERNEL_MANAGED_START + 0x8000_0000;
/// 64 MiB of mappings at most.
pub const MMIO_PAGES: u64 = 16 * 1024;

/// A mapped range of device memory. Mappings are permanent, like the heap:
/// kernel paging only adds mappings.
#[derive(Clone, Copy, Debug)]
pub struct MmioRange {
    virt: u64,
    len: u64,
}

/// Maps `[phys, phys + len)` of device memory, uncached. Refuses ranges
/// that are not page-aligned, overflow, overlap RAM (any `Usable` or
/// `Bootloader` region), or do not fit the window (D1).
pub fn map(phys: u64, len: u64) -> Result<MmioRange, MemoryError> {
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
        memory.page_table.map_mmio_page(
            virt + page * FRAME_SIZE,
            phys + page * FRAME_SIZE,
            &mut memory.frames,
        )?;
        memory.mmio_pages += 1;
    }
    Ok(MmioRange { virt, len })
}

impl MmioRange {
    /// A view of `len` bytes at `offset`, if it lies inside the range.
    pub fn region(&self, offset: u64, len: usize) -> Option<MmioRegion> {
        let end = offset.checked_add(len as u64)?;
        (end <= self.len).then_some(MmioRegion {
            base: self.virt + offset,
            len,
        })
    }
}

/// A window onto device registers. Accesses outside it, or misaligned,
/// read as all-ones and are not written, like an absent device: the kernel
/// never turns a bad offset into a stray access.
#[derive(Clone, Copy, Debug)]
pub struct MmioRegion {
    base: u64,
    len: usize,
}

impl MmioRegion {
    pub fn len(&self) -> usize {
        self.len
    }

    fn pointer<T>(&self, offset: usize) -> Option<*mut T> {
        let width = core::mem::size_of::<T>();
        let end = offset.checked_add(width)?;
        (end <= self.len && offset.is_multiple_of(width)).then(|| {
            core::ptr::with_exposed_provenance_mut((self.base as usize).wrapping_add(offset))
        })
    }

    fn read<T: Copy>(&self, offset: usize, absent: T) -> T {
        match self.pointer::<T>(offset) {
            // SAFETY: the pointer lies inside a permanent, uncached MMIO
            // mapping made by `map` and is naturally aligned; volatile keeps
            // the access exactly as written, as device registers require.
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

    pub fn read8(&self, offset: usize) -> u8 {
        self.read(offset, u8::MAX)
    }

    pub fn read16(&self, offset: usize) -> u16 {
        self.read(offset, u16::MAX)
    }

    pub fn read32(&self, offset: usize) -> u32 {
        self.read(offset, u32::MAX)
    }

    pub fn write8(&self, offset: usize, value: u8) {
        self.write(offset, value);
    }

    pub fn write16(&self, offset: usize, value: u16) {
        self.write(offset, value);
    }

    pub fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }
}
