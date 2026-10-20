//! Axiom's initramfs archive: a flat, canonical list of named files,
//! delivered as the bootloader ramdisk.
//!
//! Layout (little-endian):
//!
//! ```text
//! header   16 bytes   magic "AXINITRD", version u16 (1), count u16,
//!                     reserved u32 (0)
//! table    count × 48 name [u8; 32] (NUL-padded), offset u32, length u32,
//!                     reserved [u8; 8] (0)
//! data     each file at the next 16-byte boundary after the previous one
//!                     (the first after the table), in table order; padding
//!                     is zero, and the archive ends at the boundary after
//!                     the last file
//! ```
//!
//! Names are 1 to 32 bytes of `[a-z0-9._-]`, never `.` or `..`, and sorted
//! strictly ascending (so unique). There is exactly one valid encoding of a
//! set of files, so builds are reproducible and [`Archive::parse`] rejects
//! anything else, including trailing bytes. Every bound is checked before it
//! is used; parsing never panics.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

pub const MAGIC: [u8; 8] = *b"AXINITRD";
pub const VERSION: u16 = 1;
pub const HEADER_SIZE: usize = 16;
pub const ENTRY_SIZE: usize = 48;
pub const NAME_SIZE: usize = 32;
/// Data alignment.
pub const ALIGN: usize = 16;
/// Most files in one archive.
pub const MAX_ENTRIES: usize = 32;
/// Largest file (the RAM file system's per-file limit).
pub const MAX_FILE_BYTES: usize = 512 * 1024;

/// Why an archive was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveError {
    /// Shorter than the header.
    TruncatedHeader,
    BadMagic,
    BadVersion,
    /// A reserved field is not zero.
    BadReserved,
    /// More than [`MAX_ENTRIES`] files.
    TooManyEntries,
    /// The entry table does not fit in the archive.
    TableOutOfBounds,
    /// A name is empty, too long, not NUL-padded, or uses a byte outside
    /// `[a-z0-9._-]` (or is `.` or `..`).
    BadName,
    /// Names are not strictly ascending (unsorted or duplicated).
    NamesNotSorted,
    /// A file is larger than [`MAX_FILE_BYTES`].
    FileTooLarge,
    /// A file does not start at its canonical offset.
    BadOffset,
    /// A file extends past the end of the archive.
    DataOutOfBounds,
    /// Padding between or after files is not zero.
    BadPadding,
    /// Bytes follow the last file's padding.
    TrailingBytes,
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader => f.write_str("archive is shorter than its header"),
            Self::BadMagic => f.write_str("not an initramfs archive"),
            Self::BadVersion => f.write_str("unsupported archive version"),
            Self::BadReserved => f.write_str("a reserved field is not zero"),
            Self::TooManyEntries => f.write_str("too many files in the archive"),
            Self::TableOutOfBounds => f.write_str("entry table lies outside the archive"),
            Self::BadName => f.write_str("invalid file name"),
            Self::NamesNotSorted => f.write_str("file names are not strictly ascending"),
            Self::FileTooLarge => f.write_str("file is too large"),
            Self::BadOffset => f.write_str("file is not at its canonical offset"),
            Self::DataOutOfBounds => f.write_str("file data lies outside the archive"),
            Self::BadPadding => f.write_str("padding is not zero"),
            Self::TrailingBytes => f.write_str("bytes follow the last file"),
        }
    }
}

impl core::error::Error for ArchiveError {}

/// One file in a parsed archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// A validated archive.
#[derive(Clone, Copy, Debug)]
pub struct Archive<'a> {
    bytes: &'a [u8],
    /// The entry table: a whole number of [`ENTRY_SIZE`] entries.
    table: &'a [u8],
}

/// The header fields.
struct Header {
    magic: [u8; 8],
    version: u16,
    count: u16,
    reserved: u32,
}

impl Header {
    fn parse(bytes: &[u8]) -> Result<Self, ArchiveError> {
        let truncated = ArchiveError::TruncatedHeader;
        let (magic, rest) = bytes.split_first_chunk().ok_or(truncated)?;
        let (version, rest) = rest.split_first_chunk().ok_or(truncated)?;
        let (count, rest) = rest.split_first_chunk().ok_or(truncated)?;
        let (reserved, _) = rest.split_first_chunk().ok_or(truncated)?;

        Ok(Self {
            magic: *magic,
            version: u16::from_le_bytes(*version),
            count: u16::from_le_bytes(*count),
            reserved: u32::from_le_bytes(*reserved),
        })
    }
}

/// The fields of one table entry, as stored.
struct TableEntry<'a> {
    name: &'a [u8],
    offset: usize,
    length: usize,
    reserved: &'a [u8],
}

impl<'a> TableEntry<'a> {
    /// `None` if `raw` is shorter than an entry.
    fn parse(raw: &'a [u8]) -> Option<Self> {
        let (name, rest) = raw.split_at_checked(NAME_SIZE)?;
        let (offset, rest) = rest.split_first_chunk()?;
        let (length, reserved) = rest.split_first_chunk()?;

        Some(Self {
            name,
            offset: usize::try_from(u32::from_le_bytes(*offset)).ok()?,
            length: usize::try_from(u32::from_le_bytes(*length)).ok()?,
            reserved,
        })
    }
}

fn align(offset: usize) -> Option<usize> {
    offset.checked_next_multiple_of(ALIGN)
}

/// Whether `name` is a valid archive name.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_SIZE
        && name != "."
        && name != ".."
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// The name in a 32-byte, NUL-padded field.
fn name_field(field: &[u8]) -> Result<&str, ArchiveError> {
    let len = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let (name, padding) = field.split_at(len);
    if padding.iter().any(|&b| b != 0) {
        return Err(ArchiveError::BadName);
    }

    let name = core::str::from_utf8(name).map_err(|_| ArchiveError::BadName)?;
    if !is_valid_name(name) {
        return Err(ArchiveError::BadName);
    }

    Ok(name)
}

impl<'a> Archive<'a> {
    /// Validates the whole archive.
    ///
    /// # Errors
    ///
    /// Returns the [`ArchiveError`] for the first field that is not the
    /// canonical encoding: the header, the entry table, a name, a file's
    /// offset or length, padding, or bytes after the last file.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ArchiveError> {
        let header = Header::parse(bytes)?;
        if header.magic != MAGIC {
            return Err(ArchiveError::BadMagic);
        }
        if header.version != VERSION {
            return Err(ArchiveError::BadVersion);
        }
        if header.reserved != 0 {
            return Err(ArchiveError::BadReserved);
        }

        let count = usize::from(header.count);
        if count > MAX_ENTRIES {
            return Err(ArchiveError::TooManyEntries);
        }

        // Cannot overflow: count <= MAX_ENTRIES.
        let table_end = HEADER_SIZE + count * ENTRY_SIZE;
        let table = bytes
            .get(HEADER_SIZE..table_end)
            .ok_or(ArchiveError::TableOutOfBounds)?;

        let mut cursor = table_end;
        let mut previous: Option<&str> = None;
        let (raw_entries, _) = table.as_chunks::<ENTRY_SIZE>();
        for raw in raw_entries {
            let entry = TableEntry::parse(raw).ok_or(ArchiveError::TableOutOfBounds)?;

            let name = name_field(entry.name)?;
            if previous.is_some_and(|previous| previous.as_bytes() >= name.as_bytes()) {
                return Err(ArchiveError::NamesNotSorted);
            }
            previous = Some(name);

            if entry.reserved.iter().any(|&b| b != 0) {
                return Err(ArchiveError::BadReserved);
            }
            if entry.length > MAX_FILE_BYTES {
                return Err(ArchiveError::FileTooLarge);
            }

            let start = align(cursor).ok_or(ArchiveError::BadOffset)?;
            if entry.offset != start {
                return Err(ArchiveError::BadOffset);
            }
            check_padding(bytes, cursor, start)?;

            cursor = start
                .checked_add(entry.length)
                .filter(|&end| end <= bytes.len())
                .ok_or(ArchiveError::DataOutOfBounds)?;
        }

        let end = align(cursor).ok_or(ArchiveError::TrailingBytes)?;
        if bytes.len() > end {
            return Err(ArchiveError::TrailingBytes);
        }
        if bytes.len() < end {
            // The final padding is missing.
            return Err(ArchiveError::DataOutOfBounds);
        }
        check_padding(bytes, cursor, end)?;

        Ok(Self { bytes, table })
    }

    pub fn len(&self) -> usize {
        self.table.len() / ENTRY_SIZE
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// The files, in name order.
    pub fn entries(&self) -> impl Iterator<Item = Entry<'a>> + 'a {
        let bytes = self.bytes;

        let (raw_entries, _) = self.table.as_chunks::<ENTRY_SIZE>();

        raw_entries.iter().filter_map(move |raw| {
            // `parse` validated every field, so none of these fail.
            let entry = TableEntry::parse(raw)?;
            let name = name_field(entry.name).ok()?;
            let end = entry.offset.checked_add(entry.length)?;

            Some(Entry {
                name,
                data: bytes.get(entry.offset..end)?,
            })
        })
    }

    /// The file named `name`.
    pub fn get(&self, name: &str) -> Option<&'a [u8]> {
        self.entries()
            .find(|entry| entry.name == name)
            .map(|entry| entry.data)
    }
}

fn check_padding(bytes: &[u8], from: usize, to: usize) -> Result<(), ArchiveError> {
    match bytes.get(from..to) {
        Some(padding) if padding.iter().all(|&b| b == 0) => Ok(()),
        Some(_) => Err(ArchiveError::BadPadding),
        None => Err(ArchiveError::DataOutOfBounds),
    }
}

/// Builds the canonical archive for `files` (in any order).
///
/// # Errors
///
/// Fails on the same conditions [`Archive::parse`] rejects: more than
/// [`MAX_ENTRIES`] files, a duplicate or invalid name, or a file larger than
/// [`MAX_FILE_BYTES`].
pub fn build(files: &[(&str, &[u8])]) -> Result<Vec<u8>, ArchiveError> {
    let count = u16::try_from(files.len())
        .ok()
        .filter(|&count| usize::from(count) <= MAX_ENTRIES)
        .ok_or(ArchiveError::TooManyEntries)?;

    let mut sorted: Vec<(&str, &[u8])> = files.to_vec();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let has_duplicate = sorted
        .windows(2)
        .any(|pair| matches!(pair, [first, second] if first.0 == second.0));
    if has_duplicate {
        return Err(ArchiveError::NamesNotSorted);
    }

    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    write_table(&mut out, &sorted)?;
    write_data(&mut out, &sorted)?;

    Ok(out)
}

/// Appends one table entry per file, giving each its canonical offset.
fn write_table(out: &mut Vec<u8>, files: &[(&str, &[u8])]) -> Result<(), ArchiveError> {
    let mut offset = HEADER_SIZE + files.len() * ENTRY_SIZE;
    for (name, data) in files {
        if !is_valid_name(name) {
            return Err(ArchiveError::BadName);
        }
        if data.len() > MAX_FILE_BYTES {
            return Err(ArchiveError::FileTooLarge);
        }
        offset = align(offset).ok_or(ArchiveError::BadOffset)?;

        let mut field = [0u8; NAME_SIZE];
        for (slot, byte) in field.iter_mut().zip(name.bytes()) {
            *slot = byte;
        }
        let stored_offset = u32::try_from(offset).map_err(|_| ArchiveError::BadOffset)?;
        let stored_length = u32::try_from(data.len()).map_err(|_| ArchiveError::FileTooLarge)?;

        out.extend_from_slice(&field);
        out.extend_from_slice(&stored_offset.to_le_bytes());
        out.extend_from_slice(&stored_length.to_le_bytes());
        out.extend_from_slice(&[0; 8]);

        offset += data.len();
    }

    Ok(())
}

/// Appends each file at the next aligned offset, then pads to the boundary.
fn write_data(out: &mut Vec<u8>, files: &[(&str, &[u8])]) -> Result<(), ArchiveError> {
    for (_, data) in files {
        let start = align(out.len()).ok_or(ArchiveError::BadOffset)?;
        out.resize(start, 0);
        out.extend_from_slice(data);
    }

    let end = align(out.len()).ok_or(ArchiveError::BadOffset)?;
    out.resize(end, 0);

    Ok(())
}

#[cfg(test)]
mod tests;
