//! Axiom's initramfs archive (ADR 0014): a flat, canonical list of named
//! files, delivered as the bootloader ramdisk.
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

extern crate alloc;

use alloc::vec::Vec;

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
    count: usize,
}

fn align(offset: usize) -> Option<usize> {
    offset.checked_next_multiple_of(ALIGN)
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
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
    if is_valid_name(name) {
        Ok(name)
    } else {
        Err(ArchiveError::BadName)
    }
}

impl<'a> Archive<'a> {
    /// Validates the whole archive.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ArchiveError> {
        let header = bytes
            .get(..HEADER_SIZE)
            .ok_or(ArchiveError::TruncatedHeader)?;
        if header.get(..8) != Some(&MAGIC[..]) {
            return Err(ArchiveError::BadMagic);
        }
        if u16_at(header, 8) != Some(VERSION) {
            return Err(ArchiveError::BadVersion);
        }
        let count = usize::from(u16_at(header, 10).ok_or(ArchiveError::TruncatedHeader)?);
        if u32_at(header, 12) != Some(0) {
            return Err(ArchiveError::BadReserved);
        }
        if count > MAX_ENTRIES {
            return Err(ArchiveError::TooManyEntries);
        }
        // Both products are small: count <= 32.
        let table_end = HEADER_SIZE + count * ENTRY_SIZE;
        if table_end > bytes.len() {
            return Err(ArchiveError::TableOutOfBounds);
        }
        let mut cursor = table_end;
        let mut previous: Option<&str> = None;
        for index in 0..count {
            let at = HEADER_SIZE + index * ENTRY_SIZE;
            let entry = bytes
                .get(at..at + ENTRY_SIZE)
                .ok_or(ArchiveError::TableOutOfBounds)?;
            let name = name_field(entry.get(..NAME_SIZE).ok_or(ArchiveError::BadName)?)?;
            if previous.is_some_and(|previous| previous.as_bytes() >= name.as_bytes()) {
                return Err(ArchiveError::NamesNotSorted);
            }
            previous = Some(name);
            let offset = u32_at(entry, 32).ok_or(ArchiveError::TableOutOfBounds)? as usize;
            let length = u32_at(entry, 36).ok_or(ArchiveError::TableOutOfBounds)? as usize;
            if entry
                .get(40..)
                .is_none_or(|reserved| reserved.iter().any(|&b| b != 0))
            {
                return Err(ArchiveError::BadReserved);
            }
            if length > MAX_FILE_BYTES {
                return Err(ArchiveError::FileTooLarge);
            }
            let start = align(cursor).ok_or(ArchiveError::BadOffset)?;
            if offset != start {
                return Err(ArchiveError::BadOffset);
            }
            check_padding(bytes, cursor, start)?;
            let end = start
                .checked_add(length)
                .filter(|&end| end <= bytes.len())
                .ok_or(ArchiveError::DataOutOfBounds)?;
            cursor = end;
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
        Ok(Self { bytes, count })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The files, in name order.
    pub fn entries(&self) -> impl Iterator<Item = Entry<'a>> + 'a {
        let bytes = self.bytes;
        (0..self.count).filter_map(move |index| {
            // `parse` validated every field, so none of these fail.
            let at = HEADER_SIZE + index * ENTRY_SIZE;
            let entry = bytes.get(at..at + ENTRY_SIZE)?;
            let name = name_field(entry.get(..NAME_SIZE)?).ok()?;
            let offset = u32_at(entry, 32)? as usize;
            let length = u32_at(entry, 36)? as usize;
            Some(Entry {
                name,
                data: bytes.get(offset..offset.checked_add(length)?)?,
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

/// Builds the canonical archive for `files` (in any order). Fails on the
/// same conditions `parse` rejects.
pub fn build(files: &[(&str, &[u8])]) -> Result<Vec<u8>, ArchiveError> {
    if files.len() > MAX_ENTRIES {
        return Err(ArchiveError::TooManyEntries);
    }
    let mut sorted: Vec<(&str, &[u8])> = files.to_vec();
    sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    if sorted.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(ArchiveError::NamesNotSorted);
    }
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&(sorted.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut offset = HEADER_SIZE + sorted.len() * ENTRY_SIZE;
    for (name, data) in &sorted {
        if !is_valid_name(name) {
            return Err(ArchiveError::BadName);
        }
        if data.len() > MAX_FILE_BYTES {
            return Err(ArchiveError::FileTooLarge);
        }
        offset = align(offset).ok_or(ArchiveError::BadOffset)?;
        let mut field = [0u8; NAME_SIZE];
        field[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&field);
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        offset += data.len();
    }
    for (_, data) in &sorted {
        let start = align(out.len()).ok_or(ArchiveError::BadOffset)?;
        out.resize(start, 0);
        out.extend_from_slice(data);
    }
    let end = align(out.len()).ok_or(ArchiveError::BadOffset)?;
    out.resize(end, 0);
    Ok(out)
}

#[cfg(test)]
mod tests;
