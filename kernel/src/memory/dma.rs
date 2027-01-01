//! DMA pages (D2): zeroed RAM frames mapped into a dedicated kernel window,
//! handed to a driver with their physical address.
//!
//! Drivers get the window address, never the physical-memory alias. The
//! pages are permanent (kernel paging only adds mappings) and stay owned by
//! the driver that allocated them, which pins them for every request.

use super::{FRAME_SIZE, MEMORY, MemoryError};
use crate::arch::paging::{KERNEL_MANAGED_START, KernelPage};

/// DMA starts 3 GiB into the managed kernel mapping window.
pub(crate) const DMA_BASE: u64 = KERNEL_MANAGED_START + 0xc000_0000;
/// 1 MiB at most.
pub(crate) const DMA_PAGES: u64 = 256;

/// A DMA page: where the kernel reaches it, and where the device does.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DmaPage {
    pub virt: u64,
    pub phys: u64,
}

/// Allocates, zeroes, and maps one DMA page.
pub(crate) fn allocate() -> Result<DmaPage, MemoryError> {
    let mut memory = MEMORY.lock();
    let memory = memory.as_mut().ok_or(MemoryError::NotInitialized)?;
    if memory.dma_pages >= DMA_PAGES {
        return Err(MemoryError::WindowFull);
    }

    let frame = memory
        .frames
        .allocate_kernel()
        .ok_or(MemoryError::OutOfFrames)?;
    memory.page_table.fill_frame(&frame, |bytes| bytes.fill(0));
    let phys = frame.start_address();
    let virt = DMA_BASE + memory.dma_pages * FRAME_SIZE;
    memory
        .page_table
        .map_data_page(KernelPage { virt, frame }, &mut memory.frames)?;

    memory.dma_pages += 1;
    Ok(DmaPage { virt, phys })
}
