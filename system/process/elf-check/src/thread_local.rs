//! The check of a program's thread-local segment (ADR 0059).
//!
//! `PT_TLS` describes the block of variables that each thread has: a template
//! in the file, and zeros after it. The kernel maps nothing for it and never
//! reads it. The runtime of the program copies the template from a `PT_LOAD`,
//! so what is checked here is that it can.

use super::{ElfError, LoadPlan, PAGE_SIZE, PF_R, PF_X, Policy, Segment, SegmentHeader};

/// Checks the one `PT_TLS` of an image whose other segments are in `plan`.
///
/// # Errors
///
/// [`ElfError::BadThreadLocalFlags`], [`ElfError::BadThreadLocalAlignment`],
/// [`ElfError::FileSizeExceedsMemorySize`], [`ElfError::TooLarge`],
/// [`ElfError::AddressOverflow`], or [`ElfError::OutsideWindow`]. For a segment
/// with bytes in the file, also [`ElfError::FileRangeOutOfBounds`],
/// [`ElfError::Misaligned`], or [`ElfError::ThreadLocalNotLoaded`].
pub(super) fn check(
    image: &[u8],
    header: &[u8],
    (plan, policy): (&LoadPlan, &Policy<'_>),
) -> Result<(), ElfError> {
    let SegmentHeader {
        flags,
        file_offset,
        vaddr,
        filesz,
        memsz,
        align,
    } = SegmentHeader::parse(header)?;

    if flags & PF_X != 0 || flags & PF_R == 0 {
        return Err(ElfError::BadThreadLocalFlags);
    }
    // 0 and 1 both mean no alignment.
    let align = align.max(1);
    if !align.is_power_of_two() || align > PAGE_SIZE {
        return Err(ElfError::BadThreadLocalAlignment);
    }

    if filesz > memsz {
        return Err(ElfError::FileSizeExceedsMemorySize);
    }
    if memsz > policy.max_pages.saturating_mul(PAGE_SIZE) {
        return Err(ElfError::TooLarge);
    }
    let end = vaddr.checked_add(memsz).ok_or(ElfError::AddressOverflow)?;
    if vaddr < policy.window_start || end > policy.window_end {
        return Err(ElfError::OutsideWindow);
    }

    if filesz == 0 {
        return Ok(());
    }
    let file_end = file_offset
        .checked_add(filesz)
        .ok_or(ElfError::AddressOverflow)?;
    if file_end > image.len() as u64 {
        return Err(ElfError::FileRangeOutOfBounds);
    }
    if file_offset % align != vaddr % align {
        return Err(ElfError::Misaligned);
    }
    let is_loaded = plan
        .segments()
        .any(|segment| holds_file_bytes(segment, (file_offset, file_end), vaddr));
    if !is_loaded {
        return Err(ElfError::ThreadLocalNotLoaded);
    }

    Ok(())
}

/// Whether a program can read the file bytes from `start` to `end` at `vaddr`,
/// because `segment` loads them all to there.
fn holds_file_bytes(segment: &Segment, (start, end): (u64, u64), vaddr: u64) -> bool {
    let Some(into_segment) = start.checked_sub(segment.file_offset) else {
        return false;
    };

    // The end of the segment's bytes lies inside the image.
    segment.is_readable
        && end <= segment.file_offset + segment.filesz
        && vaddr.checked_sub(segment.vaddr) == Some(into_segment)
}
