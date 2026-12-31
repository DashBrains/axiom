//! Narrow guest-memory copy boundary and page-aware transfer helpers.

use alloc::vec::Vec;
use core::fmt;

use crate::memory::{GuestAddr, PAGE_SIZE};

pub const MAX_GUEST_COPY: usize = 8_192;
pub const PATH_MAX: usize = 4_096;
pub const NAME_MAX: usize = 255;

/// Failure returned by [`GuestMemory::copy_in`] or [`GuestMemory::copy_out`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GuestCopyError {
    /// Guest range was unmapped, lacked permissions, or wrapped (`EFAULT`).
    Refused,
    /// Ticket was voided or target process is confirmed ended; proceed to settlement.
    TargetEnded,
    /// Service-side copy failure or unconfirmed liveness; abort handler to end the guest.
    CopyBroken,
}

impl fmt::Display for GuestCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused => "guest memory access refused",
            Self::TargetEnded => "guest target has ended",
            Self::CopyBroken => "guest copy transport broken",
        })
    }
}

impl core::error::Error for GuestCopyError {}

/// Synchronous, all-or-nothing byte copy across a stopped guest address space.
pub trait GuestMemory {
    /// Copies `dst.len()` bytes (`1..=MAX_GUEST_COPY`) from `addr` into `dst`.
    ///
    /// # Errors
    ///
    /// Returns [`GuestCopyError::Refused`], [`GuestCopyError::TargetEnded`], or
    /// [`GuestCopyError::CopyBroken`].
    fn copy_in(&mut self, addr: GuestAddr, dst: &mut [u8]) -> Result<(), GuestCopyError>;

    /// Copies `src.len()` bytes (`1..=MAX_GUEST_COPY`) from `src` into `addr`.
    ///
    /// # Errors
    ///
    /// Returns [`GuestCopyError::Refused`], [`GuestCopyError::TargetEnded`], or
    /// [`GuestCopyError::CopyBroken`].
    fn copy_out(&mut self, addr: GuestAddr, src: &[u8]) -> Result<(), GuestCopyError>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CstrError {
    Fault,
    TooLong,
    OutOfMemory,
    TargetEnded,
    CopyBroken,
}

pub(crate) fn bytes_to_page_end(addr: GuestAddr) -> usize {
    let page = usize::try_from(PAGE_SIZE).unwrap_or(4_096);
    page.saturating_sub(usize::try_from(addr.raw() & (PAGE_SIZE - 1)).unwrap_or(0))
}

fn check_copy_bounds(addr: GuestAddr, len: usize) -> Result<(), GuestCopyError> {
    let len_u64 = u64::try_from(len).map_err(|_| GuestCopyError::Refused)?;
    if len == 0 || len > MAX_GUEST_COPY || addr.checked_add(len_u64).is_none() {
        return Err(GuestCopyError::Refused);
    }
    Ok(())
}

pub(crate) fn copy_in_partial<M: GuestMemory>(
    memory: &mut M,
    addr: GuestAddr,
    dst: &mut [u8],
) -> Result<usize, GuestCopyError> {
    let len = dst.len();
    check_copy_bounds(addr, len)?;
    match memory.copy_in(addr, dst) {
        Ok(()) => Ok(len),
        Err(GuestCopyError::TargetEnded) => Err(GuestCopyError::TargetEnded),
        Err(GuestCopyError::CopyBroken) => Err(GuestCopyError::CopyBroken),
        Err(GuestCopyError::Refused) => {
            let head = bytes_to_page_end(addr);
            if head >= len {
                return Err(GuestCopyError::Refused);
            }
            memory.copy_in(addr, dst.get_mut(..head).ok_or(GuestCopyError::Refused)?)?;
            Ok(head)
        }
    }
}

pub(crate) fn copy_out_partial<M: GuestMemory>(
    memory: &mut M,
    addr: GuestAddr,
    src: &[u8],
) -> Result<usize, GuestCopyError> {
    let len = src.len();
    check_copy_bounds(addr, len)?;
    match memory.copy_out(addr, src) {
        Ok(()) => Ok(len),
        Err(GuestCopyError::TargetEnded) => Err(GuestCopyError::TargetEnded),
        Err(GuestCopyError::CopyBroken) => Err(GuestCopyError::CopyBroken),
        Err(GuestCopyError::Refused) => {
            let head = bytes_to_page_end(addr);
            if head >= len {
                return Err(GuestCopyError::Refused);
            }
            memory.copy_out(addr, src.get(..head).ok_or(GuestCopyError::Refused)?)?;
            Ok(head)
        }
    }
}

pub(crate) fn read_guest_cstr<M: GuestMemory>(
    memory: &mut M,
    mut cursor: GuestAddr,
    scratch: &mut [u8],
) -> Result<Vec<u8>, CstrError> {
    let mut out = Vec::new();
    let mut scanned = 0usize;
    while scanned < PATH_MAX {
        let step = (PATH_MAX - scanned)
            .min(bytes_to_page_end(cursor))
            .min(scratch.len())
            .min(MAX_GUEST_COPY);
        let next = cursor
            .checked_add(u64::try_from(step).map_err(|_| CstrError::Fault)?)
            .ok_or(CstrError::Fault)?;
        let chunk = scratch.get_mut(..step).ok_or(CstrError::Fault)?;
        if chunk.is_empty() {
            return Err(CstrError::Fault);
        }
        memory.copy_in(cursor, chunk).map_err(|err| match err {
            GuestCopyError::Refused => CstrError::Fault,
            GuestCopyError::TargetEnded => CstrError::TargetEnded,
            GuestCopyError::CopyBroken => CstrError::CopyBroken,
        })?;
        let (part, done) = match chunk.iter().position(|&b| b == 0) {
            Some(nul) => (chunk.get(..nul).ok_or(CstrError::Fault)?, true),
            None => (&*chunk, false),
        };
        out.try_reserve(part.len())
            .map_err(|_| CstrError::OutOfMemory)?;
        out.extend_from_slice(part);
        if done {
            return Ok(out);
        }
        scanned = scanned.saturating_add(step);
        cursor = next;
    }
    Err(CstrError::TooLong)
}
