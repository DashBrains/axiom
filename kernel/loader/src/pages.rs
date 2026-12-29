//! Loader-owned page allocations and reversible firmware protection.

use core::ops::Range;
use core::ptr::NonNull;
use core::slice;
use loader_core::{Image, Permissions};
use uefi::boot::{self, AllocateType, MemoryAttribute, MemoryType, PAGE_SIZE};
use uefi::proto::security::MemoryProtection;
use uefi::{Handle, Status};

use crate::{FirmwareResult, report_firmware_failure};

pub(crate) struct Pages {
    pointer: NonNull<u8>,
    len: usize,
}

impl Pages {
    pub(crate) fn allocate(kind: MemoryType, len: usize) -> uefi::Result<Self> {
        let count = len.div_ceil(PAGE_SIZE);
        let pointer = boot::allocate_pages(AllocateType::AnyPages, kind, count)?;

        // SAFETY: the allocation is uniquely owned and contains at least
        // len bytes. Initialize them before producing a Rust byte slice.
        unsafe { pointer.write_bytes(0, len) };

        Ok(Self { pointer, len })
    }

    pub(crate) fn pointer(&self) -> NonNull<u8> {
        self.pointer
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: len bytes are initialized, and this borrow has exclusive
        // access to the live allocation until it ends.
        unsafe { slice::from_raw_parts_mut(self.pointer.as_ptr(), self.len) }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: this owner frees its allocation once. No references or
        // firmware uses of these bytes survive this drop.
        let freed = unsafe { boot::free_pages(self.pointer, self.len.div_ceil(PAGE_SIZE)) };
        if let Err(error) = freed {
            // The firmware refused to reclaim a loader-owned allocation.
            // Reset instead of returning to it with resources still claimed.
            let status = report_firmware_failure("free loader pages for", error.status());
            crate::firmware::reset(status);
        }
    }
}

pub(crate) struct KernelPages {
    pages: Pages,
    original: Option<(Handle, MemoryAttribute)>,
}

impl KernelPages {
    pub(crate) fn allocate(len: usize) -> uefi::Result<Self> {
        let pages = Pages::allocate(MemoryType::LOADER_CODE, len)?;
        Ok(Self {
            pages,
            original: None,
        })
    }

    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        self.pages.bytes()
    }

    pub(crate) fn address(&self) -> usize {
        self.pages.pointer.as_ptr().addr()
    }

    pub(crate) fn protect(&mut self, image: &Image<'_>) -> Result<(), Status> {
        let handle = match boot::get_handle_for_protocol::<MemoryProtection>() {
            Ok(handle) => handle,
            Err(error) if error.status() == Status::NOT_FOUND => return Ok(()),
            Err(error) => {
                return Err(report_firmware_failure(
                    "find memory protection for",
                    error.status(),
                ));
            }
        };
        let mut protocol = boot::open_protocol_exclusive::<MemoryProtection>(handle)
            .at("open memory protection for")?;

        let entire = self.physical(0..self.pages.len);
        let original = protocol
            .get_memory_attributes(entire)
            .at("read page attributes for")?;
        self.original = Some((handle, original));

        let mut gap_start = 0;
        for (range, permissions) in image.regions() {
            if gap_start < range.start {
                apply(
                    &mut protocol,
                    self.physical(gap_start..range.start),
                    Permissions::Constants,
                )
                .at("protect kernel gap for")?;
            }
            gap_start = range.end;
            apply(&mut protocol, self.physical(range), permissions)
                .at("protect kernel segment for")?;
        }
        if gap_start < self.pages.len {
            apply(
                &mut protocol,
                self.physical(gap_start..self.pages.len),
                Permissions::Constants,
            )
            .at("protect kernel gap for")?;
        }

        Ok(())
    }

    fn restore(&mut self) -> Result<(), Status> {
        let Some((handle, original)) = self.original.take() else {
            return Ok(());
        };
        let mut protocol = boot::open_protocol_exclusive::<MemoryProtection>(handle)
            .at("reopen memory protection for")?;
        let entire = self.physical(0..self.pages.len);
        set_attributes(&mut protocol, entire, original).at("restore page attributes for")
    }

    fn physical(&self, range: Range<usize>) -> Range<u64> {
        let base = self.address() as u64;
        base + range.start as u64..base + range.end as u64
    }
}

impl Drop for KernelPages {
    fn drop(&mut self) {
        // Restore attributes before Rust drops and frees the inner Pages.
        if let Err(status) = self.restore() {
            crate::firmware::reset(status);
        }
    }
}

fn apply(
    protocol: &mut MemoryProtection,
    range: Range<u64>,
    permissions: Permissions,
) -> uefi::Result {
    let attributes = match permissions {
        Permissions::Code => MemoryAttribute::READ_ONLY,
        Permissions::Constants => MemoryAttribute::READ_ONLY | MemoryAttribute::EXECUTE_PROTECT,
        Permissions::Data => MemoryAttribute::EXECUTE_PROTECT,
    };
    set_attributes(protocol, range, attributes)
}

fn set_attributes(
    protocol: &mut MemoryProtection,
    range: Range<u64>,
    desired: MemoryAttribute,
) -> uefi::Result {
    let managed = MemoryAttribute::READ_ONLY
        | MemoryAttribute::EXECUTE_PROTECT
        | MemoryAttribute::READ_PROTECT;
    let clear = managed - desired;

    if !desired.is_empty() {
        // SAFETY: the loader owns these pages and has finished writing and
        // maintaining caches. The selected attributes match the ranges'
        // future uses or restore the permissions for release to firmware.
        unsafe { protocol.set_memory_attributes(range.clone(), desired) }?;
    }
    if !clear.is_empty() {
        // SAFETY: only loader-owned pages change. No other image depends
        // on their current restrictions.
        unsafe { protocol.clear_memory_attributes(range, clear) }?;
    }

    Ok(())
}
