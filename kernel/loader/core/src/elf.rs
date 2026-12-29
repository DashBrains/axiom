//! The ELF64 subset used by the position-independent ARM64 kernel.

use core::fmt;
use core::ops::Range;

pub const PAGE_SIZE: usize = 4096;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_HEADERS: usize = 16;
const MAX_DYNAMIC_ENTRIES: usize = 64;
const MAX_RELOCATIONS: usize = 4096;

const ELF_HEADER_BYTES: usize = 64;
const PROGRAM_HEADER_BYTES: usize = 56;
const DYNAMIC_BYTES: usize = 16;
const RELA_BYTES: usize = 24;
const RELATIVE_AARCH64: u64 = 1027;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    FileSize,
    Header,
    ProgramHeaders,
    UnsupportedSegment,
    LoadSegment,
    ImageSize,
    Entry,
    DynamicTable,
    RelocationTable,
    Relocation,
    Destination,
}

impl fmt::Display for ElfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FileSize => "kernel file exceeds its size limit",
            Self::Header => "expected a little-endian AArch64 ELF64 PIE",
            Self::ProgramHeaders => "invalid program header table",
            Self::UnsupportedSegment => "unsupported program segment type",
            Self::LoadSegment => "invalid load segment range, alignment, order or permissions",
            Self::ImageSize => "invalid mapped kernel size",
            Self::Entry => "entry is outside executable file data or misaligned",
            Self::DynamicTable => "invalid or unsupported dynamic table",
            Self::RelocationTable => "invalid relative relocation table",
            Self::Relocation => "invalid relative relocation",
            Self::Destination => "invalid destination range",
        })
    }
}

impl core::error::Error for ElfError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permissions {
    Code,
    Constants,
    Data,
}

#[derive(Debug)]
struct Segment<'a> {
    vaddr: usize,
    mem_end: usize,
    file: &'a [u8],
    permissions: Permissions,
}

impl Segment<'_> {
    fn contains(&self, addr: usize) -> bool {
        (self.vaddr..self.mem_end).contains(&addr)
    }

    fn file_bytes(&self, addr: usize, len: usize) -> Option<&[u8]> {
        let offset = addr.checked_sub(self.vaddr)?;
        self.file.get(offset..offset.checked_add(len)?)
    }
}

#[derive(Debug)]
pub struct Image<'a> {
    segments: [Option<Segment<'a>>; MAX_HEADERS],
    start: usize,
    bytes: usize,
    entry: usize,
    rela: &'a [u8],
}

impl<'a> Image<'a> {
    /// Validates the kernel and every relocation against this owned file copy.
    ///
    /// # Errors
    ///
    /// Rejects an unsupported ELF form or ranges outside the file or image.
    pub fn parse(file: &'a [u8]) -> Result<Self, ElfError> {
        if file.len() > MAX_FILE_BYTES {
            return Err(ElfError::FileSize);
        }
        if file.len() < ELF_HEADER_BYTES
            || file.get(..7) != Some(b"\x7fELF\x02\x01\x01")
            || read_u16(file, 16) != Some(3)
            || read_u16(file, 18) != Some(183)
            || read_u32(file, 20) != Some(1)
            || read_u32(file, 48) != Some(0)
            || read_u16(file, 52) != Some(64)
            || read_u16(file, 54) != Some(56)
        {
            return Err(ElfError::Header);
        }

        let entry = read_address(file, 24).ok_or(ElfError::Entry)?;
        let headers_at = read_address(file, 32).ok_or(ElfError::ProgramHeaders)?;
        let count = read_u16(file, 56)
            .map(usize::from)
            .ok_or(ElfError::ProgramHeaders)?;
        if headers_at < ELF_HEADER_BYTES || !(1..=MAX_HEADERS).contains(&count) {
            return Err(ElfError::ProgramHeaders);
        }
        let headers = window(file, headers_at, count * PROGRAM_HEADER_BYTES)
            .ok_or(ElfError::ProgramHeaders)?;

        let mut segments = [const { None }; MAX_HEADERS];
        let mut dynamic = None;
        let mut last_end = 0;
        for (header, slot) in headers
            .as_chunks::<PROGRAM_HEADER_BYTES>()
            .0
            .iter()
            .zip(&mut segments)
        {
            match read_u32(header, 0).ok_or(ElfError::ProgramHeaders)? {
                0 => {}
                1 => {
                    let segment = load_segment(file, header)?;
                    if segment.vaddr < last_end {
                        return Err(ElfError::LoadSegment);
                    }
                    last_end = segment.mem_end;
                    *slot = Some(segment);
                }
                2 if dynamic.is_none() => {
                    let addr = read_address(header, 16).ok_or(ElfError::DynamicTable)?;
                    let bytes = file_segment(file, header).ok_or(ElfError::DynamicTable)?;
                    if read_address(header, 40) != Some(bytes.len()) {
                        return Err(ElfError::DynamicTable);
                    }
                    dynamic = Some((addr, bytes));
                }
                _ => return Err(ElfError::UnsupportedSegment),
            }
        }

        let start = segments
            .iter()
            .flatten()
            .next()
            .ok_or(ElfError::LoadSegment)?
            .vaddr;
        let bytes = last_end
            .checked_next_multiple_of(PAGE_SIZE)
            .and_then(|end| end.checked_sub(start))
            .filter(|len| *len <= MAX_IMAGE_BYTES)
            .ok_or(ElfError::ImageSize)?;
        if !entry.is_multiple_of(4)
            || !segments.iter().flatten().any(|segment| {
                segment.permissions == Permissions::Code && segment.file_bytes(entry, 4).is_some()
            })
        {
            return Err(ElfError::Entry);
        }

        let mut image = Self {
            segments,
            start,
            bytes,
            entry,
            rela: &[],
        };
        if let Some((addr, dynamic)) = dynamic {
            if !image
                .file_bytes(addr, dynamic.len())
                .is_some_and(|bytes| core::ptr::eq(bytes, dynamic))
            {
                return Err(ElfError::DynamicTable);
            }
            if let Some(rela) = RelaTable::parse(dynamic)? {
                image.rela = image
                    .file_bytes(rela.addr, rela.len)
                    .ok_or(ElfError::RelocationTable)?;
                for entry in image.rela.as_chunks::<RELA_BYTES>().0 {
                    image.check_relocation(entry)?;
                }
            }
        }

        Ok(image)
    }

    /// Size of the destination allocation, rounded to firmware pages.
    #[must_use]
    pub const fn image_bytes(&self) -> usize {
        self.bytes
    }

    /// Page-aligned ranges within the allocation and their final access.
    pub fn regions(&self) -> impl Iterator<Item = (Range<usize>, Permissions)> {
        self.segments.iter().flatten().map(|s| {
            let start = s.vaddr - self.start;
            let end = (s.mem_end - self.start).next_multiple_of(PAGE_SIZE);
            (start..end, s.permissions)
        })
    }

    /// Copies the kernel, clears padding and BSS, and relocates addresses.
    /// Returns the address at which the loader enters the kernel.
    ///
    /// # Errors
    ///
    /// Rejects an allocation of the wrong size or a misaligned or overflowing
    /// load address.
    pub fn load(&self, destination: &mut [u8], address: usize) -> Result<usize, ElfError> {
        if destination.len() != self.bytes
            || !address.is_multiple_of(PAGE_SIZE)
            || address.checked_add(self.bytes).is_none()
        {
            return Err(ElfError::Destination);
        }

        destination.fill(0);
        for segment in self.segments.iter().flatten() {
            let offset = segment.vaddr - self.start;
            let bytes = destination
                .get_mut(offset..offset + segment.file.len())
                .ok_or(ElfError::Destination)?;
            bytes.copy_from_slice(segment.file);
        }
        for entry in self.rela.as_chunks::<RELA_BYTES>().0 {
            let target = read_address(entry, 0).ok_or(ElfError::Relocation)? - self.start;
            let addend = read_address(entry, 16).ok_or(ElfError::Relocation)? - self.start;
            let value = (address + addend) as u64;
            let word = destination
                .get_mut(target..target + 8)
                .ok_or(ElfError::Destination)?;
            word.copy_from_slice(&value.to_le_bytes());
        }

        Ok(address + (self.entry - self.start))
    }

    fn file_bytes(&self, addr: usize, len: usize) -> Option<&'a [u8]> {
        self.segments.iter().flatten().find_map(|segment| {
            let offset = addr.checked_sub(segment.vaddr)?;
            window(segment.file, offset, len)
        })
    }

    fn check_relocation(&self, entry: &[u8]) -> Result<(), ElfError> {
        let target = read_address(entry, 0).ok_or(ElfError::Relocation)?;
        let addend = read_address(entry, 16).ok_or(ElfError::Relocation)?;
        let last_byte = target.checked_add(7).ok_or(ElfError::Relocation)?;
        if read_u64(entry, 8) != Some(RELATIVE_AARCH64)
            || !target.is_multiple_of(8)
            || !self.segments.iter().flatten().any(|segment| {
                segment.permissions == Permissions::Data
                    && segment.contains(target)
                    && segment.contains(last_byte)
            })
            || !self
                .segments
                .iter()
                .flatten()
                .any(|segment| segment.contains(addend))
        {
            return Err(ElfError::Relocation);
        }

        Ok(())
    }
}

fn load_segment<'a>(file: &'a [u8], header: &[u8]) -> Result<Segment<'a>, ElfError> {
    let permissions = match read_u32(header, 4) {
        Some(4) => Permissions::Constants,
        Some(5) => Permissions::Code,
        Some(6) => Permissions::Data,
        _ => return Err(ElfError::LoadSegment),
    };
    let offset = read_address(header, 8).ok_or(ElfError::LoadSegment)?;
    let vaddr = read_address(header, 16).ok_or(ElfError::LoadSegment)?;
    let file = file_segment(file, header).ok_or(ElfError::LoadSegment)?;
    let mem_len = read_address(header, 40).ok_or(ElfError::LoadSegment)?;
    let mem_end = vaddr.checked_add(mem_len).ok_or(ElfError::LoadSegment)?;

    if mem_len == 0
        || mem_len < file.len()
        || !offset.is_multiple_of(PAGE_SIZE)
        || !vaddr.is_multiple_of(PAGE_SIZE)
        || read_address(header, 48) != Some(PAGE_SIZE)
    {
        return Err(ElfError::LoadSegment);
    }

    Ok(Segment {
        vaddr,
        mem_end,
        file,
        permissions,
    })
}

fn file_segment<'a>(file: &'a [u8], header: &[u8]) -> Option<&'a [u8]> {
    window(file, read_address(header, 8)?, read_address(header, 32)?)
}

struct RelaTable {
    addr: usize,
    len: usize,
}

impl RelaTable {
    fn parse(dynamic: &[u8]) -> Result<Option<Self>, ElfError> {
        if !dynamic.len().is_multiple_of(DYNAMIC_BYTES)
            || !(1..=MAX_DYNAMIC_ENTRIES).contains(&(dynamic.len() / DYNAMIC_BYTES))
        {
            return Err(ElfError::DynamicTable);
        }

        let (mut addr, mut len, mut size, mut count) = (None, None, None, None);
        let mut terminated = false;
        for item in dynamic.as_chunks::<DYNAMIC_BYTES>().0 {
            let tag = read_u64(item, 0).ok_or(ElfError::DynamicTable)?;
            let value = read_address(item, 8).ok_or(ElfError::DynamicTable)?;
            match tag {
                0 if value == 0 => terminated = true,
                _ if terminated => return Err(ElfError::DynamicTable),
                7 if addr.is_none() => addr = Some(value), // DT_RELA
                8 if len.is_none() => len = Some(value),   // DT_RELASZ
                9 if size.is_none() => size = Some(value), // DT_RELAENT
                0x6fff_fff9 if count.is_none() => count = Some(value), // DT_RELACOUNT
                // Symbol and string metadata emitted by LLD. The loader
                // never dereferences it. DT_DEBUG is empty in a file.
                4 | 5 | 6 | 10 | 11 | 0x6fff_fef5 => {}
                21 if value == 0 => {}
                0x6fff_fffb if value == 0x0800_0000 => {} // DF_1_PIE
                _ => return Err(ElfError::DynamicTable),
            }
        }
        if !terminated {
            return Err(ElfError::DynamicTable);
        }

        match (addr, len, size) {
            (None, None, None) if count.is_none() => Ok(None),
            (Some(addr), Some(len), Some(RELA_BYTES))
                if addr.is_multiple_of(8)
                    && len.is_multiple_of(RELA_BYTES)
                    && len / RELA_BYTES <= MAX_RELOCATIONS
                    && count.is_none_or(|count| count == len / RELA_BYTES) =>
            {
                Ok(Some(Self { addr, len }))
            }
            _ => Err(ElfError::RelocationTable),
        }
    }
}

fn window(bytes: &[u8], offset: usize, len: usize) -> Option<&[u8]> {
    bytes.get(offset..offset.checked_add(len)?)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

fn read_address(bytes: &[u8], offset: usize) -> Option<usize> {
    usize::try_from(read_u64(bytes, offset)?).ok()
}

#[cfg(test)]
mod tests;
