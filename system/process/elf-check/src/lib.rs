//! Validation of static ELF64 x86_64 executables for Axiom.
//!
//! Every field of the image is untrusted. [`validate`] reads it only through
//! bounds-checked accessors and returns a [`LoadPlan`] only when the whole
//! native image satisfies the [`Policy`]:
//!
//! - **Header:** ELF magic; class 64; little-endian; version 1; `ET_EXEC`;
//!   `EM_X86_64`; 56-byte program headers; a program header table that lies
//!   inside the file.
//! - **Program headers:** `PT_LOAD` segments are loaded. `PT_INTERP`,
//!   `PT_DYNAMIC`, and `PT_SHLIB` are rejected, because dynamic linking is
//!   unsupported. Other types (`PT_GNU_STACK`, `PT_GNU_RELRO`, `PT_PHDR`, and
//!   so on) are ignored.
//! - **Notes:** every `PT_NOTE` segment is read before any segment is
//!   checked. At most one note may record an ABI version, and the policy's
//!   kernel version must serve it.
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
//! - **Thread-local storage:** one `PT_TLS` is checked and mapped nowhere,
//!   because the program's own runtime makes the blocks from the template in a
//!   `PT_LOAD`. A program of version 1.0 cannot have one.
//!
//! [`LinuxImage`] checks static executables and PIEs for foreign processes.
//!
//! Neither policy allocates or uses unsafe code.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;

use abi::memory::Permissions as MappingPermissions;
use abi::version::{self, Version};
use abi::{process, user};

mod linux;
mod notes;
mod thread_local;

pub use linux::{LinuxError, LinuxImage, LinuxPlacement};

/// The page size segments are mapped in.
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

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_NOTE: u32 = 4;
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
    /// A segment type this loader refuses: dynamic linking, or thread-local
    /// storage in a program of version 1.0.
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
    /// `p_offset` and `p_vaddr` differ modulo the page size, or modulo the
    /// alignment of the thread-local segment.
    Misaligned,
    WritableAndExecutable,
    /// Two segments share at least one page.
    Overlapping,
    /// The entry point is not inside an executable segment.
    EntryNotExecutable,
    NoLoadableSegments,
    /// The segments need more pages than the policy allows, or the
    /// thread-local segment alone is larger than all of them.
    TooLarge,
    /// More than one thread-local segment.
    DuplicateThreadLocal,
    /// The alignment of the thread-local segment is not 0, 1, or a power of two
    /// up to a page.
    BadThreadLocalAlignment,
    /// The thread-local segment is executable or not readable.
    BadThreadLocalFlags,
    /// The template of the thread-local segment does not lie, at its address,
    /// in the file bytes of one readable `PT_LOAD`.
    ThreadLocalNotLoaded,
    /// A note, or a segment that holds notes, does not lie inside what
    /// contains it.
    NoteOutOfBounds,
    /// A `PT_NOTE` segment whose alignment is neither 4 nor 8.
    BadNoteAlignment,
    /// A note named like the ABI note that differs from its fixed form.
    BadAbiNote,
    /// More than one ABI note.
    DuplicateAbiNote,
    /// The program was built for an ABI version the kernel does not serve.
    AbiMismatch {
        program: Version,
        kernel: Version,
    },
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader => f.write_str("image is shorter than the ELF header"),
            Self::BadMagic => f.write_str("not an ELF image"),
            Self::BadClass => f.write_str("not a 64-bit ELF image"),
            Self::BadEndianness => f.write_str("not a little-endian ELF image"),
            Self::BadVersion => f.write_str("unsupported ELF version"),
            Self::NotExecutable => f.write_str("not a static executable"),
            Self::WrongMachine => f.write_str("not an x86_64 image"),
            Self::BadProgramHeaderSize => f.write_str("unexpected program header size"),
            Self::BadProgramHeaderCount => f.write_str("bad program header count"),
            Self::ProgramHeadersOutOfBounds => f.write_str("program headers lie outside the image"),
            Self::UnsupportedSegment(kind) => write!(f, "unsupported segment type {kind:#x}"),
            Self::TooManySegments => f.write_str("too many loadable segments"),
            Self::EmptySegment => f.write_str("empty loadable segment"),
            Self::FileRangeOutOfBounds => f.write_str("segment file bytes lie outside the image"),
            Self::FileSizeExceedsMemorySize => {
                f.write_str("segment file size exceeds its memory size")
            }
            Self::AddressOverflow => f.write_str("segment address computation overflowed"),
            Self::OutsideWindow => f.write_str("segment lies outside the user window"),
            Self::OverlapsReserved => f.write_str("segment touches a reserved page"),
            Self::Misaligned => f.write_str("segment offset and address are misaligned"),
            Self::WritableAndExecutable => f.write_str("segment is writable and executable"),
            Self::Overlapping => f.write_str("segments share a page"),
            Self::EntryNotExecutable => f.write_str("entry point is not in executable code"),
            Self::NoLoadableSegments => f.write_str("no loadable segments"),
            Self::TooLarge => f.write_str("image needs more pages than allowed"),
            Self::DuplicateThreadLocal => f.write_str("more than one thread-local segment"),
            Self::BadThreadLocalAlignment => {
                f.write_str("unsupported thread-local segment alignment")
            }
            Self::BadThreadLocalFlags => {
                f.write_str("thread-local segment is executable or not readable")
            }
            Self::ThreadLocalNotLoaded => {
                f.write_str("thread-local template lies outside every readable segment")
            }
            Self::NoteOutOfBounds => f.write_str("note lies outside its segment or the image"),
            Self::BadNoteAlignment => f.write_str("unsupported note segment alignment"),
            Self::BadAbiNote => f.write_str("malformed ABI version note"),
            Self::DuplicateAbiNote => f.write_str("more than one ABI version note"),
            Self::AbiMismatch { program, kernel } => {
                write!(
                    f,
                    "built for kernel ABI {program}, this kernel has {kernel}"
                )
            }
        }
    }
}

impl core::error::Error for ElfError {}

/// Where a program may be loaded, and by which kernel.
#[derive(Debug, Clone, Copy)]
pub struct Policy<'a> {
    /// The ABI version of the kernel that runs the program.
    pub kernel_abi: Version,
    /// Allowed virtual range `[start, end)`.
    pub window_start: u64,
    pub window_end: u64,
    /// Ranges `[start, end)` no segment page may touch.
    pub reserved: &'a [(u64, u64)],
    /// Largest total number of pages across all segments.
    pub max_pages: u64,
}

/// The ELF policy for programs loaded by the kernel or a creator.
pub const fn program_policy() -> Policy<'static> {
    Policy {
        kernel_abi: version::CURRENT,
        window_start: user::WINDOW_START,
        window_end: user::WINDOW_END,
        reserved: &[process::STACK_REGION],
        max_pages: process::MAX_PROGRAM_PAGES,
    }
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

impl Permissions {
    /// Both the initial and maximum permissions of the loaded pages.
    pub const fn mapping(self) -> MappingPermissions {
        match self {
            Self::ReadExecute => MappingPermissions::READ_EXECUTE,
            Self::Read => MappingPermissions::READ,
            Self::ReadWrite => MappingPermissions::READ_WRITE,
        }
    }

    /// Readability is implied for every mapped page on x86_64, so only the
    /// write and execute flags matter.
    fn from_flags(flags: u32) -> Result<Self, ElfError> {
        let writable = flags & PF_W != 0;
        let executable = flags & PF_X != 0;

        match (writable, executable) {
            (true, true) => Err(ElfError::WritableAndExecutable),
            (false, true) => Ok(Self::ReadExecute),
            (true, false) => Ok(Self::ReadWrite),
            (false, false) => Ok(Self::Read),
        }
    }
}

/// One validated loadable segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub vaddr: u64,
    pub memsz: u64,
    pub file_offset: u64,
    pub filesz: u64,
    pub permissions: Permissions,
    /// Whether the program header asks for reads. Every mapped page can be read
    /// anyway.
    is_readable: bool,
    /// `vaddr + memsz` rounded up to a page boundary, checked when the
    /// segment is validated.
    page_end: u64,
}

impl Segment {
    /// First page (inclusive) and end page (exclusive) spanned.
    pub fn pages(&self) -> (u64, u64) {
        (self.vaddr - self.vaddr % PAGE_SIZE, self.page_end)
    }

    /// The file-backed bytes of this segment in the given image.
    pub fn file_bytes<'a>(&self, image: &'a [u8]) -> Option<&'a [u8]> {
        let start = usize::try_from(self.file_offset).ok()?;
        let end = usize::try_from(self.file_offset.checked_add(self.filesz)?).ok()?;
        image.get(start..end)
    }

    fn contains(&self, address: u64) -> bool {
        self.vaddr <= address && address - self.vaddr < self.memsz
    }
}

/// Everything the loader needs, all validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadPlan {
    pub entry: u64,
    /// The ABI version the program's note records. `None` without a note,
    /// which means [`version::LEGACY`].
    pub abi_note: Option<Version>,
    segments: [Option<Segment>; MAX_SEGMENTS],
}

impl LoadPlan {
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().flatten()
    }

    /// Adds `segment` unless it shares a page with one already in the plan
    /// or the plan is full.
    fn push(&mut self, segment: Segment) -> Result<(), ElfError> {
        let (start, end) = segment.pages();
        for other in self.segments() {
            let (other_start, other_end) = other.pages();
            if start < other_end && other_start < end {
                return Err(ElfError::Overlapping);
            }
        }

        let loaded = self.segments().count();
        let slot = self
            .segments
            .get_mut(loaded)
            .ok_or(ElfError::TooManySegments)?;
        *slot = Some(segment);

        Ok(())
    }

    fn entry_is_executable(&self) -> bool {
        self.segments().any(|segment| {
            segment.permissions == Permissions::ReadExecute && segment.contains(self.entry)
        })
    }
}

/// The fields of a `PT_LOAD` or `PT_TLS` program header.
struct SegmentHeader {
    flags: u32,
    file_offset: u64,
    vaddr: u64,
    filesz: u64,
    memsz: u64,
    align: u64,
}

impl SegmentHeader {
    fn parse(header: &[u8]) -> Result<Self, ElfError> {
        let field = |offset| read_u64(header, offset).ok_or(ElfError::ProgramHeadersOutOfBounds);

        Ok(Self {
            flags: read_u32(header, 4).ok_or(ElfError::ProgramHeadersOutOfBounds)?,
            file_offset: field(8)?,
            vaddr: field(16)?,
            filesz: field(32)?,
            memsz: field(40)?,
            align: field(48)?,
        })
    }
}

/// Checks the ELF header; returns the entry point and the program header
/// table.
struct Header<'a> {
    entry: u64,
    table_offset: u64,
    table: &'a [u8],
    kind: u16,
}

fn read_header(
    image: &[u8],
    allowed_kind: impl FnOnce(u16) -> bool,
) -> Result<Header<'_>, ElfError> {
    let header = image.get(..HEADER_SIZE).ok_or(ElfError::TruncatedHeader)?;
    if header.get(..4) != Some(&MAGIC[..]) {
        return Err(ElfError::BadMagic);
    }
    if header.get(4) != Some(&CLASS_64) {
        return Err(ElfError::BadClass);
    }
    if header.get(5) != Some(&DATA_LITTLE_ENDIAN) {
        return Err(ElfError::BadEndianness);
    }
    if header.get(6) != Some(&VERSION_CURRENT) || read_u32(header, 20) != Some(1) {
        return Err(ElfError::BadVersion);
    }
    let kind = read_u16(header, 16).ok_or(ElfError::TruncatedHeader)?;
    if !allowed_kind(kind) {
        return Err(ElfError::NotExecutable);
    }
    if read_u16(header, 18) != Some(MACHINE_X86_64) {
        return Err(ElfError::WrongMachine);
    }

    let entry = read_u64(header, 24).ok_or(ElfError::TruncatedHeader)?;
    let table_offset = read_u64(header, 32).ok_or(ElfError::TruncatedHeader)?;
    let header_size = read_u16(header, 54).map(usize::from);
    if header_size != Some(PROGRAM_HEADER_SIZE) {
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

    Ok(Header {
        entry,
        table_offset,
        table,
        kind,
    })
}

/// Validates `image` against `policy`.
///
/// # Errors
///
/// Returns the first [`ElfError`] found, in the order the module
/// documentation lists the checks: a malformed header or program header
/// table, a malformed note, an ABI version the kernel does not serve, an
/// unsupported segment type, a loadable segment that violates the policy,
/// segments that overlap or exceed the page budget, an entry point outside
/// executable code, or a thread-local segment that no block can be made from.
pub fn validate(image: &[u8], policy: &Policy<'_>) -> Result<LoadPlan, ElfError> {
    let Header { entry, table, .. } = read_header(image, |kind| kind == TYPE_EXECUTABLE)?;
    let (headers, _) = table.as_chunks::<PROGRAM_HEADER_SIZE>();

    // The version decides first, because a program for another version may
    // use segments that this loader does not know.
    let abi_note = notes::abi_version(image, headers)?;
    let program = abi_note.unwrap_or(version::LEGACY);
    if !policy.kernel_abi.serves(program) {
        return Err(ElfError::AbiMismatch {
            program,
            kernel: policy.kernel_abi,
        });
    }

    let mut plan = LoadPlan {
        entry,
        abi_note,
        segments: [None; MAX_SEGMENTS],
    };
    let mut total_pages: u64 = 0;
    let mut thread_local = None;

    for header in headers {
        let kind = read_u32(header, 0).ok_or(ElfError::ProgramHeadersOutOfBounds)?;
        match kind {
            PT_LOAD => {}
            PT_DYNAMIC | PT_INTERP | PT_SHLIB => {
                return Err(ElfError::UnsupportedSegment(kind));
            }
            // It has no call to set the thread pointer.
            PT_TLS if program == version::LEGACY => {
                return Err(ElfError::UnsupportedSegment(kind));
            }
            PT_TLS => {
                if thread_local.replace(header).is_some() {
                    return Err(ElfError::DuplicateThreadLocal);
                }
                continue;
            }
            // PT_NULL, PT_NOTE, PT_GNU_STACK, PT_GNU_RELRO, PT_PHDR, ...
            _ => continue,
        }

        let segment = load_segment(image, SegmentHeader::parse(header)?, policy)?;
        total_pages = add_pages(total_pages, &segment, policy.max_pages)?;
        plan.push(segment)?;
    }

    if plan.segments().next().is_none() {
        return Err(ElfError::NoLoadableSegments);
    }
    if !plan.entry_is_executable() {
        return Err(ElfError::EntryNotExecutable);
    }
    if let Some(header) = thread_local {
        thread_local::check(image, header, (&plan, policy))?;
    }

    Ok(plan)
}

/// `total` plus the pages of `segment`, if that stays within `max_pages`.
fn add_pages(total: u64, segment: &Segment, max_pages: u64) -> Result<u64, ElfError> {
    let (start, end) = segment.pages();
    let total = total
        .checked_add((end - start) / PAGE_SIZE)
        .ok_or(ElfError::TooLarge)?;
    if total > max_pages {
        return Err(ElfError::TooLarge);
    }

    Ok(total)
}

fn load_segment(
    image: &[u8],
    header: SegmentHeader,
    policy: &Policy<'_>,
) -> Result<Segment, ElfError> {
    let SegmentHeader {
        flags,
        file_offset,
        vaddr,
        filesz,
        memsz,
        align: _,
    } = header;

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

    let segment = Segment {
        vaddr,
        memsz,
        file_offset,
        filesz,
        permissions: Permissions::from_flags(flags)?,
        is_readable: flags & PF_R != 0,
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

fn read_array<const N: usize>(bytes: &[u8], offset: usize) -> Option<[u8; N]> {
    bytes.get(offset..)?.first_chunk::<N>().copied()
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    read_array(bytes, offset).map(u16::from_le_bytes)
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    read_array(bytes, offset).map(u32::from_le_bytes)
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    read_array(bytes, offset).map(u64::from_le_bytes)
}

#[cfg(test)]
mod tests;
