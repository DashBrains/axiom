//! Adapts the bootloader handoff to the kernel's boot data.

use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::info::{MemoryRegion as LoaderRegion, MemoryRegionKind as LoaderKind};
use bootloader_api::{BootInfo, entry_point};

use super::framebuffer::Framebuffer;
use super::paging::KERNEL_MANAGED_START;
use crate::boot::{self, BootData, MemoryRegion, MemoryRegionKind};
use crate::memory;

pub(super) const BOOT_MAPPING_START: u64 = 0xffff_8000_0000_0000;

/// Asks the bootloader to map all physical memory, which the paging code uses
/// to reach page tables (docs/invariants.md P1), and to place every mapping it
/// chooses (kernel image, stack, boot info, framebuffer, physical alias) in
/// the upper half below level-4 entry 510. The lower half is left for the user
/// window, and entry 510 for kernel-managed mappings.
static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config.mappings.dynamic_range_start = Some(BOOT_MAPPING_START);
    config.mappings.dynamic_range_end = Some(KERNEL_MANAGED_START - 1);
    config
};

entry_point!(start, config = &BOOTLOADER_CONFIG);

/// Hands the bootloader's data to the common boot sequence. The bootloader is
/// trusted for the memory map, the physical-memory mapping it was configured
/// to make, the extent of the archive, and the framebuffer's base address and
/// mapped length.
fn start(info: &'static mut BootInfo) -> ! {
    let framebuffer_mapping = info.framebuffer.as_ref().map(|buffer| {
        let start = buffer.buffer().as_ptr().addr() as u64;
        let Some(end) = start.checked_add(buffer.info().byte_len as u64) else {
            panic!("framebuffer mapping address overflows");
        };
        start..end
    });
    let framebuffer = info.framebuffer.take().and_then(Framebuffer::from_loader);
    let info: &'static BootInfo = info;
    let data = BootData {
        regions: RegionMap(&info.memory_regions),
        physical_memory_offset: info.physical_memory_offset.into_option(),
        archive: boot_archive(info),
        acpi_root: info.rsdp_addr.into_option(),
        framebuffer_mapping,
        framebuffer,
    };
    boot::kernel_main(data)
}

/// Read-only view of the full, permanently mapped boot memory map.
#[derive(Clone, Copy)]
pub(crate) struct RegionMap(&'static [LoaderRegion]);

impl RegionMap {
    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = MemoryRegion> + Clone {
        self.0.iter().map(region)
    }

    pub(crate) fn len(self) -> usize {
        self.0.len()
    }

    /// A made-up map, which stays allocated.
    #[cfg(feature = "test-memory")]
    pub(crate) fn synthetic(regions: &[MemoryRegion]) -> Self {
        let regions = regions.iter().map(|region| LoaderRegion {
            start: region.start,
            end: region.end,
            kind: match region.kind {
                MemoryRegionKind::Usable => LoaderKind::Usable,
                MemoryRegionKind::KernelReserved => LoaderKind::Bootloader,
                MemoryRegionKind::FirmwareRam => LoaderKind::UnknownUefi(5),
                MemoryRegionKind::DeviceMemory => LoaderKind::UnknownUefi(11),
                MemoryRegionKind::OtherReserved => LoaderKind::UnknownUefi(0),
            },
        });
        Self(alloc::vec::Vec::leak(regions.collect()))
    }

    #[cfg(feature = "test-memory")]
    pub(crate) fn backing_address(self) -> u64 {
        self.0.as_ptr().addr() as u64
    }
}

/// Memory the bootloader itself uses becomes `KernelReserved`, because the
/// kernel keeps running on it (P2).
fn region(region: &LoaderRegion) -> MemoryRegion {
    let kind = match region.kind {
        LoaderKind::Usable => MemoryRegionKind::Usable,
        LoaderKind::Bootloader => MemoryRegionKind::KernelReserved,
        LoaderKind::UnknownUefi(5 | 6 | 9 | 10) => MemoryRegionKind::FirmwareRam,
        LoaderKind::UnknownUefi(11 | 12) => MemoryRegionKind::DeviceMemory,
        LoaderKind::UnknownUefi(_) | LoaderKind::UnknownBios(_) => MemoryRegionKind::OtherReserved,
        _ => MemoryRegionKind::OtherReserved,
    };

    MemoryRegion {
        start: region.start,
        end: region.end,
        kind,
    }
}

fn boot_archive(info: &BootInfo) -> Option<&'static [u8]> {
    let address = memory::to_usize(info.ramdisk_addr.into_option()?);
    let length = usize::try_from(info.ramdisk_len).ok()?;
    // SAFETY: the bootloader maps the whole archive at a nonzero address in
    // the kernel's half and reports its frames as reserved, so the bytes stay
    // valid for the life of the kernel, which only ever reads them (U10).
    let bytes =
        unsafe { core::slice::from_raw_parts(core::ptr::with_exposed_provenance(address), length) };
    Some(bytes)
}
