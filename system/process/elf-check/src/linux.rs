//! The ELF policy for a self-relocating Linux x86-64 process.

use core::{fmt, ops::Range};

use super::{
    ElfError, LoadPlan, MAX_SEGMENTS, PAGE_SIZE, PF_R, PF_W, PF_X, PROGRAM_HEADER_SIZE, PT_DYNAMIC,
    PT_INTERP, PT_LOAD, PT_SHLIB, PT_TLS, Policy, Segment, SegmentHeader, TYPE_EXECUTABLE,
    add_pages, load_segment, read_header, read_u16, read_u32,
};

mod dynamic;

const ET_DYN: u16 = 3;
const PT_PHDR: u32 = 6;
const PT_GNU_STACK: u32 = 0x6474_e551;

/// Why the Linux image could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxError {
    Elf(ElfError),
    BadBias,
    BadProgramHeaderMapping,
    InaccessibleSegment,
    ExecutableStack,
    BadDynamicTable,
    UnsupportedDynamicTag(u64),
    BadRelocation,
    UnsupportedRelocation(u64),
}

impl From<ElfError> for LinuxError {
    fn from(error: ElfError) -> Self {
        Self::Elf(error)
    }
}

impl fmt::Display for LinuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Elf(error) => error.fmt(f),
            Self::BadBias => f.write_str("load bias disagrees with ELF type or alignment"),
            Self::BadProgramHeaderMapping => f.write_str("bad in-memory program header table"),
            Self::InaccessibleSegment => {
                f.write_str("load segment requires at least one permission")
            }
            Self::ExecutableStack => f.write_str("executable stacks are unsupported"),
            Self::BadDynamicTable => f.write_str("invalid dynamic table"),
            Self::UnsupportedDynamicTag(tag) => write!(f, "unsupported dynamic tag {tag:#x}"),
            Self::BadRelocation => f.write_str("invalid relative relocation range or encoding"),
            Self::UnsupportedRelocation(info) => write!(f, "unsupported relocation {info:#x}"),
        }
    }
}

impl core::error::Error for LinuxError {}

/// Address-space limits and bias supplied by the launcher.
pub struct LinuxPlacement {
    /// Address added to ELF virtual addresses. Zero for ET_EXEC.
    pub bias: u64,
    /// Page-aligned bounds reported by the target address space.
    pub window: Range<u64>,
    /// Maximum total pages occupied by the load segments.
    pub max_pages: u64,
}

/// An accepted image and its load facts, with bias applied to virtual
/// addresses. The bytes used to validate it stay borrowed.
#[derive(Debug)]
pub struct LinuxImage<'a> {
    bytes: &'a [u8],
    plan: LoadPlan,
    window: Range<u64>,
    phdr: u64,
    phnum: u16,
}

impl<'a> LinuxImage<'a> {
    /// Checks a static executable or a self-relocating static PIE.
    ///
    /// Pass the target address space's allowed window and the launcher's
    /// mapped-image page budget. The bias must preserve every load's alignment.
    /// The guest applies relocations. The loader does not apply RELRO.
    ///
    /// # Errors
    ///
    /// Returns a Linux error for a malformed or unsupported image, or one
    /// that fails to fit the supplied window or page budget.
    pub fn new(bytes: &'a [u8], placement: LinuxPlacement) -> Result<Self, LinuxError> {
        let LinuxPlacement {
            bias,
            window,
            max_pages,
        } = placement;
        let header = read_header(bytes, |kind| matches!(kind, TYPE_EXECUTABLE | ET_DYN))?;
        if read_u16(bytes, 52) != Some(64) || header.table_offset < 64 {
            return Err(ElfError::ProgramHeadersOutOfBounds.into());
        }
        if !header.table_offset.is_multiple_of(8) {
            return Err(LinuxError::BadProgramHeaderMapping);
        }
        if !bias.is_multiple_of(PAGE_SIZE) || (header.kind == TYPE_EXECUTABLE && bias != 0) {
            return Err(LinuxError::BadBias);
        }
        if window.start == 0
            || window.is_empty()
            || !window.start.is_multiple_of(PAGE_SIZE)
            || !window.end.is_multiple_of(PAGE_SIZE)
        {
            return Err(ElfError::OutsideWindow.into());
        }
        let policy = Policy {
            kernel_abi: abi::version::CURRENT,
            window_start: window.start,
            window_end: window.end,
            reserved: &[],
            max_pages,
        };
        let mut plan = LoadPlan {
            entry: header
                .entry
                .checked_add(bias)
                .ok_or(ElfError::AddressOverflow)?,
            abi_note: None,
            segments: [None; MAX_SEGMENTS],
        };
        let mut total_pages = 0;
        let mut phdr = None;
        let mut dynamic = None;
        let mut tls = None;

        let (headers, _) = header.table.as_chunks::<PROGRAM_HEADER_SIZE>();
        for raw in headers {
            let kind = read_u32(raw, 0).ok_or(ElfError::ProgramHeadersOutOfBounds)?;
            match kind {
                PT_LOAD => {
                    let segment = biased_header(raw, bias)?;
                    if segment.flags & (PF_R | PF_W | PF_X) == 0 {
                        return Err(LinuxError::InaccessibleSegment);
                    }
                    let segment = load_segment(bytes, segment, &policy)?;
                    total_pages = add_pages(total_pages, &segment, max_pages)?;
                    plan.push(segment)?;
                }
                PT_DYNAMIC => {
                    if dynamic.replace(biased_header(raw, bias)?).is_some() {
                        return Err(LinuxError::BadDynamicTable);
                    }
                }
                PT_PHDR => {
                    if phdr.replace(biased_header(raw, bias)?).is_some() {
                        return Err(LinuxError::BadProgramHeaderMapping);
                    }
                }
                PT_TLS => {
                    if tls.replace(SegmentHeader::parse(raw)?).is_some() {
                        return Err(ElfError::DuplicateThreadLocal.into());
                    }
                }
                PT_INTERP | PT_SHLIB => return Err(ElfError::UnsupportedSegment(kind).into()),
                PT_GNU_STACK if read_u32(raw, 4).is_some_and(|flags| flags & PF_X != 0) => {
                    return Err(LinuxError::ExecutableStack);
                }
                _ => {}
            }
        }

        let first = plan.segments().next().ok_or(ElfError::NoLoadableSegments)?;
        if !plan.entry_is_executable() {
            return Err(ElfError::EntryNotExecutable.into());
        }
        let length = header.table.len() as u64;
        let address = first
            .address_for_file(header.table_offset, length)
            .ok_or(LinuxError::BadProgramHeaderMapping)?;
        if phdr.is_some_and(|p| {
            p.file_offset != header.table_offset
                || p.vaddr != address
                || p.filesz != length
                || p.memsz != length
        }) {
            return Err(LinuxError::BadProgramHeaderMapping);
        }
        if let Some(tls) = tls {
            check_tls(&tls, (bytes, &plan, &policy), bias)?;
        }
        if let Some(dynamic) = dynamic {
            dynamic::check((&plan, bytes), &dynamic, bias)?;
        }
        let phnum = u16::try_from(headers.len()).map_err(|_| ElfError::BadProgramHeaderCount)?;

        Ok(Self {
            bytes,
            plan,
            window,
            phdr: address,
            phnum,
        })
    }

    /// The exact file validated by this plan.
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Image's entry address after applying its bias.
    pub const fn entry(&self) -> u64 {
        self.plan.entry
    }

    /// Load segments in program header order, with the bias applied.
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.plan.segments()
    }

    /// Window supplied by the launcher for this image.
    pub fn window(&self) -> Range<u64> {
        self.window.clone()
    }

    /// In-memory address, entry size, and count of the program header table.
    pub const fn program_headers(&self) -> (u64, u64, u64) {
        (self.phdr, PROGRAM_HEADER_SIZE as u64, self.phnum as u64)
    }
}

fn biased_header(raw: &[u8], bias: u64) -> Result<SegmentHeader, LinuxError> {
    let mut header = SegmentHeader::parse(raw)?;
    let align = header.align.max(1);
    if !align.is_power_of_two() || header.file_offset % align != header.vaddr % align {
        return Err(ElfError::Misaligned.into());
    }
    if !bias.is_multiple_of(align) {
        return Err(LinuxError::BadBias);
    }

    header.vaddr = header
        .vaddr
        .checked_add(bias)
        .ok_or(ElfError::AddressOverflow)?;
    Ok(header)
}

fn check_tls(
    tls: &SegmentHeader,
    (image, plan, policy): (&[u8], &LoadPlan, &Policy<'_>),
    bias: u64,
) -> Result<(), ElfError> {
    if tls.flags & PF_X != 0 || tls.flags & PF_R == 0 {
        return Err(ElfError::BadThreadLocalFlags);
    }
    let align = tls.align.max(1);
    if !align.is_power_of_two() {
        return Err(ElfError::BadThreadLocalAlignment);
    }
    if tls.filesz > tls.memsz {
        return Err(ElfError::FileSizeExceedsMemorySize);
    }
    if tls.memsz > policy.max_pages.saturating_mul(PAGE_SIZE) {
        return Err(ElfError::TooLarge);
    }
    let address = tls
        .vaddr
        .checked_add(bias)
        .ok_or(ElfError::AddressOverflow)?;
    let end = address
        .checked_add(tls.memsz)
        .ok_or(ElfError::AddressOverflow)?;
    if address < policy.window_start || end > policy.window_end {
        return Err(ElfError::OutsideWindow);
    }
    if tls.filesz == 0 {
        return Ok(());
    }

    // The guest copies the template into a TLS block with its own alignment.
    let file_end = tls
        .file_offset
        .checked_add(tls.filesz)
        .ok_or(ElfError::AddressOverflow)?;
    if file_end > image.len() as u64 {
        return Err(ElfError::FileRangeOutOfBounds);
    }
    if tls.file_offset % align != tls.vaddr % align {
        return Err(ElfError::Misaligned);
    }
    if !plan
        .segments()
        .any(|segment| segment.address_for_file(tls.file_offset, tls.filesz) == Some(address))
    {
        return Err(ElfError::ThreadLocalNotLoaded);
    }

    Ok(())
}

impl Segment {
    fn address_for_file(&self, offset: u64, length: u64) -> Option<u64> {
        let within = offset.checked_sub(self.file_offset)?;
        if within.checked_add(length)? > self.filesz {
            return None;
        }
        self.vaddr.checked_add(within)
    }

    fn file_at_address<'a>(&self, image: &'a [u8], (addr, length): (u64, u64)) -> Option<&'a [u8]> {
        let start = addr.checked_sub(self.vaddr)?;
        let end = start.checked_add(length)?;
        self.file_bytes(image)?
            .get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
    }
}

#[cfg(test)]
mod tests;
