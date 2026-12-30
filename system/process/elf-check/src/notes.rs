//! The parser for ELF notes. It looks for the one note that records the
//! kernel ABI version a program was built for (ADR 0044).
//!
//! Offsets count from the start of the segment. Every header, name, and
//! descriptor must lie inside its segment, and every segment inside the
//! image, also for notes that are otherwise ignored. Only the padding after
//! the last descriptor can be missing. A damaged ABI note is an error and
//! never reads as a program without one.

use abi::version::{
    NOTE_DESCRIPTOR_SIZE, NOTE_NAME, NOTE_NAME_SIZE, NOTE_PREFIX, NOTE_TYPE, Version,
};

use super::{ElfError, PROGRAM_HEADER_SIZE, PT_NOTE, read_u16, read_u32, read_u64};

/// Name size, descriptor size, and type.
const NOTE_HEADER_SIZE: usize = 12;
/// The alignment of the segment that holds the ABI note.
const ABI_NOTE_ALIGNMENT: usize = 4;

/// The version in the image's ABI note, or `None` if it has none.
///
/// # Errors
///
/// [`ElfError::BadNoteAlignment`], [`ElfError::NoteOutOfBounds`],
/// [`ElfError::BadAbiNote`], or [`ElfError::DuplicateAbiNote`], for the
/// first `PT_NOTE` segment or note that breaks the rules above.
pub(super) fn abi_version(
    image: &[u8],
    headers: &[[u8; PROGRAM_HEADER_SIZE]],
) -> Result<Option<Version>, ElfError> {
    let mut found = None;
    for header in headers {
        if read_u32(header, 0) != Some(PT_NOTE) {
            continue;
        }

        let mut notes = Notes::in_segment(image, header)?;
        while let Some(note) = notes.next()? {
            if !note.name.starts_with(&NOTE_PREFIX) {
                continue;
            }
            let version = note
                .abi_version(notes.alignment)
                .ok_or(ElfError::BadAbiNote)?;
            if found.replace(version).is_some() {
                return Err(ElfError::DuplicateAbiNote);
            }
        }
    }

    Ok(found)
}

/// The notes left to read in one segment.
struct Notes<'a> {
    segment: &'a [u8],
    alignment: usize,
    /// Where the next note starts.
    offset: usize,
}

impl<'a> Notes<'a> {
    fn in_segment(image: &'a [u8], header: &[u8; PROGRAM_HEADER_SIZE]) -> Result<Self, ElfError> {
        let field = |offset| {
            read_u64(header, offset)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(ElfError::NoteOutOfBounds)
        };
        let (start, size) = (field(8)?, field(32)?);
        let alignment = match read_u64(header, 48) {
            Some(0 | 1 | 4) => 4,
            Some(8) => 8,
            _ => return Err(ElfError::BadNoteAlignment),
        };

        let segment = start
            .checked_add(size)
            .and_then(|end| image.get(start..end))
            .ok_or(ElfError::NoteOutOfBounds)?;
        Ok(Self {
            segment,
            alignment,
            offset: 0,
        })
    }

    /// The next note, or `None` at the end of the segment.
    fn next(&mut self) -> Result<Option<Note<'a>>, ElfError> {
        if self.offset >= self.segment.len() {
            return Ok(None);
        }

        self.read().map(Some).ok_or(ElfError::NoteOutOfBounds)
    }

    fn read(&mut self) -> Option<Note<'a>> {
        let field = |index: usize| read_u32(self.segment, self.offset.checked_add(index * 4)?);
        let name_size = field(0)?;
        let descriptor_size = field(1)?;
        let kind = field(2)?;

        let name_start = self.offset.checked_add(NOTE_HEADER_SIZE)?;
        let name_end = name_start.checked_add(usize::try_from(name_size).ok()?)?;
        let descriptor_start = name_end.checked_next_multiple_of(self.alignment)?;
        let descriptor_end =
            descriptor_start.checked_add(usize::try_from(descriptor_size).ok()?)?;
        let note = Note {
            name_size,
            descriptor_size,
            kind,
            name: self.segment.get(name_start..name_end)?,
            padding: self.segment.get(name_end..descriptor_start)?,
            descriptor: self.segment.get(descriptor_start..descriptor_end)?,
        };

        self.offset = descriptor_end.checked_next_multiple_of(self.alignment)?;
        Some(note)
    }
}

/// One note, inside its segment.
struct Note<'a> {
    name_size: u32,
    descriptor_size: u32,
    kind: u32,
    name: &'a [u8],
    /// The bytes between the name and the descriptor.
    padding: &'a [u8],
    descriptor: &'a [u8],
}

impl Note<'_> {
    /// The recorded version, if every fixed field has its value and the
    /// segment has the right alignment.
    fn abi_version(&self, segment_alignment: usize) -> Option<Version> {
        let (name, padding) = NOTE_NAME.split_at_checked(self.name.len())?;
        let is_abi_note = segment_alignment == ABI_NOTE_ALIGNMENT
            && self.name_size == NOTE_NAME_SIZE
            && self.descriptor_size == NOTE_DESCRIPTOR_SIZE
            && self.kind == NOTE_TYPE
            && self.name == name
            && self.padding == padding
            && read_u32(self.descriptor, 4) == Some(0);
        if !is_abi_note {
            return None;
        }

        Some(Version::new(
            read_u16(self.descriptor, 0)?,
            read_u16(self.descriptor, 2)?,
        ))
    }
}
