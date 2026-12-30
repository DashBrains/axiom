//! Reads the ACPI interrupt and timer tables from checked firmware copies.

use acpi_tables::{
    Error, Fadt, Madt, RSDP_HEADER_BYTES, RSDP_LEGACY_BYTES, RsdpLegacy, SDT_HEADER_BYTES,
    SdtHeader, TableLocation, Xsdt,
};
use alloc::vec::Vec;

use super::InterruptError;
use crate::memory::{FirmwareCopyError, copy_firmware};

pub(super) struct Tables {
    pub(super) madt: Madt,
    pub(super) pm_timer_port: Option<u16>,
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

    let pm_timer_port = match xsdt.find(Fadt::SIGNATURE, read_header)? {
        Some(location) => read_pm_timer(location)?,
        None => None,
    };
    Ok(Tables {
        madt,
        pm_timer_port,
    })
}

fn read_pm_timer(location: TableLocation) -> Result<Option<u16>, InterruptError> {
    let Ok(length) = location.header.table_length() else {
        return Ok(None);
    };
    let Some(bytes) = copy_if_readable(location.address, length)? else {
        return Ok(None);
    };
    Ok(Fadt::parse(&location.header, &bytes)
        .ok()
        .and_then(|table| table.pm_timer_port))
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
