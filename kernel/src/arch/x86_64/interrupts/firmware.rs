//! Reads the ACPI tables of the interrupt controllers, the timer, and
//! configuration space from checked firmware copies.

use acpi_tables::{
    Error, Fadt, Madt, Mcfg, RSDP_HEADER_BYTES, RSDP_LEGACY_BYTES, RsdpLegacy, SDT_HEADER_BYTES,
    SdtHeader, TableLocation, Xsdt,
};
use alloc::vec::Vec;
use core::ops::Range;

use super::InterruptError;
use crate::memory::{FirmwareCopyError, copy_firmware};

pub(super) struct Tables {
    pub(super) madt: Madt,
    pub(super) pm_timer_port: Option<u16>,
    /// The memory in which configuration space appears. Empty without such a
    /// table, and `None` if there is one that cannot be used, or several.
    pub(super) config_space: Option<Vec<Range<u64>>>,
    /// The I/O ports of the firmware, or `None` if they are not known.
    pub(super) ports: Option<Vec<Range<u32>>>,
}

pub(super) fn read(root: Option<u64>) -> Result<Tables, InterruptError> {
    let address = root
        .filter(|address| *address != 0)
        .ok_or(InterruptError::NoAcpiRoot)?;
    let legacy = copy_required(address, RSDP_LEGACY_BYTES, InterruptError::BadAcpiRoot)?;
    let legacy = RsdpLegacy::read(&legacy).map_err(|error| {
        if matches!(error, Error::UnsupportedRsdpRevision(_)) {
            InterruptError::UnsupportedAcpiRevision
        } else {
            InterruptError::BadAcpiRoot
        }
    })?;
    let header = copy_required(address, RSDP_HEADER_BYTES, InterruptError::BadAcpiRoot)?;
    let header = legacy
        .read_header(&header)
        .map_err(|_| InterruptError::BadAcpiRoot)?;
    let bytes = copy_required(address, header.table_length(), InterruptError::BadAcpiRoot)?;
    let address = header
        .xsdt_address(&bytes)
        .map_err(|_| InterruptError::BadAcpiRoot)?;
    let header = read_header(address)?.ok_or(InterruptError::BadAcpiRoot)?;
    let length = header
        .table_length()
        .map_err(|_| InterruptError::BadAcpiRoot)?;
    let bytes = copy_required(address, length, InterruptError::BadAcpiRoot)?;
    let xsdt = Xsdt::parse(&header, &bytes).map_err(|_| InterruptError::BadAcpiRoot)?;

    let location = xsdt
        .find(Madt::SIGNATURE, read_header)?
        .ok_or(InterruptError::NoMadt)?;
    let length = location
        .header
        .table_length()
        .map_err(|_| InterruptError::BadMadt)?;
    let bytes = copy_required(location.address, length, InterruptError::BadMadt)?;
    let madt = Madt::parse(&location.header, &bytes).map_err(|_| InterruptError::BadMadt)?;

    // The timer comes from the first table. Of several ones, nobody knows
    // which names the right ports, and a table that cannot be read may be one.
    let search = xsdt.find_all(Fadt::SIGNATURE, read_header)?;
    let fadt = match search.first {
        Some(location) => read_fadt(location)?,
        None => None,
    };
    Ok(Tables {
        madt,
        pm_timer_port: fadt.as_ref().and_then(|table| table.pm_timer_port),
        config_space: read_config_space(&xsdt),
        ports: fadt
            .filter(|_| !search.is_repeated && !search.has_unreadable)
            .and_then(|table| Some(table.port_blocks.ok()?.iter().collect())),
    })
}

fn read_fadt(location: TableLocation) -> Result<Option<Fadt>, InterruptError> {
    let Ok(length) = location.header.table_length() else {
        return Ok(None);
    };
    let Some(bytes) = copy_if_readable(location.address, length)? else {
        return Ok(None);
    };
    Ok(Fadt::parse(&location.header, &bytes).ok())
}

/// Reads the MCFG table. The boot goes on without it, so no failure here is
/// an error, not even a full heap.
fn read_config_space(xsdt: &Xsdt<'_>) -> Option<Vec<Range<u64>>> {
    let search = xsdt.find_all(Mcfg::SIGNATURE, read_header).ok()?;
    // A table that cannot be read may be one of these too.
    if search.is_repeated || search.has_unreadable {
        return None;
    }
    let Some(location) = search.first else {
        return Some(Vec::new());
    };

    let length = location.header.table_length().ok()?;
    let bytes = copy_firmware(location.address, length).ok()?;
    let mcfg = Mcfg::parse(&location.header, &bytes).ok()?;
    // The kernel reaches only segment 0. The registers of the functions in
    // another one could lie anywhere.
    mcfg.allocations()
        .map(|allocation| {
            (allocation.segment == 0)
                .then(|| allocation.range().ok())
                .flatten()
        })
        .collect()
}

fn read_header(address: u64) -> Result<Option<SdtHeader>, InterruptError> {
    Ok(copy_if_readable(address, SDT_HEADER_BYTES)?.and_then(|bytes| SdtHeader::read(&bytes).ok()))
}

fn copy_required(
    address: u64,
    length: usize,
    error: InterruptError,
) -> Result<Vec<u8>, InterruptError> {
    copy_if_readable(address, length)?.ok_or(error)
}

fn copy_if_readable(address: u64, length: usize) -> Result<Option<Vec<u8>>, InterruptError> {
    match copy_firmware(address, length) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(FirmwareCopyError::OutOfMemory) => Err(InterruptError::OutOfMemory),
        Err(FirmwareCopyError::InvalidRange | FirmwareCopyError::NotInitialized) => Ok(None),
    }
}
