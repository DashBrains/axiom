//! Start record passed to a newly started user program (ADR 0063).
//!
//! A start record is one little-endian block of bytes placed at a multiple of
//! [`ALIGNMENT`] (8) bytes in memory. It carries a 16-byte header, up to
//! [`MAX_ITEMS`] (32) 16-byte item directory entries, and the item payloads,
//! with total length up to [`MAX_LENGTH`] (64 KiB).
//!
//! The parser reads every multi-byte field from bytes, so it requires no
//! alignment on its input slice. Validation is upfront and allocation-free:
//! [`StartRecord::parse`] checks every structural and content rule before
//! returning a record.
//!
//! # Cost
//!
//! A record has at most [`MAX_ITEMS`] (32) items and at most [`MAX_LENGTH`]
//! (64 KiB) bytes, and every operation uses bounded stack space and no heap
//! allocation. Checking duplicate item kinds takes at most 496 comparisons
//! across the 32 directory slots. One item can still hold many entries: up to
//! 4,094 handle entries (16 bytes each) or 13,100 empty argument strings (5
//! bytes each). Parsing validates every handle entry and every argument header
//! once in linear time in the entry count; [`StartRecord::find_role`] and
//! [`StartRecord::find_grant`] scan the handles item linearly.

use core::fmt;
use core::iter::FusedIterator;

use crate::Handle;
use crate::process::MAX_GRANTS;
use crate::record::{Reader, Writer};

/// Required alignment of a start record in memory and of every item offset, in
/// bytes.
///
/// The parser reads every field from byte slices, so it needs no alignment on
/// the slice it receives.
pub const ALIGNMENT: usize = 8;
/// Format number of this start record layout.
pub const FORMAT: u32 = 1;
/// Size of the start record header, in bytes.
pub const HEADER_SIZE: usize = 16;
/// Size of one item directory entry, in bytes.
pub const ITEM_SIZE: usize = 16;
/// Size of one entry in a handles item, in bytes.
pub const HANDLE_ENTRY_SIZE: usize = 16;
/// Maximum start record length, in bytes (64 KiB).
pub const MAX_LENGTH: usize = 64 * 1024;
/// Maximum number of items in one start record.
pub const MAX_ITEMS: usize = 32;
/// First role number reserved for agreement between a creator and a program.
pub const USER_ROLE_BASE: u32 = 0x1000;

const ALIGNMENT_U32: u32 = 8;
const HEADER_SIZE_U32: u32 = 16;
const ITEM_SIZE_U32: u32 = 16;
const HANDLE_ENTRY_SIZE_U32: u32 = 16;
const MAX_LENGTH_U32: u32 = 64 * 1024;
const MAX_ITEMS_U32: u32 = 32;

/// The kind of an item in a start record.
///
/// Unknown kind numbers are preserved so callers can inspect or ignore them
/// without losing their wire value.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Kind(u32);

impl Kind {
    /// Handles granted to the new process (kind 1).
    pub const HANDLES: Self = Self(1);
    /// Argument byte strings (kind 2).
    pub const ARGUMENTS: Self = Self(2);

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }
}

/// The purpose of a handle in a start record.
///
/// Roles from [`USER_ROLE_BASE`] (`0x1000`) up are agreed between one creator
/// and one program. Unknown role numbers are preserved verbatim.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Role(u32);

impl Role {
    /// Reader of the control channel (role 1, argument 0).
    pub const CONTROL: Self = Self(1);
    /// Connect endpoint of the directory, `WRITE` alone (role 2, argument 0).
    pub const DIRECTORY: Self = Self(2);
    /// Revocation domain, `WRITE` alone (role 3, argument 0).
    pub const DOMAIN: Self = Self(3);
    /// Positional grant of `spawn` (role 16, argument 0 to 3).
    pub const GRANT: Self = Self(16);

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }

    /// Whether this role lies in the creator-defined range (`0x1000` and up).
    pub const fn is_user_defined(self) -> bool {
        self.0 >= USER_ROLE_BASE
    }
}

/// One handle entry in the handles item of a start record.
///
/// On the wire a handle is 64 bits (`u64`, ADR 0044), followed by the role
/// (`u32`) and role argument (`u32`), 16 bytes in all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HandleEntry {
    /// Raw 64-bit wire handle. Never 0 in a valid record.
    pub handle: u64,
    pub role: Role,
    pub argument: u32,
}

impl HandleEntry {
    /// Encoded size of one handle entry, in bytes.
    pub const SIZE: usize = HANDLE_ENTRY_SIZE;

    /// Builds an entry from a current 32-bit [`Handle`].
    pub const fn new(handle: Handle, role: Role, argument: u32) -> Self {
        Self {
            handle: handle.to_raw() as u64,
            role,
            argument,
        }
    }

    /// Builds an entry from a raw 64-bit wire handle.
    pub const fn from_raw(handle: u64, role: Role, argument: u32) -> Self {
        Self {
            handle,
            role,
            argument,
        }
    }

    /// Control channel reader (role 1, argument 0).
    pub const fn control(handle: Handle) -> Self {
        Self::new(handle, Role::CONTROL, 0)
    }

    /// Directory connect endpoint (role 2, argument 0).
    pub const fn directory(handle: Handle) -> Self {
        Self::new(handle, Role::DIRECTORY, 0)
    }

    /// Revocation domain (role 3, argument 0).
    pub const fn domain(handle: Handle) -> Self {
        Self::new(handle, Role::DOMAIN, 0)
    }

    /// Positional grant of `spawn` (role 16, place `0..=3`).
    pub const fn grant(handle: Handle, place: u32) -> Self {
        Self::new(handle, Role::GRANT, place)
    }

    /// Returns this entry's handle as a 32-bit [`Handle`] when it is non-zero
    /// and fits in 32 bits.
    pub const fn as_handle(self) -> Option<Handle> {
        if self.handle == 0 || self.handle > u32::MAX as u64 {
            return None;
        }

        let [a, b, c, d, ..] = self.handle.to_le_bytes();
        Some(Handle::from_raw(u32::from_le_bytes([a, b, c, d])))
    }
}

/// Why a start record was refused by the parser or the writer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum StartError {
    /// The input slice is shorter than the header or the length declared in it.
    Truncated,
    /// The header format number is not [`FORMAT`] (1).
    UnsupportedFormat,
    /// The reserved header field is not 0.
    ReservedFieldNonZero,
    /// The block length exceeds [`MAX_LENGTH`] (64 KiB).
    LengthTooLarge,
    /// The item count exceeds [`MAX_ITEMS`] (32).
    TooManyItems,
    /// The declared block length is smaller than the header plus item directory.
    LengthTooShort,
    /// An item has a count of 0.
    ZeroCount,
    /// Two items have the same kind.
    DuplicateKind,
    /// An item offset is not a multiple of [`ALIGNMENT`] (8).
    OffsetUnaligned,
    /// An item starts before the end of the item directory.
    ItemBeforeTableEnd,
    /// Item offsets are not strictly rising.
    ItemsNotOrdered,
    /// An item overlaps the previous item.
    ItemsOverlap,
    /// An item extends past the declared block length or overflows `u32`.
    ItemOutOfBounds,
    /// An item's count and byte length do not match its entries.
    LengthMismatch,
    /// A handle entry carries handle value 0.
    ZeroHandle,
    /// A known role carries an argument outside its allowed values.
    InvalidRoleArgument,
    /// A singleton role (1 to 3) or a grant place (role 16, 0 to 3) appears
    /// more than once.
    DuplicateRole,
    /// An argument string is not followed by a zero byte.
    UnterminatedArgument,
    /// The caller's output buffer is smaller than the encoded start record.
    BufferTooSmall,
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self {
            Self::Truncated => "start record is shorter than its declared length",
            Self::UnsupportedFormat => "unsupported start record format",
            Self::ReservedFieldNonZero => "reserved start record header field is not zero",
            Self::LengthTooLarge => "start record length exceeds 64 KiB",
            Self::TooManyItems => "start record has more than 32 items",
            Self::LengthTooShort => "start record length is smaller than its header and item list",
            Self::ZeroCount => "start record item has count 0",
            Self::DuplicateKind => "start record contains a duplicate item kind",
            Self::OffsetUnaligned => "start record item offset is not a multiple of 8",
            Self::ItemBeforeTableEnd => "start record item begins inside the header or item list",
            Self::ItemsNotOrdered => "start record items are not listed by rising offset",
            Self::ItemsOverlap => "start record items overlap",
            Self::ItemOutOfBounds => "start record item extends past the end of the block",
            Self::LengthMismatch => "start record item count and length do not match",
            Self::ZeroHandle => "start record contains a zero handle",
            Self::InvalidRoleArgument => "start record handle argument is not valid for its role",
            Self::DuplicateRole => "start record repeats a unique handle role or grant place",
            Self::UnterminatedArgument => "start record argument string lacks a trailing zero byte",
            Self::BufferTooSmall => "output buffer is too small for the start record",
        };

        f.write_str(description)
    }
}

impl core::error::Error for StartError {}

/// Validated 16-byte header of a start record.
///
/// A new program receives only the record's address in a register. Its runtime
/// can read the first [`HEADER_SIZE`] bytes, validate the header to learn
/// [`Header::length`], and then pass the full slice to [`StartRecord::parse`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub format: u32,
    pub length: u32,
    pub item_count: u32,
}

impl Header {
    /// Parses and validates the 16-byte start record header from `bytes`.
    ///
    /// Requires no alignment on `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`StartError::Truncated`] if fewer than [`HEADER_SIZE`] bytes
    /// are given, [`StartError::UnsupportedFormat`] if `format != 1`,
    /// [`StartError::ReservedFieldNonZero`] if the reserved word is non-zero,
    /// [`StartError::TooManyItems`] if `item_count > 32`,
    /// [`StartError::LengthTooLarge`] if `length > 65_536`, or
    /// [`StartError::LengthTooShort`] if `length` cannot hold the header and
    /// item directory.
    pub fn parse(bytes: &[u8]) -> Result<Self, StartError> {
        let header_bytes: &[u8; HEADER_SIZE] = bytes.first_chunk().ok_or(StartError::Truncated)?;
        let mut reader = Reader::new(header_bytes);
        let format = reader.word();
        let length = reader.word();
        let item_count = reader.word();
        let reserved = reader.word();

        if format != FORMAT {
            return Err(StartError::UnsupportedFormat);
        }
        if reserved != 0 {
            return Err(StartError::ReservedFieldNonZero);
        }
        if item_count > MAX_ITEMS_U32 {
            return Err(StartError::TooManyItems);
        }
        if length > MAX_LENGTH_U32 {
            return Err(StartError::LengthTooLarge);
        }

        let table_end = HEADER_SIZE_U32 + item_count * ITEM_SIZE_U32;
        if length < table_end {
            return Err(StartError::LengthTooShort);
        }

        Ok(Self {
            format,
            length,
            item_count,
        })
    }
}

/// One validated item in a [`StartRecord`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Item<'a> {
    pub kind: Kind,
    pub count: u32,
    pub offset: u32,
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
struct ItemSpan {
    offset: usize,
    length: usize,
    count: usize,
}

#[derive(Clone, Copy, Debug)]
struct RawItemHeader {
    kind: u32,
    count: u32,
    offset: u32,
    length: u32,
}

/// A validated start record borrowed from its byte block.
///
/// [`StartRecord::parse`] checks every rule before returning a value. All
/// accessors read from the validated slice and never panic.
#[derive(Clone, Copy, Debug)]
pub struct StartRecord<'a> {
    block: &'a [u8],
    item_count: usize,
    handles: Option<ItemSpan>,
    arguments: Option<ItemSpan>,
}

impl<'a> StartRecord<'a> {
    /// Parses and validates a start record from `bytes`.
    ///
    /// Takes the block length from the header and ignores any trailing bytes
    /// after it. Unknown item kinds and unknown handle roles are accepted.
    /// Reads all fields from bytes, so `bytes` requires no alignment.
    ///
    /// # Errors
    ///
    /// Returns the first [`StartError`] violated by the header, item directory,
    /// handles item, or arguments item.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, StartError> {
        let header = Header::parse(bytes)?;
        let header_len = usize::try_from(header.length).map_err(|_| StartError::Truncated)?;
        let block = bytes.get(..header_len).ok_or(StartError::Truncated)?;
        let item_count =
            usize::try_from(header.item_count).map_err(|_| StartError::TooManyItems)?;
        let table_end = HEADER_SIZE_U32 + header.item_count * ITEM_SIZE_U32;

        let mut seen_kinds = [0u32; MAX_ITEMS];
        let mut seen_count = 0usize;
        let mut prev: Option<(u32, u32)> = None;
        let mut handles = None;
        let mut arguments = None;

        for index in 0..item_count {
            let dir_offset = HEADER_SIZE + index * ITEM_SIZE;
            let raw = read_item_header(block, dir_offset)?;

            if raw.count == 0 {
                return Err(StartError::ZeroCount);
            }
            if seen_kinds
                .get(..seen_count)
                .is_some_and(|kinds| kinds.contains(&raw.kind))
            {
                return Err(StartError::DuplicateKind);
            }
            if let Some(slot) = seen_kinds.get_mut(seen_count) {
                *slot = raw.kind;
                seen_count += 1;
            }
            if !raw.offset.is_multiple_of(ALIGNMENT_U32) {
                return Err(StartError::OffsetUnaligned);
            }
            if raw.offset < table_end {
                return Err(StartError::ItemBeforeTableEnd);
            }
            if let Some((prev_offset, prev_end)) = prev {
                if raw.offset <= prev_offset {
                    return Err(StartError::ItemsNotOrdered);
                }
                if raw.offset < prev_end {
                    return Err(StartError::ItemsOverlap);
                }
            }

            let end = raw
                .offset
                .checked_add(raw.length)
                .ok_or(StartError::ItemOutOfBounds)?;
            if end > header.length {
                return Err(StartError::ItemOutOfBounds);
            }
            prev = Some((raw.offset, end));

            let start_usize =
                usize::try_from(raw.offset).map_err(|_| StartError::ItemOutOfBounds)?;
            let len_usize = usize::try_from(raw.length).map_err(|_| StartError::ItemOutOfBounds)?;
            let count_usize = usize::try_from(raw.count).map_err(|_| StartError::LengthMismatch)?;
            let span = ItemSpan {
                offset: start_usize,
                length: len_usize,
                count: count_usize,
            };

            match Kind::from_raw(raw.kind) {
                Kind::HANDLES => handles = Some(span),
                Kind::ARGUMENTS => arguments = Some(span),
                _ => {}
            }
        }

        if let Some(span) = handles {
            let end = span
                .offset
                .checked_add(span.length)
                .ok_or(StartError::ItemOutOfBounds)?;
            let payload = block
                .get(span.offset..end)
                .ok_or(StartError::ItemOutOfBounds)?;
            let count = u32::try_from(span.count).map_err(|_| StartError::LengthMismatch)?;
            validate_handles(payload, count)?;
        }

        if let Some(span) = arguments {
            let end = span
                .offset
                .checked_add(span.length)
                .ok_or(StartError::ItemOutOfBounds)?;
            let payload = block
                .get(span.offset..end)
                .ok_or(StartError::ItemOutOfBounds)?;
            let count = u32::try_from(span.count).map_err(|_| StartError::LengthMismatch)?;
            validate_arguments(payload, count)?;
        }

        Ok(Self {
            block,
            item_count,
            handles,
            arguments,
        })
    }

    /// The exact validated record bytes, trimmed to the length in the header.
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.block
    }

    /// Number of items in the directory (at most [`MAX_ITEMS`]).
    pub const fn item_count(&self) -> usize {
        self.item_count
    }

    /// Number of handle entries in the handles item, or 0 if absent.
    pub const fn handle_count(&self) -> usize {
        match self.handles {
            Some(span) => span.count,
            None => 0,
        }
    }

    /// Number of argument strings in the arguments item, or 0 if absent.
    pub const fn argument_count(&self) -> usize {
        match self.arguments {
            Some(span) => span.count,
            None => 0,
        }
    }

    /// Walks all items in directory order, including unknown kinds.
    pub const fn items(&self) -> Items<'a> {
        Items {
            block: self.block,
            item_count: self.item_count,
            index: 0,
        }
    }

    /// Walks all handle entries in order, including unknown roles.
    pub fn handles(&self) -> Handles<'a> {
        let Some(span) = self.handles else {
            return Handles {
                payload: &[],
                cursor: 0,
                remaining: 0,
            };
        };

        let end = span.offset.saturating_add(span.length);
        let payload = self.block.get(span.offset..end).unwrap_or(&[]);

        Handles {
            payload,
            cursor: 0,
            remaining: span.count,
        }
    }

    /// Returns the first handle entry with `role`, if any.
    ///
    /// Roles 1 to 3 occur at most once. For role 16 see [`Self::find_grant`].
    /// Linear in the number of handles.
    pub fn find_role(&self, role: Role) -> Option<HandleEntry> {
        self.handles().find(|entry| entry.role == role)
    }

    /// Returns the `spawn` grant (role 16) at `place` (`0..=3`), if present.
    ///
    /// Linear in the number of handles.
    pub fn find_grant(&self, place: u32) -> Option<HandleEntry> {
        self.handles()
            .find(|entry| entry.role == Role::GRANT && entry.argument == place)
    }

    /// Walks all argument byte strings in order, without their trailing zero
    /// bytes. An argument may be empty and may contain interior zero bytes.
    pub fn arguments(&self) -> Arguments<'a> {
        let Some(span) = self.arguments else {
            return Arguments {
                payload: &[],
                cursor: 0,
                remaining: 0,
            };
        };

        let end = span.offset.saturating_add(span.length);
        let payload = self.block.get(span.offset..end).unwrap_or(&[]);

        Arguments {
            payload,
            cursor: 0,
            remaining: span.count,
        }
    }
}

/// Iterator over all items in a [`StartRecord`], including unknown kinds.
#[derive(Clone, Debug)]
pub struct Items<'a> {
    block: &'a [u8],
    item_count: usize,
    index: usize,
}

impl<'a> Iterator for Items<'a> {
    type Item = Item<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.item_count {
            return None;
        }

        let dir_offset = HEADER_SIZE.checked_add(self.index.checked_mul(ITEM_SIZE)?)?;
        let raw = read_item_header(self.block, dir_offset).ok()?;
        let start = usize::try_from(raw.offset).ok()?;
        let len = usize::try_from(raw.length).ok()?;
        let end = start.checked_add(len)?;
        let bytes = self.block.get(start..end)?;
        self.index += 1;

        Some(Item {
            kind: Kind::from_raw(raw.kind),
            count: raw.count,
            offset: raw.offset,
            bytes,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.item_count.saturating_sub(self.index);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for Items<'_> {}
impl FusedIterator for Items<'_> {}

/// Iterator over handle entries in a [`StartRecord`].
#[derive(Clone, Debug)]
pub struct Handles<'a> {
    payload: &'a [u8],
    cursor: usize,
    remaining: usize,
}

impl Iterator for Handles<'_> {
    type Item = HandleEntry;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }

        let chunk: &[u8; HANDLE_ENTRY_SIZE] = self.payload.get(self.cursor..)?.first_chunk()?;
        self.cursor = self.cursor.checked_add(HANDLE_ENTRY_SIZE)?;
        self.remaining -= 1;

        Some(decode_handle_entry(chunk))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Handles<'_> {}
impl FusedIterator for Handles<'_> {}

/// Iterator over argument byte strings in a [`StartRecord`].
#[derive(Clone, Debug)]
pub struct Arguments<'a> {
    payload: &'a [u8],
    cursor: usize,
    remaining: usize,
}

impl<'a> Iterator for Arguments<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }

        let str_len = read_u32(self.payload, self.cursor)?;
        let str_len = usize::try_from(str_len).ok()?;
        let data_start = self.cursor.checked_add(4)?;
        let data_end = data_start.checked_add(str_len)?;
        let bytes = self.payload.get(data_start..data_end)?;
        self.cursor = data_end.checked_add(1)?;
        self.remaining -= 1;

        Some(bytes)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for Arguments<'_> {}
impl FusedIterator for Arguments<'_> {}

/// Encodes a start record for a loader (any roles, any number of arguments)
/// into a caller-supplied buffer.
///
/// For the kernel's `spawn` path, see [`spawn_len`] and [`write_spawn`].
#[derive(Clone, Copy, Debug)]
pub struct StartWriter<'a> {
    handles: &'a [HandleEntry],
    arguments: &'a [&'a [u8]],
}

struct WritePlan {
    item_count: u32,
    handles: Option<PlannedItem>,
    arguments: Option<PlannedItem>,
    total_len: usize,
}

#[derive(Clone, Copy)]
struct PlannedItem {
    kind: Kind,
    count: u32,
    offset: usize,
    length: usize,
}

impl<'a> StartWriter<'a> {
    /// Creates a writer for `handles` and `arguments`.
    ///
    /// An empty `handles` slice omits the handles item. An empty `arguments`
    /// slice omits the arguments item. To encode one empty argument, pass
    /// `&[b""]`.
    pub const fn new(handles: &'a [HandleEntry], arguments: &'a [&'a [u8]]) -> Self {
        Self { handles, arguments }
    }

    /// Validates the inputs and returns the exact encoded length, in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`StartError::ZeroHandle`], [`StartError::InvalidRoleArgument`],
    /// [`StartError::DuplicateRole`], or [`StartError::LengthTooLarge`] if the
    /// resulting record would be refused by [`StartRecord::parse`].
    pub fn encoded_len(&self) -> Result<usize, StartError> {
        Ok(self.plan()?.total_len)
    }

    /// Validates the inputs and writes the start record into `out`, returning
    /// the number of bytes written.
    ///
    /// Any padding bytes between items are written as 0. On any error, the
    /// header bytes at the start of `out` (up to [`HEADER_SIZE`]) are zeroed so
    /// no half-valid or stale record left in `out` can pass
    /// [`StartRecord::parse`].
    ///
    /// # Errors
    ///
    /// Returns [`StartError::BufferTooSmall`] if `out.len()` is less than
    /// [`Self::encoded_len`], or the same validation error as
    /// [`Self::encoded_len`].
    pub fn write(&self, out: &mut [u8]) -> Result<usize, StartError> {
        let plan = match self.plan() {
            Ok(plan) => plan,
            Err(error) => {
                invalidate_header(out);
                return Err(error);
            }
        };

        let Some(dst) = out.get_mut(..plan.total_len) else {
            invalidate_header(out);
            return Err(StartError::BufferTooSmall);
        };

        // Keep format = 0 until every item and payload byte is in place.
        invalidate_header(dst);

        let mut dir_index = 0usize;
        let mut prev_end = HEADER_SIZE + (plan.item_count as usize) * ITEM_SIZE;

        if let Some(item) = plan.handles {
            zero_gap(dst, prev_end, item.offset);
            write_item_header(dst, HEADER_SIZE + dir_index * ITEM_SIZE, item);
            write_handles_payload(dst, item.offset, self.handles);
            dir_index += 1;
            prev_end = item.offset + item.length;
        }

        if let Some(item) = plan.arguments {
            zero_gap(dst, prev_end, item.offset);
            write_item_header(dst, HEADER_SIZE + dir_index * ITEM_SIZE, item);
            write_arguments_payload(dst, item.offset, self.arguments);
        }

        let total_len_u32 = u32::try_from(plan.total_len).map_err(|_| {
            invalidate_header(dst);
            StartError::LengthTooLarge
        })?;
        write_header(dst, total_len_u32, plan.item_count);

        Ok(plan.total_len)
    }

    fn plan(&self) -> Result<WritePlan, StartError> {
        let mut seen = SeenRoles::default();
        for &entry in self.handles {
            validate_handle_entry(entry, &mut seen)?;
        }

        let mut item_count = 0u32;
        let handles_len = if self.handles.is_empty() {
            None
        } else {
            let count =
                u32::try_from(self.handles.len()).map_err(|_| StartError::LengthTooLarge)?;
            let length = self
                .handles
                .len()
                .checked_mul(HANDLE_ENTRY_SIZE)
                .ok_or(StartError::LengthTooLarge)?;
            item_count += 1;
            Some((count, length))
        };

        let arguments_len = if self.arguments.is_empty() {
            None
        } else {
            let count =
                u32::try_from(self.arguments.len()).map_err(|_| StartError::LengthTooLarge)?;
            let mut length = 0usize;
            for arg in self.arguments {
                let entry_len = arg.len().checked_add(5).ok_or(StartError::LengthTooLarge)?;
                length = length
                    .checked_add(entry_len)
                    .ok_or(StartError::LengthTooLarge)?;
                if length > MAX_LENGTH {
                    return Err(StartError::LengthTooLarge);
                }
            }
            item_count += 1;
            Some((count, length))
        };

        let mut cursor = HEADER_SIZE + (item_count as usize) * ITEM_SIZE;
        let handles = if let Some((count, length)) = handles_len {
            let offset = align_up(cursor, ALIGNMENT).ok_or(StartError::LengthTooLarge)?;
            cursor = offset
                .checked_add(length)
                .ok_or(StartError::LengthTooLarge)?;
            Some(PlannedItem {
                kind: Kind::HANDLES,
                count,
                offset,
                length,
            })
        } else {
            None
        };

        let arguments = if let Some((count, length)) = arguments_len {
            let offset = align_up(cursor, ALIGNMENT).ok_or(StartError::LengthTooLarge)?;
            cursor = offset
                .checked_add(length)
                .ok_or(StartError::LengthTooLarge)?;
            Some(PlannedItem {
                kind: Kind::ARGUMENTS,
                count,
                offset,
                length,
            })
        } else {
            None
        };

        if cursor > MAX_LENGTH {
            return Err(StartError::LengthTooLarge);
        }

        Ok(WritePlan {
            item_count,
            handles,
            arguments,
            total_len: cursor,
        })
    }
}

/// Returns the exact encoded length of a `spawn` start record.
///
/// Each handle in `grants` is encoded with [`Role::GRANT`] and its index as its
/// place (`0..grants.len()`). When `args` is non-empty it is encoded as one
/// argument string; when `args` is empty no arguments item is emitted.
///
/// # Errors
///
/// Returns [`StartError::InvalidRoleArgument`] if `grants.len()` exceeds
/// [`MAX_GRANTS`], [`StartError::ZeroHandle`] if any handle is 0, or
/// [`StartError::LengthTooLarge`] if the record exceeds [`MAX_LENGTH`].
pub fn spawn_len(grants: &[Handle], args: &[u8]) -> Result<usize, StartError> {
    let (entries, count) = spawn_handles(grants)?;
    let handles = entries.get(..count).unwrap_or(&[]);
    let single = [args];
    let arguments: &[&[u8]] = if args.is_empty() { &[] } else { &single };

    StartWriter::new(handles, arguments).encoded_len()
}

/// Writes a `spawn` start record into `out`, returning the bytes written.
///
/// On any error, zeroes up to [`HEADER_SIZE`] bytes at the start of `out` so no
/// half-valid or stale record can pass [`StartRecord::parse`].
///
/// # Errors
///
/// Returns [`StartError::BufferTooSmall`] if `out` is too short, or the same
/// validation error as [`spawn_len`].
pub fn write_spawn(grants: &[Handle], args: &[u8], out: &mut [u8]) -> Result<usize, StartError> {
    let (entries, count) = match spawn_handles(grants) {
        Ok(handles) => handles,
        Err(error) => {
            invalidate_header(out);
            return Err(error);
        }
    };
    let handles = entries.get(..count).unwrap_or(&[]);
    let single = [args];
    let arguments: &[&[u8]] = if args.is_empty() { &[] } else { &single };

    StartWriter::new(handles, arguments).write(out)
}

fn spawn_handles(grants: &[Handle]) -> Result<([HandleEntry; MAX_GRANTS], usize), StartError> {
    if grants.len() > MAX_GRANTS {
        return Err(StartError::InvalidRoleArgument);
    }

    let mut entries = [HandleEntry::from_raw(0, Role::GRANT, 0); MAX_GRANTS];
    for (place, (&handle, slot)) in grants.iter().zip(entries.iter_mut()).enumerate() {
        let place = u32::try_from(place).map_err(|_| StartError::InvalidRoleArgument)?;
        *slot = HandleEntry::grant(handle, place);
    }

    Ok((entries, grants.len()))
}

#[derive(Default)]
struct SeenRoles {
    control: bool,
    directory: bool,
    domain: bool,
    grants: [bool; MAX_GRANTS],
}

fn validate_handle_entry(entry: HandleEntry, seen: &mut SeenRoles) -> Result<(), StartError> {
    if entry.handle == 0 {
        return Err(StartError::ZeroHandle);
    }

    match entry.role {
        Role::CONTROL => {
            if entry.argument != 0 {
                return Err(StartError::InvalidRoleArgument);
            }
            if seen.control {
                return Err(StartError::DuplicateRole);
            }
            seen.control = true;
        }
        Role::DIRECTORY => {
            if entry.argument != 0 {
                return Err(StartError::InvalidRoleArgument);
            }
            if seen.directory {
                return Err(StartError::DuplicateRole);
            }
            seen.directory = true;
        }
        Role::DOMAIN => {
            if entry.argument != 0 {
                return Err(StartError::InvalidRoleArgument);
            }
            if seen.domain {
                return Err(StartError::DuplicateRole);
            }
            seen.domain = true;
        }
        Role::GRANT => {
            let place = usize::try_from(entry.argument)
                .ok()
                .filter(|&place| place < MAX_GRANTS)
                .ok_or(StartError::InvalidRoleArgument)?;
            let Some(slot) = seen.grants.get_mut(place) else {
                return Err(StartError::InvalidRoleArgument);
            };
            if *slot {
                return Err(StartError::DuplicateRole);
            }
            *slot = true;
        }
        _ => {}
    }

    Ok(())
}

fn validate_handles(payload: &[u8], count: u32) -> Result<(), StartError> {
    let expected = count
        .checked_mul(HANDLE_ENTRY_SIZE_U32)
        .ok_or(StartError::LengthMismatch)?;
    let expected = usize::try_from(expected).map_err(|_| StartError::LengthMismatch)?;
    if payload.len() != expected {
        return Err(StartError::LengthMismatch);
    }

    let (chunks, remainder) = payload.as_chunks::<HANDLE_ENTRY_SIZE>();
    if !remainder.is_empty() {
        return Err(StartError::LengthMismatch);
    }

    let mut seen = SeenRoles::default();
    for chunk in chunks {
        validate_handle_entry(decode_handle_entry(chunk), &mut seen)?;
    }

    Ok(())
}

fn validate_arguments(payload: &[u8], count: u32) -> Result<(), StartError> {
    let mut cursor = 0usize;
    for _ in 0..count {
        let str_len = read_u32(payload, cursor).ok_or(StartError::LengthMismatch)?;
        let str_len = usize::try_from(str_len).map_err(|_| StartError::LengthMismatch)?;
        let data_start = cursor.checked_add(4).ok_or(StartError::LengthMismatch)?;
        let nul_at = data_start
            .checked_add(str_len)
            .ok_or(StartError::LengthMismatch)?;
        let terminator = *payload.get(nul_at).ok_or(StartError::LengthMismatch)?;
        if terminator != 0 {
            return Err(StartError::UnterminatedArgument);
        }
        cursor = nul_at.checked_add(1).ok_or(StartError::LengthMismatch)?;
    }

    if cursor != payload.len() {
        return Err(StartError::LengthMismatch);
    }

    Ok(())
}

fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let chunk: [u8; 4] = bytes.get(at..)?.first_chunk().copied()?;
    Some(u32::from_le_bytes(chunk))
}

fn read_item_header(bytes: &[u8], at: usize) -> Result<RawItemHeader, StartError> {
    let chunk: &[u8; ITEM_SIZE] = bytes
        .get(at..)
        .and_then(<[u8]>::first_chunk)
        .ok_or(StartError::Truncated)?;
    let mut reader = Reader::new(chunk);

    Ok(RawItemHeader {
        kind: reader.word(),
        count: reader.word(),
        offset: reader.word(),
        length: reader.word(),
    })
}

fn decode_handle_entry(bytes: &[u8; HANDLE_ENTRY_SIZE]) -> HandleEntry {
    let mut reader = Reader::new(bytes);

    HandleEntry {
        handle: reader.long(),
        role: Role::from_raw(reader.word()),
        argument: reader.word(),
    }
}

fn encode_handle_entry(entry: HandleEntry) -> [u8; HANDLE_ENTRY_SIZE] {
    let mut writer = Writer::new();
    writer.long(entry.handle);
    writer.word(entry.role.to_raw());
    writer.word(entry.argument);
    writer.finish()
}

fn write_header(dst: &mut [u8], length: u32, item_count: u32) {
    let mut writer = Writer::<HEADER_SIZE>::new();
    writer.word(FORMAT);
    writer.word(length);
    writer.word(item_count);
    writer.word(0);

    if let Some(slot) = dst.first_chunk_mut::<HEADER_SIZE>() {
        *slot = writer.finish();
    }
}

fn write_item_header(dst: &mut [u8], at: usize, item: PlannedItem) {
    let Ok(offset) = u32::try_from(item.offset) else {
        return;
    };
    let Ok(length) = u32::try_from(item.length) else {
        return;
    };

    let mut writer = Writer::<ITEM_SIZE>::new();
    writer.word(item.kind.to_raw());
    writer.word(item.count);
    writer.word(offset);
    writer.word(length);

    if let Some(slot) = dst
        .get_mut(at..)
        .and_then(<[u8]>::first_chunk_mut::<ITEM_SIZE>)
    {
        *slot = writer.finish();
    }
}

fn write_handles_payload(dst: &mut [u8], at: usize, handles: &[HandleEntry]) {
    let mut cursor = at;
    for &entry in handles {
        if let Some(slot) = dst
            .get_mut(cursor..)
            .and_then(<[u8]>::first_chunk_mut::<HANDLE_ENTRY_SIZE>)
        {
            *slot = encode_handle_entry(entry);
        }
        cursor += HANDLE_ENTRY_SIZE;
    }
}

fn write_arguments_payload(dst: &mut [u8], at: usize, arguments: &[&[u8]]) {
    let mut cursor = at;
    for arg in arguments {
        let Ok(len_u32) = u32::try_from(arg.len()) else {
            return;
        };
        if let Some(len_slot) = dst.get_mut(cursor..).and_then(<[u8]>::first_chunk_mut::<4>) {
            *len_slot = len_u32.to_le_bytes();
        }
        cursor += 4;

        if let Some(data_slot) = dst.get_mut(cursor..cursor + arg.len()) {
            data_slot.copy_from_slice(arg);
        }
        cursor += arg.len();

        if let Some(nul_slot) = dst.get_mut(cursor) {
            *nul_slot = 0;
        }
        cursor += 1;
    }
}

fn zero_gap(dst: &mut [u8], start: usize, end: usize) {
    if let Some(gap) = dst.get_mut(start..end) {
        gap.fill(0);
    }
}

fn invalidate_header(out: &mut [u8]) {
    let clear = out.len().min(HEADER_SIZE);
    if let Some(prefix) = out.get_mut(..clear) {
        prefix.fill(0);
    }
}

const fn align_up(value: usize, align: usize) -> Option<usize> {
    let Some(sum) = value.checked_add(align - 1) else {
        return None;
    };

    Some(sum & !(align - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_u32(buf: &mut [u8], at: usize, value: u32) {
        buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(buf: &mut [u8], at: usize, value: u64) {
        buf[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// Raw builder used in tests to assemble arbitrary item sequences (including
    /// unknown kinds and custom item orderings) with aligned offsets and zeroed
    /// padding between items.
    fn build_raw_record(items: &[(u32, u32, &[u8])]) -> Vec<u8> {
        let table_end = HEADER_SIZE + items.len() * ITEM_SIZE;
        let mut cursor = table_end;
        let mut offsets = Vec::with_capacity(items.len());
        for &(_, _, payload) in items {
            let offset = align_up(cursor, ALIGNMENT).unwrap();
            offsets.push(offset);
            cursor = offset + payload.len();
        }

        let mut buf = vec![0u8; cursor];
        put_u32(&mut buf, 0, FORMAT);
        put_u32(&mut buf, 4, u32::try_from(cursor).unwrap());
        put_u32(&mut buf, 8, u32::try_from(items.len()).unwrap());
        put_u32(&mut buf, 12, 0);

        for (index, (&(kind, count, payload), &offset)) in
            items.iter().zip(offsets.iter()).enumerate()
        {
            let dir = HEADER_SIZE + index * ITEM_SIZE;
            put_u32(&mut buf, dir, kind);
            put_u32(&mut buf, dir + 4, count);
            put_u32(&mut buf, dir + 8, u32::try_from(offset).unwrap());
            put_u32(&mut buf, dir + 12, u32::try_from(payload.len()).unwrap());
            buf[offset..offset + payload.len()].copy_from_slice(payload);
        }

        buf
    }

    fn sample_handles() -> Vec<HandleEntry> {
        vec![
            HandleEntry::control(Handle::new(0, 1)),
            HandleEntry::directory(Handle::new(1, 1)),
            HandleEntry::domain(Handle::new(2, 1)),
            HandleEntry::grant(Handle::new(3, 2), 0),
            HandleEntry::grant(Handle::new(4, 2), 3),
            HandleEntry::new(Handle::new(5, 3), Role::from_raw(USER_ROLE_BASE), 0x42),
        ]
    }

    #[test]
    fn constants_and_names_are_fixed() {
        assert_eq!(ALIGNMENT, 8);
        assert_eq!(FORMAT, 1);
        assert_eq!(HEADER_SIZE, 16);
        assert_eq!(ITEM_SIZE, 16);
        assert_eq!(HANDLE_ENTRY_SIZE, 16);
        assert_eq!(MAX_LENGTH, 65_536);
        assert_eq!(MAX_ITEMS, 32);
        assert_eq!(USER_ROLE_BASE, 0x1000);

        assert_eq!(Kind::HANDLES.to_raw(), 1);
        assert_eq!(Kind::ARGUMENTS.to_raw(), 2);
        assert_eq!(Role::CONTROL.to_raw(), 1);
        assert_eq!(Role::DIRECTORY.to_raw(), 2);
        assert_eq!(Role::DOMAIN.to_raw(), 3);
        assert_eq!(Role::GRANT.to_raw(), 16);
        assert!(!Role::GRANT.is_user_defined());
        assert!(!Role::from_raw(0x0fff).is_user_defined());
        assert!(Role::from_raw(0x1000).is_user_defined());
        assert!(Role::from_raw(u32::MAX).is_user_defined());
    }

    #[test]
    fn layout_matches_hand_written_fixture_byte_by_byte() {
        // Hand-written fixture:
        // Header (16 bytes): format=1, length=109, item_count=2, reserved=0
        // Item 0 (16 bytes): kind=1 (handles), count=3, offset=48, length=48
        // Item 1 (16 bytes): kind=2 (arguments), count=2, offset=96, length=13
        // Handles at 48 (48 bytes):
        //   0: handle=0x0001_0000 (slot 0, gen 1), role=1 (control), arg=0
        //   1: handle=0x0002_0005 (slot 5, gen 2), role=16 (grant), arg=2
        //   2: handle=0x0001_0000_0003_0007 (64-bit), role=0x1000, arg=0x1122_3344
        // Arguments at 96 (13 bytes):
        //   0: len=3, b"a\0b", NUL  (8 bytes)
        //   1: len=0, b"", NUL     (5 bytes)
        let fixture: [u8; 109] = [
            // Header
            1, 0, 0, 0, // format = 1
            109, 0, 0, 0, // length = 109
            2, 0, 0, 0, // item_count = 2
            0, 0, 0, 0, // reserved = 0
            // Item 0: handles
            1, 0, 0, 0, // kind = 1
            3, 0, 0, 0, // count = 3
            48, 0, 0, 0, // offset = 48
            48, 0, 0, 0, // length = 48
            // Item 1: arguments
            2, 0, 0, 0, // kind = 2
            2, 0, 0, 0, // count = 2
            96, 0, 0, 0, // offset = 96
            13, 0, 0, 0, // length = 13
            // Handle 0
            0, 0, 1, 0, 0, 0, 0, 0, // handle = 0x0001_0000
            1, 0, 0, 0, // role = 1 (control)
            0, 0, 0, 0, // arg = 0
            // Handle 1
            5, 0, 2, 0, 0, 0, 0, 0, // handle = 0x0002_0005
            16, 0, 0, 0, // role = 16 (grant)
            2, 0, 0, 0, // arg = 2
            // Handle 2
            7, 0, 3, 0, 1, 0, 0, 0, // handle = 0x0000_0001_0003_0007
            0, 0x10, 0, 0, // role = 0x1000
            0x44, 0x33, 0x22, 0x11, // arg = 0x1122_3344
            // Argument 0: "a\0b"
            3, 0, 0, 0, b'a', 0, b'b', 0, // Argument 1: ""
            0, 0, 0, 0, 0,
        ];

        let parsed = StartRecord::parse(&fixture).expect("hand-written fixture is valid");
        assert_eq!(parsed.as_bytes(), &fixture);
        assert_eq!(parsed.item_count(), 2);
        assert_eq!(parsed.handle_count(), 3);
        assert_eq!(parsed.argument_count(), 2);

        let handles: Vec<HandleEntry> = parsed.handles().collect();
        assert_eq!(
            handles,
            vec![
                HandleEntry::control(Handle::new(0, 1)),
                HandleEntry::grant(Handle::new(5, 2), 2),
                HandleEntry::from_raw(0x0000_0001_0003_0007, Role::from_raw(0x1000), 0x1122_3344),
            ]
        );
        assert_eq!(handles[0].as_handle(), Some(Handle::new(0, 1)));
        assert_eq!(handles[1].as_handle(), Some(Handle::new(5, 2)));
        assert_eq!(handles[2].as_handle(), None);

        assert_eq!(parsed.find_role(Role::CONTROL), Some(handles[0]));
        assert_eq!(parsed.find_role(Role::DIRECTORY), None);
        assert_eq!(parsed.find_grant(2), Some(handles[1]));
        assert_eq!(parsed.find_grant(0), None);
        assert_eq!(parsed.find_role(Role::from_raw(0x1000)), Some(handles[2]));

        let args: Vec<&[u8]> = parsed.arguments().collect();
        assert_eq!(args, vec![&b"a\0b"[..], &b""[..]]);

        let items: Vec<Item<'_>> = parsed.items().collect();
        assert_eq!(items.len(), 2);
        assert_eq!(
            (
                items[0].kind,
                items[0].count,
                items[0].offset,
                items[0].bytes.len()
            ),
            (Kind::HANDLES, 3, 48, 48)
        );
        assert_eq!(
            (
                items[1].kind,
                items[1].count,
                items[1].offset,
                items[1].bytes.len()
            ),
            (Kind::ARGUMENTS, 2, 96, 13)
        );

        let writer = StartWriter::new(&handles, &[b"a\0b", b""]);
        assert_eq!(writer.encoded_len(), Ok(fixture.len()));
        let mut out = vec![0xAAu8; fixture.len()];
        assert_eq!(writer.write(&mut out), Ok(fixture.len()));
        assert_eq!(out, fixture);
    }

    #[test]
    fn spawn_layout_matches_hand_written_fixture_byte_by_byte() {
        let fixture: [u8; 88] = [
            // Header: format=1, length=88, items=2, reserved=0
            1, 0, 0, 0, 88, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            // Item 0: handles, count=2, offset=48, length=32
            1, 0, 0, 0, 2, 0, 0, 0, 48, 0, 0, 0, 32, 0, 0, 0,
            // Item 1: arguments, count=1, offset=80, length=8
            2, 0, 0, 0, 1, 0, 0, 0, 80, 0, 0, 0, 8, 0, 0, 0,
            // Grant 0: handle=0x0001_0000, role=16, place=0
            0, 0, 1, 0, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0,
            // Grant 1: handle=0x0001_0001, role=16, place=1
            1, 0, 1, 0, 0, 0, 0, 0, 16, 0, 0, 0, 1, 0, 0, 0, // Arg 0: len=3, "foo", NUL
            3, 0, 0, 0, b'f', b'o', b'o', 0,
        ];

        let grants = [Handle::new(0, 1), Handle::new(1, 1)];
        assert_eq!(spawn_len(&grants, b"foo"), Ok(fixture.len()));
        let mut out = vec![0x55u8; fixture.len()];
        assert_eq!(write_spawn(&grants, b"foo", &mut out), Ok(fixture.len()));
        assert_eq!(out, fixture);

        let parsed = StartRecord::parse(&out).unwrap();
        assert_eq!(
            parsed.find_grant(0).and_then(HandleEntry::as_handle),
            Some(grants[0])
        );
        assert_eq!(
            parsed.find_grant(1).and_then(HandleEntry::as_handle),
            Some(grants[1])
        );
        assert_eq!(parsed.find_grant(2), None);
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), vec![&b"foo"[..]]);
    }

    #[test]
    fn empty_record_no_arguments_empty_argument_and_interior_nuls() {
        // Empty record: no handles, no arguments -> 16 bytes, 0 items.
        let writer = StartWriter::new(&[], &[]);
        assert_eq!(writer.encoded_len(), Ok(HEADER_SIZE));
        let mut buf = [0xFFu8; HEADER_SIZE];
        assert_eq!(writer.write(&mut buf), Ok(HEADER_SIZE));
        assert_eq!(buf, [1, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let parsed = StartRecord::parse(&buf).unwrap();
        assert_eq!(parsed.item_count(), 0);
        assert_eq!(parsed.handle_count(), 0);
        assert_eq!(parsed.argument_count(), 0);
        assert_eq!(parsed.items().len(), 0);
        assert_eq!(parsed.handles().len(), 0);
        assert_eq!(parsed.arguments().len(), 0);

        // Spawn with empty args emits no arguments item.
        let grants = [Handle::new(0, 1)];
        let len = spawn_len(&grants, b"").unwrap();
        let mut spawn_buf = vec![0u8; len];
        assert_eq!(write_spawn(&grants, b"", &mut spawn_buf), Ok(len));
        let parsed = StartRecord::parse(&spawn_buf).unwrap();
        assert_eq!(parsed.item_count(), 1);
        assert_eq!(parsed.argument_count(), 0);
        assert_eq!(parsed.arguments().next(), None);

        // One empty argument -> item present with 1 string of length 0 (5 bytes).
        let empty_arg = StartWriter::new(&[], &[b""]);
        assert_eq!(empty_arg.encoded_len(), Ok(HEADER_SIZE + ITEM_SIZE + 5));
        let mut arg_buf = vec![0xAAu8; HEADER_SIZE + ITEM_SIZE + 5];
        assert_eq!(empty_arg.write(&mut arg_buf), Ok(arg_buf.len()));
        let parsed = StartRecord::parse(&arg_buf).unwrap();
        assert_eq!(parsed.item_count(), 1);
        assert_eq!(parsed.argument_count(), 1);
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), vec![&b""[..]]);

        // Multiple arguments with interior zero bytes and empty strings.
        let args: &[&[u8]] = &[b"\0", b"a\0\0b", b"", b"tail\0"];
        let writer = StartWriter::new(&[], args);
        let len = writer.encoded_len().unwrap();
        let mut buf = vec![0xCCu8; len];
        assert_eq!(writer.write(&mut buf), Ok(len));
        let parsed = StartRecord::parse(&buf).unwrap();
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), args);
    }

    #[test]
    fn parser_accepts_trailing_bytes_unaligned_input_and_slack_inside_length() {
        let handles = sample_handles();
        let args: &[&[u8]] = &[b"one", b"two"];
        let writer = StartWriter::new(&handles, args);
        let len = writer.encoded_len().unwrap();

        // Unaligned input with non-zero trailing bytes behind the header length.
        let mut padded = vec![0xEEu8; len + 37];
        assert_eq!(writer.write(&mut padded[3..3 + len]), Ok(len));

        for shift in 0..8 {
            let mut shifted = vec![0xDDu8; shift + len + 17];
            shifted[shift..shift + len].copy_from_slice(&padded[3..3 + len]);
            let parsed = StartRecord::parse(&shifted[shift..]).unwrap();
            assert_eq!(parsed.as_bytes().len(), len);
            assert_eq!(parsed.handles().collect::<Vec<_>>(), handles);
            assert_eq!(parsed.arguments().collect::<Vec<_>>(), args);
        }

        // Trailing slack inside header.length (e.g. rounded up to a multiple of 8)
        // and non-zero gap bytes between items are accepted by the parser.
        let arg_payload = [2, 0, 0, 0, b'h', b'i', 0]; // 7 bytes, needs 1 byte gap before next item
        let handle_payload = encode_handle_entry(HandleEntry::control(Handle::new(0, 1)));
        let mut record = build_raw_record(&[
            (Kind::ARGUMENTS.to_raw(), 1, &arg_payload),
            (Kind::HANDLES.to_raw(), 1, &handle_payload),
        ]);
        // Byte 55 is the 1-byte alignment gap between arguments (48..55) and handles (56..72).
        assert_eq!(record[55], 0);
        record[55] = 0x99;
        // Extend header.length by 8 slack bytes.
        let new_len = record.len() + 8;
        record.resize(new_len, 0x77);
        put_u32(&mut record, 4, u32::try_from(new_len).unwrap());

        let parsed = StartRecord::parse(&record).unwrap();
        assert_eq!(parsed.as_bytes().len(), new_len);
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), vec![&b"hi"[..]]);
        assert_eq!(
            parsed.find_role(Role::CONTROL),
            Some(HandleEntry::control(Handle::new(0, 1)))
        );
    }

    #[test]
    fn valid_block_cut_at_every_length_is_refused() {
        let handles = encode_handle_entry(HandleEntry::control(Handle::new(0, 1)));
        let args = [2, 0, 0, 0, b'o', b'k', 0];
        let unknown = [0x11, 0x22, 0x33];
        let block = build_raw_record(&[
            (Kind::HANDLES.to_raw(), 1, &handles),
            (Kind::ARGUMENTS.to_raw(), 1, &args),
            (99, 1, &unknown),
        ]);

        assert!(StartRecord::parse(&block).is_ok());
        for cut in 0..block.len() {
            assert_eq!(
                StartRecord::parse(&block[..cut]).unwrap_err(),
                StartError::Truncated,
                "cut at {cut} of {}",
                block.len()
            );
        }
    }

    #[test]
    fn each_rule_broken_alone_returns_its_error() {
        let h_bytes = encode_handle_entry(HandleEntry::control(Handle::new(0, 1)));
        let a_bytes = [2, 0, 0, 0, b'h', b'i', 0];
        let base = build_raw_record(&[
            (Kind::HANDLES.to_raw(), 1, &h_bytes),
            (Kind::ARGUMENTS.to_raw(), 1, &a_bytes),
        ]);
        assert!(StartRecord::parse(&base).is_ok());

        // Format != 1
        for bad in [0, 2, u32::MAX] {
            let mut b = base.clone();
            put_u32(&mut b, 0, bad);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::UnsupportedFormat
            );
        }

        // Reserved != 0
        for bad in [1, 1 << 31, u32::MAX] {
            let mut b = base.clone();
            put_u32(&mut b, 12, bad);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::ReservedFieldNonZero
            );
        }

        // Length > 64 KiB
        for bad in [MAX_LENGTH_U32 + 1, MAX_LENGTH_U32 + 8, u32::MAX] {
            let mut b = base.clone();
            put_u32(&mut b, 4, bad);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthTooLarge
            );
        }

        // Item count > 32
        for bad in [MAX_ITEMS_U32 + 1, u32::MAX] {
            let mut b = base.clone();
            put_u32(&mut b, 8, bad);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::TooManyItems
            );
        }

        // Length < table_end (header + 2 items = 48)
        for bad in [0, 15, 16, 47] {
            let mut b = base.clone();
            put_u32(&mut b, 4, bad);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthTooShort
            );
        }

        // Zero count: handles, arguments, and unknown kind.
        for (kind, payload) in [(1, &h_bytes[..]), (2, &a_bytes[..]), (77, &[1, 2, 3][..])] {
            let b = build_raw_record(&[(kind, 0, payload)]);
            assert_eq!(StartRecord::parse(&b).unwrap_err(), StartError::ZeroCount);
        }

        // Duplicate kinds: handles, arguments, and unknown kinds (including 0).
        for (kind, payload) in [
            (1, &h_bytes[..]),
            (2, &a_bytes[..]),
            (99, &[1][..]),
            (0, &[2][..]),
        ] {
            let b = build_raw_record(&[(kind, 1, payload), (kind, 1, payload)]);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::DuplicateKind
            );
        }

        // Unaligned item offset.
        for delta in [1u32, 4, 7] {
            let mut b = build_raw_record(&[(99, 1, &[0u8; 16])]);
            put_u32(&mut b, HEADER_SIZE + 8, 32 + delta);
            put_u32(&mut b, HEADER_SIZE + 12, 8);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::OffsetUnaligned
            );
        }

        // Item offset before end of item directory (table_end = 48, offset = 32).
        let mut b = base.clone();
        put_u32(&mut b, HEADER_SIZE + 8, 32);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::ItemBeforeTableEnd
        );

        // Items not listed by rising offset (descending and equal).
        let mut descending = build_raw_record(&[(10, 1, &[1; 8]), (11, 1, &[2; 8])]);
        // Swap offsets 48 and 56.
        put_u32(&mut descending, HEADER_SIZE + 8, 56);
        put_u32(&mut descending, HEADER_SIZE + ITEM_SIZE + 8, 48);
        assert_eq!(
            StartRecord::parse(&descending).unwrap_err(),
            StartError::ItemsNotOrdered
        );

        let mut equal_zero_len = build_raw_record(&[(10, 1, &[]), (11, 1, &[2; 8])]);
        put_u32(&mut equal_zero_len, HEADER_SIZE + ITEM_SIZE + 8, 48);
        assert_eq!(
            StartRecord::parse(&equal_zero_len).unwrap_err(),
            StartError::ItemsNotOrdered
        );

        // Overlapping items: item 0 at 48..72 (24 bytes), item 1 at 56..72 (16 bytes).
        let mut overlapping = build_raw_record(&[(10, 1, &[1; 24]), (11, 1, &[2; 16])]);
        put_u32(&mut overlapping, HEADER_SIZE + ITEM_SIZE + 8, 56);
        assert_eq!(
            StartRecord::parse(&overlapping).unwrap_err(),
            StartError::ItemsOverlap
        );

        // Item extends past block length.
        let mut past_end = base.clone();
        put_u32(&mut past_end, 4, u32::try_from(base.len() - 1).unwrap());
        assert_eq!(
            StartRecord::parse(&past_end).unwrap_err(),
            StartError::ItemOutOfBounds
        );

        // Handles length mismatch.
        for bad_len in [0u32, 15, 17, 32] {
            let mut b = build_raw_record(&[(Kind::HANDLES.to_raw(), 1, &[0u8; 32])]);
            b[32..48].copy_from_slice(&h_bytes);
            put_u32(&mut b, HEADER_SIZE + 12, bad_len);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch
            );
        }

        // Zero handle.
        let zero_h = encode_handle_entry(HandleEntry::from_raw(0, Role::CONTROL, 0));
        let b = build_raw_record(&[(Kind::HANDLES.to_raw(), 1, &zero_h)]);
        assert_eq!(StartRecord::parse(&b).unwrap_err(), StartError::ZeroHandle);

        // Non-zero argument for roles 1 to 3.
        for role in [Role::CONTROL, Role::DIRECTORY, Role::DOMAIN] {
            let bad = encode_handle_entry(HandleEntry::new(Handle::new(0, 1), role, 1));
            let b = build_raw_record(&[(Kind::HANDLES.to_raw(), 1, &bad)]);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::InvalidRoleArgument
            );
        }

        // Grant place out of range (4, 5, u32::MAX).
        for place in [4, 5, u32::MAX] {
            let bad = encode_handle_entry(HandleEntry::grant(Handle::new(0, 1), place));
            let b = build_raw_record(&[(Kind::HANDLES.to_raw(), 1, &bad)]);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::InvalidRoleArgument
            );
        }

        // Duplicate roles 1 to 3.
        for role in [Role::CONTROL, Role::DIRECTORY, Role::DOMAIN] {
            let mut pair = Vec::new();
            pair.extend_from_slice(&encode_handle_entry(HandleEntry::new(
                Handle::new(0, 1),
                role,
                0,
            )));
            pair.extend_from_slice(&encode_handle_entry(HandleEntry::new(
                Handle::new(1, 1),
                role,
                0,
            )));
            let b = build_raw_record(&[(Kind::HANDLES.to_raw(), 2, &pair)]);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::DuplicateRole
            );
        }

        // Duplicate grant place for each place 0..4.
        for place in 0..4u32 {
            let mut pair = Vec::new();
            pair.extend_from_slice(&encode_handle_entry(HandleEntry::grant(
                Handle::new(0, 1),
                place,
            )));
            pair.extend_from_slice(&encode_handle_entry(HandleEntry::grant(
                Handle::new(1, 1),
                place,
            )));
            let b = build_raw_record(&[(Kind::HANDLES.to_raw(), 2, &pair)]);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::DuplicateRole
            );
        }

        // Arguments: missing NUL (too short), non-zero terminator, trailing byte,
        // count too high, count too low, truncated length prefix.
        let missing_nul =
            build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[2, 0, 0, 0, b'h', b'i'])]);
        assert_eq!(
            StartRecord::parse(&missing_nul).unwrap_err(),
            StartError::LengthMismatch
        );

        let bad_nul =
            build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[2, 0, 0, 0, b'h', b'i', 1])]);
        assert_eq!(
            StartRecord::parse(&bad_nul).unwrap_err(),
            StartError::UnterminatedArgument
        );

        let trailing =
            build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[2, 0, 0, 0, b'h', b'i', 0, 0])]);
        assert_eq!(
            StartRecord::parse(&trailing).unwrap_err(),
            StartError::LengthMismatch
        );

        let too_few =
            build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 2, &[2, 0, 0, 0, b'h', b'i', 0])]);
        assert_eq!(
            StartRecord::parse(&too_few).unwrap_err(),
            StartError::LengthMismatch
        );

        let too_many =
            build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0])]);
        assert_eq!(
            StartRecord::parse(&too_many).unwrap_err(),
            StartError::LengthMismatch
        );

        let short_prefix = build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[0, 0, 0])]);
        assert_eq!(
            StartRecord::parse(&short_prefix).unwrap_err(),
            StartError::LengthMismatch
        );
    }

    #[test]
    fn changing_every_field_of_a_valid_block_behaves_as_specified() {
        let handles = [HandleEntry::control(Handle::new(1, 2))];
        let args: &[&[u8]] = &[b"ab"];
        let writer = StartWriter::new(&handles, args);
        let len = writer.encoded_len().unwrap();
        let mut base = vec![0u8; len];
        assert_eq!(writer.write(&mut base), Ok(len));
        // Layout: header 0..16, item0 (handles) 16..32, item1 (args) 32..48,
        // handles payload 48..64, args payload 64..71. Total = 71.
        assert_eq!(len, 71);

        // 1. Header fields (0, 4, 8, 12)
        let mut b = base.clone();
        put_u32(&mut b, 0, 2);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::UnsupportedFormat
        );

        let mut b = base.clone();
        put_u32(&mut b, 4, 70);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::ItemOutOfBounds
        );

        let mut b = base.clone();
        put_u32(&mut b, 4, 72);
        assert_eq!(StartRecord::parse(&b).unwrap_err(), StartError::Truncated);

        let mut b = base.clone();
        put_u32(&mut b, 8, 1);
        let parsed = StartRecord::parse(&b).unwrap();
        assert_eq!(parsed.item_count(), 1);
        assert_eq!(parsed.argument_count(), 0);

        let mut b = base.clone();
        put_u32(&mut b, 8, 3);
        // With 3 items, table_end becomes 64, so item 0 at offset 48 lies inside the directory.
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::ItemBeforeTableEnd
        );

        let mut b = base.clone();
        put_u32(&mut b, 12, 1);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::ReservedFieldNonZero
        );

        // 2. Item 0 directory fields (16: kind, 20: count, 24: offset, 28: length)
        let mut b = base.clone();
        put_u32(&mut b, 16, 2); // collides with item 1
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::DuplicateKind
        );

        let mut b = base.clone();
        put_u32(&mut b, 16, 77); // unknown kind: accepted, handles absent
        let parsed = StartRecord::parse(&b).unwrap();
        assert_eq!(parsed.handle_count(), 0);
        assert_eq!(parsed.items().next().unwrap().kind, Kind::from_raw(77));

        let mut b = base.clone();
        put_u32(&mut b, 20, 2); // count != length/16
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        let mut b = base.clone();
        put_u32(&mut b, 24, 56); // 56 + 16 = 72 > 71
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::ItemOutOfBounds
        );

        let mut b = base.clone();
        put_u32(&mut b, 28, 15); // length != count*16
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        // 3. Item 1 directory fields (32: kind, 36: count, 40: offset, 44: length)
        let mut b = base.clone();
        put_u32(&mut b, 32, 1); // collides with item 0
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::DuplicateKind
        );

        let mut b = base.clone();
        put_u32(&mut b, 36, 2); // count too large
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        let mut b = base.clone();
        put_u32(&mut b, 40, 65); // unaligned
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::OffsetUnaligned
        );

        let mut b = base.clone();
        put_u32(&mut b, 44, 6); // length too short for "ab\0"
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        // 4. Handle entry fields (48: handle, 56: role, 60: argument)
        let mut b = base.clone();
        put_u64(&mut b, 48, 0);
        assert_eq!(StartRecord::parse(&b).unwrap_err(), StartError::ZeroHandle);

        let mut b = base.clone();
        put_u64(&mut b, 48, 0x0009_0008);
        assert_eq!(
            StartRecord::parse(&b)
                .unwrap()
                .handles()
                .next()
                .unwrap()
                .handle,
            0x0009_0008
        );

        let mut b = base.clone();
        put_u32(&mut b, 56, 0x2000);
        assert_eq!(
            StartRecord::parse(&b)
                .unwrap()
                .handles()
                .next()
                .unwrap()
                .role,
            Role::from_raw(0x2000)
        );

        let mut b = base.clone();
        put_u32(&mut b, 60, 1); // non-zero argument for role CONTROL
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::InvalidRoleArgument
        );

        // 5. Argument fields (64: str_len, 68..70: bytes, 70: NUL)
        let mut b = base.clone();
        put_u32(&mut b, 64, 1); // leaves trailing byte
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::UnterminatedArgument
        );

        let mut b = base.clone();
        b[68] = b'z';
        assert_eq!(
            StartRecord::parse(&b).unwrap().arguments().next(),
            Some(&b"zb"[..])
        );

        let mut b = base.clone();
        b[70] = 0x01;
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::UnterminatedArgument
        );
    }

    #[test]
    fn unknown_kinds_and_unknown_roles_are_accepted_and_preserved() {
        let handles = [
            HandleEntry::from_raw(1, Role::from_raw(0), 99),
            HandleEntry::from_raw(2, Role::from_raw(4), 100),
            HandleEntry::from_raw(3, Role::from_raw(15), 101),
            HandleEntry::from_raw(4, Role::from_raw(17), 102),
            HandleEntry::from_raw(5, Role::from_raw(0x0fff), 103),
            HandleEntry::from_raw(6, Role::from_raw(0x1000), 1),
            HandleEntry::from_raw(7, Role::from_raw(0x1000), 1),
            HandleEntry::from_raw(8, Role::from_raw(u32::MAX), u32::MAX),
        ];

        let mut handle_bytes = Vec::new();
        for entry in handles {
            handle_bytes.extend_from_slice(&encode_handle_entry(entry));
        }

        // Include an unknown kind with empty payload (followed by next item at
        // offset + 8), handles, unknown kind 0, and kind u32::MAX.
        let empty_off = HEADER_SIZE + 4 * ITEM_SIZE; // 80
        let handles_off = empty_off + 8; // 88
        let tail_off = handles_off + handle_bytes.len();
        let last_off = align_up(tail_off + 3, ALIGNMENT).unwrap();
        let final_total = last_off + 5;
        let mut block = vec![0u8; final_total];
        put_u32(&mut block, 0, FORMAT);
        put_u32(&mut block, 4, u32::try_from(final_total).unwrap());
        put_u32(&mut block, 8, 4);
        put_u32(&mut block, 12, 0);
        // Item 0: kind 55, count 7, offset 80, length 0
        put_u32(&mut block, 16, 55);
        put_u32(&mut block, 20, 7);
        put_u32(&mut block, 24, u32::try_from(empty_off).unwrap());
        put_u32(&mut block, 28, 0);
        // Item 1: handles at 88
        put_u32(&mut block, 32, Kind::HANDLES.to_raw());
        put_u32(&mut block, 36, u32::try_from(handles.len()).unwrap());
        put_u32(&mut block, 40, u32::try_from(handles_off).unwrap());
        put_u32(&mut block, 44, u32::try_from(handle_bytes.len()).unwrap());
        block[handles_off..handles_off + handle_bytes.len()].copy_from_slice(&handle_bytes);
        // Item 2: kind 0 at tail_off
        put_u32(&mut block, 48, 0);
        put_u32(&mut block, 52, 1);
        put_u32(&mut block, 56, u32::try_from(tail_off).unwrap());
        put_u32(&mut block, 60, 3);
        block[tail_off..tail_off + 3].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        // Item 3: kind u32::MAX at align_up(tail_off + 3, 8)
        put_u32(&mut block, 64, u32::MAX);
        put_u32(&mut block, 68, 2);
        put_u32(&mut block, 72, u32::try_from(last_off).unwrap());
        put_u32(&mut block, 76, 5);
        block[last_off..last_off + 5].copy_from_slice(&[1, 2, 3, 4, 5]);

        let parsed = StartRecord::parse(&block).unwrap();
        assert_eq!(parsed.item_count(), 4);
        let items: Vec<Item<'_>> = parsed.items().collect();
        assert_eq!(items[0].kind, Kind::from_raw(55));
        assert_eq!(items[0].bytes, &[]);
        assert_eq!(items[1].kind, Kind::HANDLES);
        assert_eq!(items[2].kind, Kind::from_raw(0));
        assert_eq!(items[2].bytes, &[0xAA, 0xBB, 0xCC]);
        assert_eq!(items[3].kind, Kind::from_raw(u32::MAX));
        assert_eq!(items[3].bytes, &[1, 2, 3, 4, 5]);

        assert_eq!(parsed.handles().collect::<Vec<_>>(), handles);
        assert_eq!(parsed.find_role(Role::from_raw(0)), Some(handles[0]));
        assert_eq!(parsed.find_role(Role::from_raw(0x1000)), Some(handles[5]));
        assert_eq!(parsed.find_role(Role::from_raw(u32::MAX)), Some(handles[7]));

        // Writer also accepts and round-trips unknown roles.
        let writer = StartWriter::new(&handles, &[]);
        let len = writer.encoded_len().unwrap();
        let mut out = vec![0u8; len];
        assert_eq!(writer.write(&mut out), Ok(len));
        let round_trip = StartRecord::parse(&out).unwrap();
        assert_eq!(round_trip.handles().collect::<Vec<_>>(), handles);
    }

    #[test]
    fn thirty_two_items_are_accepted_and_thirty_three_refused() {
        let h_bytes = encode_handle_entry(HandleEntry::control(Handle::new(0, 1)));
        let a_bytes = [1, 0, 0, 0, b'x', 0];
        let payload = [0x5Au8; 4];

        let mut specs: Vec<(u32, u32, &[u8])> = Vec::with_capacity(MAX_ITEMS);
        specs.push((Kind::HANDLES.to_raw(), 1, &h_bytes));
        specs.push((Kind::ARGUMENTS.to_raw(), 1, &a_bytes));
        for kind in 100..130u32 {
            specs.push((kind, 1, &payload));
        }
        assert_eq!(specs.len(), MAX_ITEMS);

        let block_32 = build_raw_record(&specs);
        let parsed = StartRecord::parse(&block_32).unwrap();
        assert_eq!(parsed.item_count(), MAX_ITEMS);
        assert_eq!(parsed.items().len(), MAX_ITEMS);
        assert_eq!(
            parsed.find_role(Role::CONTROL),
            Some(HandleEntry::control(Handle::new(0, 1)))
        );
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), vec![&b"x"[..]]);

        specs.push((130, 1, &payload));
        let block_33 = build_raw_record(&specs);
        assert_eq!(
            StartRecord::parse(&block_33).unwrap_err(),
            StartError::TooManyItems
        );
    }

    #[test]
    fn exact_64_kib_block_is_accepted_and_8_bytes_more_refused() {
        // 1. Handles filling exactly 64 KiB: 16 header + 16 item + 4,094 * 16 = 65,536.
        let max_handles = (MAX_LENGTH - HEADER_SIZE - ITEM_SIZE) / HANDLE_ENTRY_SIZE;
        assert_eq!(max_handles, 4094);
        let entries: Vec<HandleEntry> = (0..max_handles)
            .map(|i| {
                HandleEntry::from_raw(
                    u64::try_from(i + 1).unwrap(),
                    Role::from_raw(USER_ROLE_BASE),
                    u32::try_from(i).unwrap(),
                )
            })
            .collect();
        let writer = StartWriter::new(&entries, &[]);
        assert_eq!(writer.encoded_len(), Ok(MAX_LENGTH));
        let mut buf = vec![0xAAu8; MAX_LENGTH];
        assert_eq!(writer.write(&mut buf), Ok(MAX_LENGTH));
        let parsed = StartRecord::parse(&buf).unwrap();
        assert_eq!(parsed.as_bytes().len(), MAX_LENGTH);
        assert_eq!(parsed.handle_count(), max_handles);
        assert_eq!(parsed.handles().last(), entries.last().copied());

        // 2. Arguments filling exactly 64 KiB: 16 header + 16 item + 4 len + 65,499 data + 1 NUL.
        let max_arg_bytes = MAX_LENGTH - HEADER_SIZE - ITEM_SIZE - 5;
        let big_arg = vec![b'a'; max_arg_bytes];
        let big_args = [big_arg.as_slice()];
        let writer = StartWriter::new(&[], &big_args);
        assert_eq!(writer.encoded_len(), Ok(MAX_LENGTH));
        let mut arg_buf = vec![0xBBu8; MAX_LENGTH];
        assert_eq!(writer.write(&mut arg_buf), Ok(MAX_LENGTH));
        let parsed = StartRecord::parse(&arg_buf).unwrap();
        assert_eq!(parsed.as_bytes().len(), MAX_LENGTH);
        assert_eq!(parsed.arguments().next(), Some(big_arg.as_slice()));

        // 3. Many empty arguments: 13,100 fit (65,532 bytes), 13,101 exceed 64 KiB.
        let many_args: Vec<&[u8]> = vec![b""; 13_100];
        let many_writer = StartWriter::new(&[], &many_args);
        assert_eq!(many_writer.encoded_len(), Ok(32 + 13_100 * 5));
        let mut many_buf = vec![0u8; 32 + 13_100 * 5];
        assert_eq!(many_writer.write(&mut many_buf), Ok(many_buf.len()));
        let parsed = StartRecord::parse(&many_buf).unwrap();
        assert_eq!(parsed.argument_count(), 13_100);
        assert_eq!(parsed.arguments().count(), 13_100);

        let too_many_args: Vec<&[u8]> = vec![b""; 13_101];
        assert_eq!(
            StartWriter::new(&[], &too_many_args).encoded_len(),
            Err(StartError::LengthTooLarge)
        );

        // 4. 8 bytes more than 64 KiB (65,544 bytes): refused by both writer and parser.
        let over_arg = vec![b'a'; max_arg_bytes + 8];
        let over_args = [over_arg.as_slice()];
        let over_writer = StartWriter::new(&[], &over_args);
        assert_eq!(over_writer.encoded_len(), Err(StartError::LengthTooLarge));
        let mut over_buf = vec![0u8; MAX_LENGTH + 8];
        assert_eq!(
            over_writer.write(&mut over_buf),
            Err(StartError::LengthTooLarge)
        );
        assert!(StartRecord::parse(&over_buf).is_err());

        let over_raw = build_raw_record(&[(99, 1, &vec![0u8; MAX_LENGTH - 32 + 8])]);
        assert_eq!(over_raw.len(), MAX_LENGTH + 8);
        assert_eq!(
            StartRecord::parse(&over_raw).unwrap_err(),
            StartError::LengthTooLarge
        );
    }

    #[test]
    fn offsets_and_lengths_near_u32_max_do_not_overflow() {
        let valid_handle = encode_handle_entry(HandleEntry::control(Handle::new(0, 1)));
        let base = build_raw_record(&[(Kind::HANDLES.to_raw(), 1, &valid_handle)]);

        // offset + length wrapping u32 to 0..=48, on both a known kind and an
        // unknown kind (whose payload is not sliced during validation).
        let unknown_base = build_raw_record(&[(99, 1, &[0u8; 16])]);
        for template in [&base, &unknown_base] {
            for (offset, length) in [
                (u32::MAX - 7, 8u32),
                (u32::MAX - 7, 16),
                (u32::MAX - 7, 0),
                (32, u32::MAX),
                (32, u32::MAX - 31),
            ] {
                let mut b = template.clone();
                put_u32(&mut b, HEADER_SIZE + 8, offset);
                put_u32(&mut b, HEADER_SIZE + 12, length);
                assert_eq!(
                    StartRecord::parse(&b).unwrap_err(),
                    StartError::ItemOutOfBounds,
                    "offset={offset:#x} length={length:#x}"
                );
            }
        }

        // Handles count * 16 wrapping u32 to 16 (0x1000_0001 * 16 == 16 mod 2^32).
        for bad_count in [0x1000_0001u32, u32::MAX] {
            let mut b = base.clone();
            put_u32(&mut b, HEADER_SIZE + 4, bad_count);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch,
                "count={bad_count:#x}"
            );
        }

        // Arguments count = u32::MAX and string length near u32::MAX.
        let arg_base = build_raw_record(&[(Kind::ARGUMENTS.to_raw(), 1, &[0, 0, 0, 0, 0])]);
        let mut b = arg_base.clone();
        put_u32(&mut b, HEADER_SIZE + 4, u32::MAX);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        for bad_str_len in [u32::MAX, u32::MAX - 1, u32::MAX - 4, u32::MAX - 5] {
            let mut b = arg_base.clone();
            put_u32(&mut b, 32, bad_str_len);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch,
                "str_len={bad_str_len:#x}"
            );
        }
    }

    #[test]
    fn writer_refuses_invalid_inputs_and_leaves_no_valid_record_behind() {
        // Prepare a buffer that already contains a valid start record.
        let good_handles = [HandleEntry::control(Handle::new(0, 1))];
        let good_writer = StartWriter::new(&good_handles, &[b"ok"]);
        let good_len = good_writer.encoded_len().unwrap();

        let make_valid_buf = || {
            let mut buf = vec![0u8; good_len + 64];
            assert_eq!(good_writer.write(&mut buf), Ok(good_len));
            assert!(StartRecord::parse(&buf).is_ok());
            buf
        };

        // 1. Buffer too small (including 0, 1, 3, 15, and good_len - 1).
        for short in [0, 1, 3, 15, good_len - 1] {
            let mut buf = make_valid_buf();
            assert_eq!(
                good_writer.write(&mut buf[..short]),
                Err(StartError::BufferTooSmall)
            );
            assert!(
                StartRecord::parse(&buf[..short]).is_err(),
                "slice passed to failed write parsed as valid for short={short}"
            );
            if short > 0 {
                assert!(
                    StartRecord::parse(&buf).is_err(),
                    "stale valid record survived short={short}"
                );
            }
        }

        // 2. Invalid handle entries refused by both encoded_len and write.
        let bad_cases: &[(&[HandleEntry], StartError)] = &[
            (
                &[HandleEntry::from_raw(0, Role::CONTROL, 0)],
                StartError::ZeroHandle,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::CONTROL, 1)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::DIRECTORY, 2)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::DOMAIN, 3)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::grant(Handle::new(0, 1), 4)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[
                    HandleEntry::control(Handle::new(0, 1)),
                    HandleEntry::control(Handle::new(1, 1)),
                ],
                StartError::DuplicateRole,
            ),
            (
                &[
                    HandleEntry::grant(Handle::new(0, 1), 2),
                    HandleEntry::grant(Handle::new(1, 1), 2),
                ],
                StartError::DuplicateRole,
            ),
        ];

        for &(bad_handles, expected) in bad_cases {
            let writer = StartWriter::new(bad_handles, &[]);
            assert_eq!(writer.encoded_len(), Err(expected));
            let mut buf = make_valid_buf();
            assert_eq!(writer.write(&mut buf), Err(expected));
            assert!(StartRecord::parse(&buf).is_err());
        }

        // 3. write_spawn refuses > 4 grants, zero grant, oversize args, and small buffer.
        let five = [Handle::new(0, 1); MAX_GRANTS + 1];
        assert_eq!(spawn_len(&five, b""), Err(StartError::InvalidRoleArgument));
        let mut buf = make_valid_buf();
        assert_eq!(
            write_spawn(&five, b"", &mut buf),
            Err(StartError::InvalidRoleArgument)
        );
        assert!(StartRecord::parse(&buf).is_err());

        let zero_grant = [Handle::from_raw(0)];
        assert_eq!(spawn_len(&zero_grant, b""), Err(StartError::ZeroHandle));
        let mut buf = make_valid_buf();
        assert_eq!(
            write_spawn(&zero_grant, b"", &mut buf),
            Err(StartError::ZeroHandle)
        );
        assert!(StartRecord::parse(&buf).is_err());

        let mut buf = make_valid_buf();
        assert_eq!(
            write_spawn(&[Handle::new(0, 1)], b"abc", &mut buf[..10]),
            Err(StartError::BufferTooSmall)
        );
        assert!(StartRecord::parse(&buf).is_err());
    }

    #[test]
    fn header_parse_validates_prefix_before_slicing_full_record() {
        let handles = [HandleEntry::control(Handle::new(0, 1))];
        let writer = StartWriter::new(&handles, &[b"hello"]);
        let len = writer.encoded_len().unwrap();
        let mut buf = vec![0u8; len];
        assert_eq!(writer.write(&mut buf), Ok(len));

        // Runtime reads only the 16-byte header first, then slices header.length bytes.
        let header = Header::parse(&buf[..HEADER_SIZE]).unwrap();
        assert_eq!(header.format, FORMAT);
        assert_eq!(header.length, u32::try_from(len).unwrap());
        assert_eq!(header.item_count, 2);

        let record = StartRecord::parse(&buf[..usize::try_from(header.length).unwrap()]).unwrap();
        assert_eq!(record.arguments().collect::<Vec<_>>(), vec![&b"hello"[..]]);

        // Header::parse rejects short slices and every broken header rule.
        assert_eq!(
            Header::parse(&buf[..HEADER_SIZE - 1]).unwrap_err(),
            StartError::Truncated
        );
        let mut bad_fmt = [0u8; HEADER_SIZE];
        bad_fmt.copy_from_slice(&buf[..HEADER_SIZE]);
        put_u32(&mut bad_fmt, 0, 0);
        assert_eq!(
            Header::parse(&bad_fmt).unwrap_err(),
            StartError::UnsupportedFormat
        );

        // zero_gap zeroes every byte between items on a dirty buffer.
        let mut dirty = [0xFFu8; 16];
        zero_gap(&mut dirty, 5, 8);
        assert_eq!(&dirty[..5], &[0xFF; 5]);
        assert_eq!(&dirty[5..8], &[0, 0, 0]);
        assert_eq!(&dirty[8..], &[0xFF; 8]);
    }

    #[test]
    fn error_variants_implement_display_and_error() {
        let all = [
            StartError::Truncated,
            StartError::UnsupportedFormat,
            StartError::ReservedFieldNonZero,
            StartError::LengthTooLarge,
            StartError::TooManyItems,
            StartError::LengthTooShort,
            StartError::ZeroCount,
            StartError::DuplicateKind,
            StartError::OffsetUnaligned,
            StartError::ItemBeforeTableEnd,
            StartError::ItemsNotOrdered,
            StartError::ItemsOverlap,
            StartError::ItemOutOfBounds,
            StartError::LengthMismatch,
            StartError::ZeroHandle,
            StartError::InvalidRoleArgument,
            StartError::DuplicateRole,
            StartError::UnterminatedArgument,
            StartError::BufferTooSmall,
        ];

        for (i, err) in all.iter().enumerate() {
            let as_error: &dyn core::error::Error = err;
            let text = as_error.to_string();
            assert!(!text.is_empty());
            for other in &all[i + 1..] {
                assert_ne!(text, other.to_string());
            }
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            // SplitMix64 with fixed seed for deterministic tests.
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn range(&mut self, bound: usize) -> usize {
            if bound == 0 {
                return 0;
            }
            usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
        }
    }

    #[test]
    fn parser_never_panics_on_deterministic_mutated_inputs() {
        let handles = sample_handles();
        let writer = StartWriter::new(&handles, &[b"alpha", b"b\0c", b""]);
        let mut seed_a = vec![0u8; writer.encoded_len().unwrap()];
        writer.write(&mut seed_a).unwrap();

        let seed_b = build_raw_record(&[
            (Kind::ARGUMENTS.to_raw(), 1, &[0, 0, 0, 0, 0]),
            (55, 2, &[1, 2, 3]),
            (Kind::HANDLES.to_raw(), 1, &encode_handle_entry(handles[0])),
        ]);
        let seed_c = vec![1, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let seeds: [&[u8]; 3] = [&seed_a, &seed_b, &seed_c];
        let edge_words = [
            0u32,
            1,
            2,
            3,
            4,
            7,
            8,
            15,
            16,
            32,
            33,
            48,
            64,
            MAX_LENGTH_U32,
            MAX_LENGTH_U32 + 8,
            0x1000_0001,
            u32::MAX - 7,
            u32::MAX,
        ];

        let mut rng = Rng(0x57A2_710C_4101_A001);
        let mut buf = Vec::with_capacity(512);

        for round in 0..20_000 {
            buf.clear();
            if round % 5 == 0 {
                let len = rng.range(256);
                buf.resize(len, 0);
                for byte in &mut buf {
                    *byte = (rng.next_u64() & 0xff) as u8;
                }
            } else {
                let base = seeds[rng.range(seeds.len())];
                buf.extend_from_slice(base);
                let mutations = 1 + rng.range(6);
                for _ in 0..mutations {
                    match rng.range(5) {
                        0 if !buf.is_empty() => {
                            let at = rng.range(buf.len());
                            buf[at] ^= 1u8 << rng.range(8);
                        }
                        1 if !buf.is_empty() => {
                            let at = rng.range(buf.len());
                            buf[at] = (rng.next_u64() & 0xff) as u8;
                        }
                        2 if buf.len() >= 4 => {
                            let at = rng.range(buf.len() - 3);
                            let word = edge_words[rng.range(edge_words.len())];
                            put_u32(&mut buf, at, word);
                        }
                        3 => {
                            let new_len = rng.range(buf.len() + 1);
                            buf.truncate(new_len);
                        }
                        _ => {
                            let extra = rng.range(24);
                            for _ in 0..extra {
                                buf.push((rng.next_u64() & 0xff) as u8);
                            }
                        }
                    }
                }
            }

            if let Ok(record) = StartRecord::parse(&buf) {
                assert!(record.as_bytes().len() <= buf.len());
                assert!(record.as_bytes().len() <= MAX_LENGTH);
                assert!(record.item_count() <= MAX_ITEMS);
                assert_eq!(record.items().count(), record.item_count());
                assert_eq!(record.handles().count(), record.handle_count());
                assert_eq!(record.arguments().count(), record.argument_count());
                let _ = record.find_role(Role::CONTROL);
                let _ = record.find_grant(0);
            }
        }
    }
}
