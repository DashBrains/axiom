//! Validation of static ELF64 x86_64 executables for the Axiom loader.
//!
//! Every field of the image is untrusted. [`validate`] reads it only through
//! bounds-checked accessors and returns a [`LoadPlan`] only when the whole
//! image satisfies the [`Policy`]:
//!
//! - **Header:** ELF magic; class 64; little-endian; version 1; `ET_EXEC`;
//!   `EM_X86_64`; 56-byte program headers; a program header table that lies
//!   inside the file.
//! - **Program headers:** `PT_LOAD` segments are loaded. `PT_INTERP`,
//!   `PT_DYNAMIC`, `PT_TLS`, and `PT_SHLIB` are rejected, because dynamic
//!   linking and TLS are unsupported. Other types (notes, `PT_GNU_STACK`,
//!   `PT_GNU_RELRO`, `PT_PHDR`, and so on) are ignored.
//! - **Each `PT_LOAD`:**
//!   - non-empty, with `filesz <= memsz`;
//!   - its file bytes lie inside the image;
//!   - `[vaddr, vaddr + memsz)` lies in the policy window, and the page-rounded
//!     end does not overflow `u64`, whatever the window;
//!   - it touches no reserved page;
//!   - `p_offset ≡ p_vaddr (mod 4096)`;
//!   - it is not both writable and executable.
//! - **Across segments:** no two `PT_LOAD` segments share a page. The entry
//!   point lies inside an executable segment. The total page count stays
//!   within the policy's budget.
//!
//! No `unsafe`, no allocation.

#![cfg_attr(not(test), no_std)]

pub const PAGE_SIZE: u64 = 4096;
/// Largest number of `PT_LOAD` segments accepted.
pub const MAX_SEGMENTS: usize = 8;
/// Largest number of program headers accepted (loadable or not).
pub const MAX_PROGRAM_HEADERS: u16 = 16;

const HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
const MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const CLASS_64: u8 = 2;
const DATA_LITTLE_ENDIAN: u8 = 1;
const VERSION_CURRENT: u8 = 1;
const TYPE_EXECUTABLE: u16 = 2;
const MACHINE_X86_64: u16 = 62;

const PT_NULL: u32 = 0;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_SHLIB: u32 = 5;
const PT_TLS: u32 = 7;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

/// Why an image was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Shorter than the ELF header.
    TruncatedHeader,
    BadMagic,
    /// Not ELF64.
    BadClass,
    /// Not little-endian.
    BadEndianness,
    BadVersion,
    /// Not `ET_EXEC` (for example, a shared object or PIE).
    NotExecutable,
    /// Not `EM_X86_64`.
    WrongMachine,
    /// `e_phentsize` is not 56.
    BadProgramHeaderSize,
    /// No program headers, or more than `MAX_PROGRAM_HEADERS`.
    BadProgramHeaderCount,
    /// The program header table does not lie inside the image.
    ProgramHeadersOutOfBounds,
    /// A segment type this loader refuses (dynamic linking, TLS, ...).
    UnsupportedSegment(u32),
    /// More than `MAX_SEGMENTS` loadable segments.
    TooManySegments,
    /// A loadable segment with `memsz == 0`.
    EmptySegment,
    /// A segment's file bytes do not lie inside the image.
    FileRangeOutOfBounds,
    FileSizeExceedsMemorySize,
    /// An address computation overflowed.
    AddressOverflow,
    /// A segment is not entirely inside the policy window.
    OutsideWindow,
    /// A segment touches a page the policy reserves (for example, the stack).
    OverlapsReserved,
    /// `p_offset` and `p_vaddr` differ modulo the page size.
    Misaligned,
    WritableAndExecutable,
    /// Two segments share at least one page.
    Overlapping,
    /// The entry point is not inside an executable segment.
    EntryNotExecutable,
    NoLoadableSegments,
    /// The segments need more pages than the policy allows.
    TooLarge,
}

/// Where a program may be loaded.
#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    /// Allowed virtual range `[start, end)`.
    pub window_start: u64,
    pub window_end: u64,
    /// Ranges `[start, end)` no segment page may touch.
    pub reserved: &'a [(u64, u64)],
    /// Largest total number of pages across all segments.
    pub max_pages: u64,
}

/// Page permissions of a segment; never writable and executable at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permissions {
    /// Read and execute.
    ReadExecute,
    /// Read only.
    Read,
    /// Read and write.
    ReadWrite,
}

/// One validated loadable segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub vaddr: u64,
    pub memsz: u64,
    pub file_offset: u64,
    pub filesz: u64,
    pub permissions: Permissions,
    /// `vaddr + memsz` rounded up to a page boundary, checked when the
    /// segment is validated.
    page_end: u64,
}

impl Segment {
    /// First page (inclusive) and end page (exclusive) spanned.
    pub fn pages(&self) -> (u64, u64) {
        (self.vaddr - self.vaddr % PAGE_SIZE, self.page_end)
    }
}

/// Everything the loader needs, all validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadPlan {
    pub entry: u64,
    segments: [Option<Segment>; MAX_SEGMENTS],
}

impl LoadPlan {
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().flatten()
    }
}

/// Checks the ELF header; returns the entry point and the program header
/// table.
fn read_header(image: &[u8]) -> Result<(u64, &[u8]), ElfError> {
    let header = image.get(..HEADER_SIZE).ok_or(ElfError::TruncatedHeader)?;
    if header.get(..4) != Some(&MAGIC[..]) {
        return Err(ElfError::BadMagic);
    }
    if byte(header, 4) != Some(CLASS_64) {
        return Err(ElfError::BadClass);
    }
    if byte(header, 5) != Some(DATA_LITTLE_ENDIAN) {
        return Err(ElfError::BadEndianness);
    }
    if byte(header, 6) != Some(VERSION_CURRENT) || read_u32(header, 20) != Some(1) {
        return Err(ElfError::BadVersion);
    }
    if read_u16(header, 16) != Some(TYPE_EXECUTABLE) {
        return Err(ElfError::NotExecutable);
    }
    if read_u16(header, 18) != Some(MACHINE_X86_64) {
        return Err(ElfError::WrongMachine);
    }

    let entry = read_u64(header, 24).ok_or(ElfError::TruncatedHeader)?;
    let table_offset = read_u64(header, 32).ok_or(ElfError::TruncatedHeader)?;
    if read_u16(header, 54) != Some(PROGRAM_HEADER_SIZE as u16) {
        return Err(ElfError::BadProgramHeaderSize);
    }

    let count = read_u16(header, 56).ok_or(ElfError::TruncatedHeader)?;
    if count == 0 || count > MAX_PROGRAM_HEADERS {
        return Err(ElfError::BadProgramHeaderCount);
    }

    let table = usize::try_from(table_offset)
        .ok()
        .and_then(|start| {
            let end = start.checked_add(usize::from(count) * PROGRAM_HEADER_SIZE)?;
            image.get(start..end)
        })
        .ok_or(ElfError::ProgramHeadersOutOfBounds)?;

    Ok((entry, table))
}

/// Validates `image` against `policy`.
pub fn validate(image: &[u8], policy: &Policy<'_>) -> Result<LoadPlan, ElfError> {
    let (entry, table) = read_header(image)?;

    let mut plan = LoadPlan {
        entry,
        segments: [None; MAX_SEGMENTS],
    };
    let mut loaded = 0;
    let mut total_pages: u64 = 0;
    let (headers, _) = table.as_chunks::<PROGRAM_HEADER_SIZE>();
    for header in headers {
        let kind = read_u32(header, 0).ok_or(ElfError::ProgramHeadersOutOfBounds)?;
        match kind {
            PT_LOAD => {}
            PT_DYNAMIC | PT_INTERP | PT_SHLIB | PT_TLS => {
                return Err(ElfError::UnsupportedSegment(kind));
            }
            PT_NULL => continue,
            _ => continue,
        }

        let segment = load_segment(image, header, policy)?;
        let (start, end) = segment.pages();
        total_pages = total_pages
            .checked_add((end - start) / PAGE_SIZE)
            .ok_or(ElfError::TooLarge)?;
        if total_pages > policy.max_pages {
            return Err(ElfError::TooLarge);
        }

        for other in plan.segments() {
            let (other_start, other_end) = other.pages();
            if start < other_end && other_start < end {
                return Err(ElfError::Overlapping);
            }
        }

        let slot = plan
            .segments
            .get_mut(loaded)
            .ok_or(ElfError::TooManySegments)?;
        *slot = Some(segment);
        loaded += 1;
    }

    if loaded == 0 {
        return Err(ElfError::NoLoadableSegments);
    }

    let entry_is_executable = plan.segments().any(|segment| {
        segment.permissions == Permissions::ReadExecute
            && segment.vaddr <= entry
            && entry - segment.vaddr < segment.memsz
    });
    if !entry_is_executable {
        return Err(ElfError::EntryNotExecutable);
    }

    Ok(plan)
}

fn load_segment(image: &[u8], header: &[u8], policy: &Policy<'_>) -> Result<Segment, ElfError> {
    let field = |offset| read_u64(header, offset).ok_or(ElfError::ProgramHeadersOutOfBounds);
    let flags = read_u32(header, 4).ok_or(ElfError::ProgramHeadersOutOfBounds)?;
    let file_offset = field(8)?;
    let vaddr = field(16)?;
    let filesz = field(32)?;
    let memsz = field(40)?;

    if memsz == 0 {
        return Err(ElfError::EmptySegment);
    }
    if filesz > memsz {
        return Err(ElfError::FileSizeExceedsMemorySize);
    }

    let file_end = file_offset
        .checked_add(filesz)
        .ok_or(ElfError::AddressOverflow)?;
    if file_end > image.len() as u64 {
        return Err(ElfError::FileRangeOutOfBounds);
    }

    let end = vaddr.checked_add(memsz).ok_or(ElfError::AddressOverflow)?;
    if vaddr < policy.window_start || end > policy.window_end {
        return Err(ElfError::OutsideWindow);
    }
    let page_end = end
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(ElfError::AddressOverflow)?;

    if file_offset % PAGE_SIZE != vaddr % PAGE_SIZE {
        return Err(ElfError::Misaligned);
    }

    let permissions = match (flags & PF_W != 0, flags & PF_X != 0) {
        (true, true) => return Err(ElfError::WritableAndExecutable),
        (false, true) => Permissions::ReadExecute,
        (true, false) => Permissions::ReadWrite,
        (false, false) => Permissions::Read,
    };
    // Readability is implied for every mapped page on x86_64.
    let _ = PF_R;

    let segment = Segment {
        vaddr,
        memsz,
        file_offset,
        filesz,
        permissions,
        page_end,
    };

    let (first_page, end_page) = segment.pages();
    let touches_reserved = policy
        .reserved
        .iter()
        .any(|&(start, reserved_end)| first_page < reserved_end && start < end_page);
    if touches_reserved {
        return Err(ElfError::OverlapsReserved);
    }

    Ok(segment)
}

fn byte(bytes: &[u8], offset: usize) -> Option<u8> {
    bytes.get(offset).copied()
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests;
