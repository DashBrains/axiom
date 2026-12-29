//! Firmware console, boot-services exit, and runtime reset.

use core::ptr;
use loader_core::{ExitAttempt, ExitError};
use uefi::Status;
use uefi::boot::{self, MemoryDescriptor, MemoryType};
use uefi::runtime::{self, ResetType};

use crate::pages::Pages;
use crate::{FirmwareResult, report_firmware_failure};

pub(crate) fn has_stdout() -> bool {
    uefi::table::system_table_raw().is_some_and(|table| {
        // SAFETY: uefi stores the firmware's system table at image entry.
        let table = unsafe { table.as_ref() };
        !table.boot_services.is_null() && !table.stdout.is_null()
    })
}

/// Returns an error only if ExitBootServices has never been called.
pub(crate) fn exit_boot_services() -> Result<(), Status> {
    const MAP_SPARE_DESCRIPTORS: usize = 16;
    const MAX_MAP_BYTES: usize = 1024 * 1024;

    let table = uefi::table::system_table_raw()
        .ok_or_else(|| report_firmware_failure("find system table for", Status::LOAD_ERROR))?;
    // SAFETY: the UEFI entry macro stored the system table supplied by
    // firmware for this image. Boot services are still active here.
    let services = unsafe { table.as_ref().boot_services };
    // SAFETY: UEFI supplies a live boot services table until the exit call.
    let services = unsafe { services.as_ref() }
        .ok_or_else(|| report_firmware_failure("find boot services for", Status::LOAD_ERROR))?;
    let get_map = services.get_memory_map;
    let exit = services.exit_boot_services;
    let handle = boot::image_handle().as_ptr();

    let mut size = 0;
    let mut key = 0;
    let mut stride = 0;
    let mut version = 0;
    // SAFETY: zero size with a null buffer probes the map's required size.
    // All outputs are live locals of the firmware API's types.
    let probe = unsafe {
        get_map(
            &raw mut size,
            ptr::null_mut(),
            &raw mut key,
            &raw mut stride,
            &raw mut version,
        )
    };
    if probe != Status::BUFFER_TOO_SMALL {
        return Err(report_firmware_failure("size memory map for", probe));
    }

    let capacity = stride
        .checked_mul(MAP_SPARE_DESCRIPTORS)
        .and_then(|spare| size.checked_add(spare))
        .filter(|bytes| stride >= size_of::<MemoryDescriptor>() && *bytes <= MAX_MAP_BYTES)
        .ok_or_else(|| report_firmware_failure("size memory map for", Status::BAD_BUFFER_SIZE))?;
    let map = Pages::allocate(MemoryType::LOADER_DATA, capacity).at("allocate memory map for")?;
    let buffer = map.pointer().cast::<MemoryDescriptor>().as_ptr();

    let result = loader_core::exit_boot_services(
        || {
            let mut size = capacity;
            // SAFETY: buffer is aligned and uniquely owns capacity bytes.
            // GetMemoryMap is permitted after a stale-key exit failure.
            let result = unsafe {
                get_map(
                    &raw mut size,
                    buffer,
                    &raw mut key,
                    &raw mut stride,
                    &raw mut version,
                )
            };
            if result == Status::SUCCESS {
                Ok(key)
            } else {
                Err(result)
            }
        },
        |key| {
            // SAFETY: handle names this UEFI application and the key came
            // from the immediately preceding GetMemoryMap call.
            match unsafe { exit(handle, key) } {
                Status::SUCCESS => ExitAttempt::Exited,
                Status::INVALID_PARAMETER => ExitAttempt::StaleKey,
                status => ExitAttempt::Failed(status),
            }
        },
    );

    match result {
        Ok(()) => {
            // FreePages is no longer available; the kernel will own this RAM.
            core::mem::forget(map);
            Ok(())
        }
        Err(ExitError::BeforeExit(error)) => {
            Err(report_firmware_failure("read memory map for", error))
        }
        Err(ExitError::AfterExit(error)) => reset(error),
        Err(ExitError::AttemptsExhausted) => reset(Status::ABORTED),
    }
}

pub(crate) fn reset(status: Status) -> ! {
    if let Some(table) = uefi::table::system_table_raw() {
        // SAFETY: uefi stores the firmware's system table at image entry.
        let table = unsafe { table.as_ref() };
        if !table.runtime_services.is_null() {
            runtime::reset(ResetType::COLD, status, None);
        }
    }
    crate::aarch64::halt()
}
