//! Start record passed to a newly started user program (ADR 0063).
//!
//! A start record is one little-endian block of bytes placed at a multiple of
//! [`ALIGNMENT`] (8) bytes in memory. It holds a 16-byte header, up to
//! [`MAX_ITEMS`] (32) 16-byte item directory entries, and the item payloads,
//! with total length up to [`MAX_LENGTH`] (64 KiB) ending at the end of the
//! last item (or [`HEADER_SIZE`] when there are no items).
//!
//! Every multi-byte field is read from bytes, so the parser requires no
//! alignment on its input slice; a runtime that receives an address checks its
//! alignment itself before reading. [`StartRecord::parse`] checks every rule of
//! the record before returning a value.
//!
//! # Cost
//!
//! A record has at most [`MAX_ITEMS`] (32) items and at most [`MAX_LENGTH`]
//! (64 KiB) bytes, and every operation uses bounded stack space and no heap
//! allocation. Checking duplicate item kinds takes at most 496 comparisons
//! across the 32 directory slots. One item can still hold many entries: up to
//! 4,094 handle entries (16 bytes each) or 13,100 empty argument strings (5
//! bytes each). Parsing validates every handle entry and every argument header
//! once in linear time in the entry count; [`StartRecord::find`] scans the
//! handles item linearly.

use core::fmt;
use core::mem;
use core::slice;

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

/// Per-argument framing: 4-byte little-endian length plus 1 trailing zero byte.
const ARGUMENT_OVERHEAD: usize = size_of::<u32>() + 1;
const _: () = {
    assert!(HEADER_SIZE.is_multiple_of(ALIGNMENT));
    assert!(ITEM_SIZE.is_multiple_of(ALIGNMENT));
    assert!(HANDLE_ENTRY_SIZE.is_multiple_of(ALIGNMENT));
    assert!(HEADER_SIZE + MAX_ITEMS * ITEM_SIZE <= MAX_LENGTH);
};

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
    /// The declared block length does not match the end of the last item (or
    /// [`HEADER_SIZE`] when there are no items).
    LengthNotExact,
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
            Self::LengthNotExact => "start record length does not match the end of its last item",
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

/// Checks the first [`HEADER_SIZE`] bytes of a record and returns the length of
/// the whole block.
///
/// A new program receives only the start address in a register, so its runtime
/// checks that the address is a multiple of [`ALIGNMENT`] (8), reads the first
/// [`HEADER_SIZE`] bytes, calls this function to learn the block length, and
/// then forms the slice for [`StartRecord::parse`]. This function reads from
/// bytes and cannot check the address itself.
///
/// # Errors
///
/// Returns the [`StartError`] of the first broken rule of the header.
pub fn block_length(header: &[u8; HEADER_SIZE]) -> Result<usize, StartError> {
    Ok(parse_header(header)?.0)
}

/// Length of the block and number of items.
fn parse_header(header: &[u8; HEADER_SIZE]) -> Result<(usize, usize), StartError> {
    let mut reader = Reader::new(header);
    let [format, length, items, reserved] = [(); 4].map(|()| reader.word());

    if format != FORMAT {
        return Err(StartError::UnsupportedFormat);
    }
    if reserved != 0 {
        return Err(StartError::ReservedFieldNonZero);
    }
    let items = usize::try_from(items).map_err(|_| StartError::TooManyItems)?;
    if items > MAX_ITEMS {
        return Err(StartError::TooManyItems);
    }
    let length = usize::try_from(length).map_err(|_| StartError::LengthTooLarge)?;
    if length > MAX_LENGTH {
        return Err(StartError::LengthTooLarge);
    }
    if length < HEADER_SIZE + items * ITEM_SIZE {
        return Err(StartError::LengthTooShort);
    }
    if items == 0 && length > HEADER_SIZE {
        return Err(StartError::LengthNotExact);
    }

    Ok((length, items))
}

/// A validated start record borrowed from its byte block.
#[derive(Clone, Copy, Debug)]
pub struct StartRecord<'a> {
    table: &'a [[u8; ITEM_SIZE]],
    handles: &'a [[u8; HANDLE_ENTRY_SIZE]],
    arguments: &'a [u8],
}

impl<'a> StartRecord<'a> {
    /// Checks the record at the start of `bytes`. Bytes behind the length in
    /// the header are ignored. Reads every field from bytes, so `bytes`
    /// requires no alignment.
    ///
    /// # Errors
    ///
    /// Returns the [`StartError`] of the first broken rule.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, StartError> {
        let header = bytes.first_chunk().ok_or(StartError::Truncated)?;
        let (length, items) = parse_header(header)?;
        let block = bytes.get(..length).ok_or(StartError::Truncated)?;
        let table_end = HEADER_SIZE + items * ITEM_SIZE;
        let (table, remainder) = block
            .get(HEADER_SIZE..table_end)
            .ok_or(StartError::Truncated)?
            .as_chunks();
        if !remainder.is_empty() {
            return Err(StartError::Truncated);
        }

        let mut record = Self {
            table,
            handles: &[],
            arguments: &[],
        };
        let mut previous = None;
        let mut end = table_end;

        for (index, item) in table.iter().enumerate() {
            let mut reader = Reader::new(item);
            let kind = Kind(reader.word());
            let count = usize::try_from(reader.word()).map_err(|_| StartError::LengthMismatch)?;
            let offset = usize::try_from(reader.word()).map_err(|_| StartError::ItemOutOfBounds)?;
            let size = usize::try_from(reader.word()).map_err(|_| StartError::ItemOutOfBounds)?;

            if count == 0 {
                return Err(StartError::ZeroCount);
            }
            if record.kinds().take(index).any(|earlier| earlier == kind) {
                return Err(StartError::DuplicateKind);
            }
            if !offset.is_multiple_of(ALIGNMENT) {
                return Err(StartError::OffsetUnaligned);
            }
            if offset < table_end {
                return Err(StartError::ItemBeforeTableEnd);
            }
            if previous.is_some_and(|previous| offset <= previous) {
                return Err(StartError::ItemsNotOrdered);
            }
            if offset < end {
                return Err(StartError::ItemsOverlap);
            }
            let item_end = offset
                .checked_add(size)
                .ok_or(StartError::ItemOutOfBounds)?;
            let payload = block
                .get(offset..item_end)
                .ok_or(StartError::ItemOutOfBounds)?;

            match kind {
                Kind::HANDLES => record.handles = check_handles(payload, count)?,
                Kind::ARGUMENTS => record.arguments = check_arguments(payload, count)?,
                _ => {}
            }
            previous = Some(offset);
            end = item_end;
        }

        if end != length {
            return Err(StartError::LengthNotExact);
        }

        Ok(record)
    }

    /// The kinds of all items in order, including unknown ones.
    pub fn kinds(&self) -> impl ExactSizeIterator<Item = Kind> + use<'a> {
        self.table.iter().map(|item| Kind(Reader::new(item).word()))
    }

    /// All handles in order, including those with unknown roles.
    pub fn handles(&self) -> impl ExactSizeIterator<Item = HandleEntry> + use<'a> {
        self.handles.iter().map(decode_handle_entry)
    }

    /// The first handle with `role` and `argument`. Linear in the handle count.
    pub fn find(&self, role: Role, argument: u32) -> Option<HandleEntry> {
        self.handles()
            .find(|entry| entry.role == role && entry.argument == argument)
    }

    /// All arguments in order, without the zero byte behind each.
    pub fn arguments(&self) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        let mut rest = self.arguments;
        core::iter::from_fn(move || {
            let (argument, behind) = split_argument(rest).ok()?;
            rest = behind;
            Some(argument)
        })
    }
}

/// Checks the role and argument pairs before any handles have been assigned.
///
/// # Errors
///
/// `InvalidRoleArgument` for an out-of-range argument of a known role or
/// `DuplicateRole` for a repeated singleton role or grant place.
pub fn check_roles(roles: impl IntoIterator<Item = (Role, u32)>) -> Result<(), StartError> {
    let mut seen = SeenRoles::default();
    for (role, argument) in roles {
        seen.add(role, argument)?;
    }
    Ok(())
}

/// Exact encoded length of a start record with `handles` handle entries and
/// `arguments`.
///
/// # Errors
///
/// Returns [`StartError::LengthTooLarge`] if the record exceeds [`MAX_LENGTH`].
pub fn encoded_len(handles: usize, arguments: &[&[u8]]) -> Result<usize, StartError> {
    let table = [handles, arguments.len()].map(|count| usize::from(count > 0) * ITEM_SIZE);
    let handles_bytes = handles.checked_mul(HANDLE_ENTRY_SIZE);
    let arguments = arguments
        .iter()
        .map(|argument| argument.len().checked_add(ARGUMENT_OVERHEAD));

    // Stops at the limit, however many arguments follow.
    table
        .map(Some)
        .into_iter()
        .chain([handles_bytes])
        .chain(arguments)
        .try_fold(HEADER_SIZE, |sum, part| {
            sum.checked_add(part?)
                .filter(|&length| length <= MAX_LENGTH)
        })
        .ok_or(StartError::LengthTooLarge)
}

/// Writes a start record into the front of `out` and returns its length.
///
/// Empty `handles` or empty `arguments` omit that item. To encode one empty
/// argument, pass `&[b""]`. After any error, the first [`HEADER_SIZE`] bytes
/// of `out` (or all of `out` if shorter) are zeroed so no half-valid or stale
/// record remains.
///
/// # Errors
///
/// Returns [`StartError::BufferTooSmall`] if `out` is too short, or the
/// [`StartError`] of the rule the inputs break.
pub fn write(
    handles: &[HandleEntry],
    arguments: &[&[u8]],
    out: &mut [u8],
) -> Result<usize, StartError> {
    let handles = handles.iter().copied().map(|entry| {
        if entry.handle == 0 {
            return Err(StartError::ZeroHandle);
        }
        Ok(entry)
    });
    let (length, _) = write_block(handles, arguments, out)?;

    Ok(length)
}

/// Encodes a record before its handles are assigned. The returned slots
/// accept one little-endian handle value each, in the order of `roles`.
/// The record can be read after all slots contain nonzero values. After any
/// error, `out` is cleared as [`write`] does.
///
/// # Errors
///
/// Returns the same size and role errors as [`write`], or
/// [`StartError::LengthMismatch`] if `roles` does not yield the number of
/// entries it announces.
pub fn prepare<'a>(
    roles: impl ExactSizeIterator<Item = (Role, u32)>,
    arguments: &[&[u8]],
    out: &'a mut [u8],
) -> Result<HandleValues<'a>, StartError> {
    let entries = roles.map(|(role, argument)| Ok(HandleEntry::from_raw(0, role, argument)));
    let (_, handles) = write_block(entries, arguments, out)?;
    Ok(HandleValues(handles.iter_mut()))
}

/// Handle values to fill in a record created by [`prepare`].
pub struct HandleValues<'a>(slice::IterMut<'a, [u8; HANDLE_ENTRY_SIZE]>);

impl<'a> Iterator for HandleValues<'a> {
    type Item = &'a mut [u8; 8];

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()?.first_chunk_mut()
    }
}

/// Clears the header first and writes it last, so no error leaves a record
/// that can be read.
fn write_block<'a>(
    mut handles: impl ExactSizeIterator<Item = Result<HandleEntry, StartError>>,
    arguments: &[&[u8]],
    out: &'a mut [u8],
) -> Result<(usize, &'a mut [[u8; HANDLE_ENTRY_SIZE]]), StartError> {
    out.iter_mut().take(HEADER_SIZE).for_each(|byte| *byte = 0);

    let count = handles.len();
    let length = encoded_len(count, arguments)?;
    let items = usize::from(count != 0) + usize::from(!arguments.is_empty());
    let handles_at = HEADER_SIZE + items * ITEM_SIZE;
    // Header, item list, and handle entries are all multiples of ALIGNMENT, so
    // the arguments item starts immediately after handles with no gap bytes.
    let handles_size = count
        .checked_mul(HANDLE_ENTRY_SIZE)
        .ok_or(StartError::LengthTooLarge)?;
    let arguments_at = handles_at
        .checked_add(handles_size)
        .ok_or(StartError::LengthTooLarge)?;
    let (mut header, mut rest) = out
        .get_mut(..length)
        .and_then(|block| block.split_at_mut_checked(HEADER_SIZE))
        .ok_or(StartError::BufferTooSmall)?;

    if count != 0 {
        put_words(
            &mut rest,
            [
                Kind::HANDLES.to_raw(),
                to_word(count)?,
                to_word(handles_at)?,
                to_word(handles_size)?,
            ],
        )?;
    }
    if !arguments.is_empty() {
        let size = length
            .checked_sub(arguments_at)
            .ok_or(StartError::LengthNotExact)?;
        put_words(
            &mut rest,
            [
                Kind::ARGUMENTS.to_raw(),
                to_word(arguments.len())?,
                to_word(arguments_at)?,
                to_word(size)?,
            ],
        )?;
    }

    let (payload, mut rest) = rest
        .split_at_mut_checked(handles_size)
        .ok_or(StartError::BufferTooSmall)?;
    let (slots, _) = payload.as_chunks_mut::<HANDLE_ENTRY_SIZE>();
    let mut seen = SeenRoles::default();
    for slot in slots.iter_mut() {
        let entry = handles.next().ok_or(StartError::LengthMismatch)??;
        seen.add(entry.role, entry.argument)?;
        *slot = encode_handle_entry(entry);
    }
    if handles.next().is_some() {
        return Err(StartError::LengthMismatch);
    }
    for argument in arguments {
        put(&mut rest, &to_word(argument.len())?.to_le_bytes())?;
        put(&mut rest, argument)?;
        put(&mut rest, &[0])?;
    }
    if !rest.is_empty() {
        return Err(StartError::LengthNotExact);
    }
    put_words(&mut header, [FORMAT, to_word(length)?, to_word(items)?, 0])?;

    Ok((length, slots))
}

fn put_words(rest: &mut &mut [u8], words: [u32; 4]) -> Result<(), StartError> {
    for word in words {
        put(rest, &word.to_le_bytes())?;
    }

    Ok(())
}

/// Writes `bytes` into the front of `rest` and advances it, failing instead of
/// silently skipping a write.
fn put(rest: &mut &mut [u8], bytes: &[u8]) -> Result<(), StartError> {
    let (slot, behind) = mem::take(rest)
        .split_at_mut_checked(bytes.len())
        .ok_or(StartError::BufferTooSmall)?;
    slot.copy_from_slice(bytes);
    *rest = behind;

    Ok(())
}

fn to_word(value: usize) -> Result<u32, StartError> {
    u32::try_from(value).map_err(|_| StartError::LengthTooLarge)
}

/// The known roles that a record has given already, each of which it has once.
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

    seen.add(entry.role, entry.argument)
}

impl SeenRoles {
    fn add(&mut self, role: Role, argument: u32) -> Result<(), StartError> {
        let place = usize::try_from(argument).map_err(|_| StartError::InvalidRoleArgument)?;
        // The valid arguments of the role are the indexes of these.
        let places = match role {
            Role::CONTROL => slice::from_mut(&mut self.control),
            Role::DIRECTORY => slice::from_mut(&mut self.directory),
            Role::DOMAIN => slice::from_mut(&mut self.domain),
            Role::GRANT => &mut self.grants[..],
            _ => return Ok(()),
        };
        let seen = places
            .get_mut(place)
            .ok_or(StartError::InvalidRoleArgument)?;
        if mem::replace(seen, true) {
            return Err(StartError::DuplicateRole);
        }

        Ok(())
    }
}

fn check_handles(payload: &[u8], count: usize) -> Result<&[[u8; HANDLE_ENTRY_SIZE]], StartError> {
    let (entries, rest) = payload.as_chunks();
    if entries.len() != count || !rest.is_empty() {
        return Err(StartError::LengthMismatch);
    }

    let mut seen = SeenRoles::default();
    for entry in entries {
        validate_handle_entry(decode_handle_entry(entry), &mut seen)?;
    }

    Ok(entries)
}

/// Each argument takes at least `ARGUMENT_OVERHEAD` (5) bytes, so the payload
/// bounds the loop even when `count` is near `u32::MAX`.
fn check_arguments(payload: &[u8], count: usize) -> Result<&[u8], StartError> {
    let mut rest = payload;
    for _ in 0..count {
        (_, rest) = split_argument(rest)?;
    }
    if !rest.is_empty() {
        return Err(StartError::LengthMismatch);
    }

    Ok(payload)
}

/// Splits the first argument string and returns it with the bytes behind its
/// trailing zero byte.
fn split_argument(bytes: &[u8]) -> Result<(&[u8], &[u8]), StartError> {
    let (length, rest) = bytes
        .split_first_chunk()
        .ok_or(StartError::LengthMismatch)?;
    let length =
        usize::try_from(u32::from_le_bytes(*length)).map_err(|_| StartError::LengthMismatch)?;
    let (argument, rest) = rest
        .split_at_checked(length)
        .ok_or(StartError::LengthMismatch)?;

    match rest.split_first() {
        Some((0, behind)) => Ok((argument, behind)),
        Some(_) => Err(StartError::UnterminatedArgument),
        None => Err(StartError::LengthMismatch),
    }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::process::MAX_ARGS;

    use super::*;

    fn put_u32(buf: &mut [u8], at: usize, value: u32) {
        buf[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u64(buf: &mut [u8], at: usize, value: u64) {
        buf[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn raw_record(items: &[(u32, u32, &[u8])]) -> Vec<u8> {
        let mut cursor = HEADER_SIZE + items.len() * ITEM_SIZE;
        let mut offsets = Vec::with_capacity(items.len());
        for (i, &(_, _, payload)) in items.iter().enumerate() {
            let mut offset = cursor.next_multiple_of(ALIGNMENT);
            if i > 0 && offset <= offsets[i - 1] {
                offset = offsets[i - 1] + ALIGNMENT;
            }
            offsets.push(offset);
            cursor = offset + payload.len();
        }

        let mut buf = vec![0u8; cursor];
        put_u32(&mut buf, 0, FORMAT);
        put_u32(&mut buf, 4, u32::try_from(cursor).unwrap());
        put_u32(&mut buf, 8, u32::try_from(items.len()).unwrap());
        put_u32(&mut buf, 12, 0);

        for (i, (&(kind, count, payload), &offset)) in items.iter().zip(&offsets).enumerate() {
            let dir = HEADER_SIZE + i * ITEM_SIZE;
            put_u32(&mut buf, dir, kind);
            put_u32(&mut buf, dir + 4, count);
            put_u32(&mut buf, dir + 8, u32::try_from(offset).unwrap());
            put_u32(&mut buf, dir + 12, u32::try_from(payload.len()).unwrap());
            buf[offset..offset + payload.len()].copy_from_slice(payload);
        }

        buf
    }

    fn pack_handles(entries: &[HandleEntry]) -> Vec<u8> {
        entries
            .iter()
            .flat_map(|&e| encode_handle_entry(e))
            .collect()
    }

    fn pack_args(args: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for arg in args {
            out.extend_from_slice(&u32::try_from(arg.len()).unwrap().to_le_bytes());
            out.extend_from_slice(arg);
            out.push(0);
        }
        out
    }

    /// Independent reference oracle for `StartRecord::parse`.
    fn oracle_accepts(bytes: &[u8]) -> bool {
        if bytes.len() < 16 {
            return false;
        }
        let u32_at = |s: &[u8], at: usize| u32::from_le_bytes(s[at..at + 4].try_into().unwrap());
        let u64_at = |s: &[u8], at: usize| u64::from_le_bytes(s[at..at + 8].try_into().unwrap());

        let format = u32_at(bytes, 0);
        let length = usize::try_from(u32_at(bytes, 4)).unwrap();
        let items = usize::try_from(u32_at(bytes, 8)).unwrap();
        let reserved = u32_at(bytes, 12);
        if format != 1 || reserved != 0 || items > 32 || length > 65_536 {
            return false;
        }
        let table_end = 16 + items * 16;
        if length < table_end || bytes.len() < length {
            return false;
        }

        let block = &bytes[..length];
        let mut kinds = BTreeSet::new();
        let mut prev_offset: Option<usize> = None;
        let mut prev_end = table_end;

        for i in 0..items {
            let dir = 16 + i * 16;
            let kind = u32_at(block, dir);
            let count = usize::try_from(u32_at(block, dir + 4)).unwrap();
            let offset = usize::try_from(u32_at(block, dir + 8)).unwrap();
            let size = usize::try_from(u32_at(block, dir + 12)).unwrap();

            if count == 0 || !kinds.insert(kind) || !offset.is_multiple_of(8) || offset < table_end
            {
                return false;
            }
            if prev_offset.is_some_and(|p| offset <= p) || offset < prev_end {
                return false;
            }
            let Some(end) = offset.checked_add(size) else {
                return false;
            };
            if end > length {
                return false;
            }

            let payload = &block[offset..end];
            if kind == 1 {
                if count.checked_mul(16) != Some(size) {
                    return false;
                }
                let mut seen_roles = BTreeSet::new();
                for chunk in payload.as_chunks::<16>().0 {
                    let handle = u64_at(chunk, 0);
                    let role = u32_at(chunk, 8);
                    let arg = u32_at(chunk, 12);
                    if handle == 0 {
                        return false;
                    }
                    if matches!(role, 1..=3) {
                        if arg != 0 || !seen_roles.insert((role, 0)) {
                            return false;
                        }
                    } else if role == 16 && (arg >= 4 || !seen_roles.insert((16, arg))) {
                        return false;
                    }
                }
            } else if kind == 2 {
                let mut pos = 0usize;
                for _ in 0..count {
                    if pos + 4 > payload.len() {
                        return false;
                    }
                    let slen = usize::try_from(u32_at(payload, pos)).unwrap();
                    pos += 4;
                    let Some(nul) = pos.checked_add(slen) else {
                        return false;
                    };
                    if nul >= payload.len() || payload[nul] != 0 {
                        return false;
                    }
                    pos = nul + 1;
                }
                if pos != payload.len() {
                    return false;
                }
            }

            prev_offset = Some(offset);
            prev_end = end;
        }

        prev_end == length
    }

    #[test]
    fn constants_and_names_are_fixed() {
        assert_eq!(
            (
                ALIGNMENT,
                FORMAT,
                HEADER_SIZE,
                ITEM_SIZE,
                HANDLE_ENTRY_SIZE,
                MAX_LENGTH,
                MAX_ITEMS,
                USER_ROLE_BASE
            ),
            (8, 1, 16, 16, 16, 65_536, 32, 0x1000)
        );
        assert_eq!((Kind::HANDLES.to_raw(), Kind::ARGUMENTS.to_raw()), (1, 2));
        assert_eq!(
            (
                Role::CONTROL.to_raw(),
                Role::DIRECTORY.to_raw(),
                Role::DOMAIN.to_raw(),
                Role::GRANT.to_raw()
            ),
            (1, 2, 3, 16)
        );
    }

    #[test]
    fn layout_matches_hand_written_fixture_byte_by_byte() {
        let fixture: [u8; 109] = [
            // Header: format=1, length=109, items=2, reserved=0
            1, 0, 0, 0, 109, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            // Item 0: handles, count=3, offset=48, length=48
            1, 0, 0, 0, 3, 0, 0, 0, 48, 0, 0, 0, 48, 0, 0, 0,
            // Item 1: arguments, count=2, offset=96, length=13
            2, 0, 0, 0, 2, 0, 0, 0, 96, 0, 0, 0, 13, 0, 0, 0,
            // Handle 0: handle=0x0001_0000, role=1 (control), arg=0
            0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
            // Handle 1: handle=0x0002_0005, role=16 (grant), arg=2
            5, 0, 2, 0, 0, 0, 0, 0, 16, 0, 0, 0, 2, 0, 0, 0,
            // Handle 2: handle=0x0000_0001_0003_0007, role=0x1000, arg=0x1122_3344
            7, 0, 3, 0, 1, 0, 0, 0, 0, 0x10, 0, 0, 0x44, 0x33, 0x22, 0x11,
            // Argument 0: len=3, "a\0b", NUL; Argument 1: len=0, "", NUL
            3, 0, 0, 0, b'a', 0, b'b', 0, 0, 0, 0, 0, 0,
        ];

        assert_eq!(
            block_length(fixture.first_chunk().unwrap()),
            Ok(fixture.len())
        );
        let parsed = StartRecord::parse(&fixture).unwrap();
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
        assert_eq!(handles[2].as_handle(), None);
        assert_eq!(parsed.find(Role::CONTROL, 0), Some(handles[0]));
        assert_eq!(parsed.find(Role::GRANT, 2), Some(handles[1]));
        assert_eq!(parsed.find(Role::GRANT, 0), None);
        assert_eq!(
            parsed.find(Role::from_raw(0x1000), 0x1122_3344),
            Some(handles[2])
        );
        assert_eq!(
            parsed.kinds().collect::<Vec<_>>(),
            [Kind::HANDLES, Kind::ARGUMENTS]
        );
        assert_eq!(
            parsed.arguments().collect::<Vec<_>>(),
            [&b"a\0b"[..], &b""[..]]
        );

        assert_eq!(
            encoded_len(handles.len(), &[b"a\0b", b""]),
            Ok(fixture.len())
        );
        let mut out = vec![0xAAu8; fixture.len()];
        assert_eq!(
            write(&handles, &[b"a\0b", b""], &mut out),
            Ok(fixture.len())
        );
        assert_eq!(out, fixture);
    }

    #[test]
    fn role_checks_accept_only_unique_known_roles_and_grant_places() {
        use StartError::{DuplicateRole, InvalidRoleArgument};

        for role in [Role::CONTROL, Role::DIRECTORY, Role::DOMAIN] {
            assert_eq!(check_roles([(role, 0)]), Ok(()));
            assert_eq!(check_roles([(role, 1)]), Err(InvalidRoleArgument));
            assert_eq!(check_roles([(role, 0); 2]), Err(DuplicateRole));
        }
        assert_eq!(
            check_roles((0..4).map(|place| (Role::GRANT, place))),
            Ok(())
        );
        assert_eq!(check_roles([(Role::GRANT, 4)]), Err(InvalidRoleArgument));
        assert_eq!(check_roles([(Role::GRANT, 3); 2]), Err(DuplicateRole));
        assert_eq!(
            check_roles([(Role::from_raw(USER_ROLE_BASE), u32::MAX); 2]),
            Ok(())
        );
    }

    #[test]
    fn filling_prepared_handle_values_yields_the_same_wire_record() {
        let entries = [
            HandleEntry::from_raw(0x1_2345_6789, Role::CONTROL, 0),
            HandleEntry::from_raw(17, Role::GRANT, 3),
        ];
        let roles = || entries.iter().map(|entry| (entry.role, entry.argument));
        let mut prepared = [0xa5; 128];
        let mut written = prepared;
        let args: &[&[u8]] = &[b"", b"a\0b"];
        let length = write(&entries, args, &mut written).unwrap();
        let slots = prepare(roles(), args, &mut prepared).unwrap();
        let mut count = 0;
        for (slot, entry) in slots.zip(entries) {
            *slot = entry.handle.to_le_bytes();
            count += 1;
        }
        assert_eq!(count, entries.len());
        assert_eq!(prepared, written);
        assert_eq!(
            StartRecord::parse(&prepared[..length])
                .unwrap()
                .handles()
                .collect::<Vec<_>>(),
            entries
        );
    }

    #[test]
    fn prepared_records_match_written_ones_and_need_every_handle() {
        let entries = [
            HandleEntry::from_raw(5, Role::CONTROL, 0),
            HandleEntry::from_raw(17, Role::GRANT, 3),
        ];
        let cases: [(&[HandleEntry], &[&[u8]]); 4] = [
            (&[], &[]),
            (&[], &[b"a"]),
            (&entries, &[]),
            (&entries, &[b"a"]),
        ];

        for (entries, arguments) in cases {
            let mut written = [0xa5; 128];
            let mut prepared = written;
            let length = write(entries, arguments, &mut written).unwrap();
            for filled in 0..=entries.len() {
                let roles = entries.iter().map(|entry| (entry.role, entry.argument));
                let slots = prepare(roles, arguments, &mut prepared).unwrap();
                for (slot, entry) in slots.zip(entries).take(filled) {
                    *slot = entry.handle.to_le_bytes();
                }

                let read = StartRecord::parse(&prepared[..length]).err();
                let missing = (filled < entries.len()).then_some(StartError::ZeroHandle);
                assert_eq!(read, missing);
            }
            assert_eq!(prepared, written);
        }
    }

    #[test]
    fn prepare_refuses_invalid_inputs_and_clears_stale_records() {
        /// Announces a number of roles that differs from what it yields.
        struct Miscounted(slice::Iter<'static, (Role, u32)>, usize);

        impl Iterator for Miscounted {
            type Item = (Role, u32);

            fn next(&mut self) -> Option<Self::Item> {
                self.0.next().copied()
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                (self.1, Some(self.1))
            }
        }

        impl ExactSizeIterator for Miscounted {}

        fn refused(roles: impl ExactSizeIterator<Item = (Role, u32)>, room: usize) -> StartError {
            let mut out = [0; 128];
            let good = [HandleEntry::from_raw(5, Role::CONTROL, 0)];
            let length = write(&good, &[b"ok"], &mut out).unwrap();
            assert!(StartRecord::parse(&out[..length]).is_ok());

            let refused = prepare(roles, &[b"ok"], &mut out[..room]).err();
            let cleared = room.min(HEADER_SIZE);
            assert!(out[..cleared].iter().all(|&byte| byte == 0));

            refused.unwrap()
        }

        static ROLES: [(Role, u32); 2] = [(Role::CONTROL, 0), (Role::DIRECTORY, 0)];
        let roles = || ROLES.into_iter();
        for room in [0, 15, 16, 80] {
            assert_eq!(refused(roles(), room), StartError::BufferTooSmall);
        }
        assert_eq!(
            refused(vec![(Role::CONTROL, 0); MAX_LENGTH].into_iter(), 128),
            StartError::LengthTooLarge
        );
        assert_eq!(
            refused([(Role::GRANT, 4)].into_iter(), 128),
            StartError::InvalidRoleArgument
        );
        assert_eq!(
            refused([(Role::CONTROL, 0); 2].into_iter(), 128),
            StartError::DuplicateRole
        );
        for announced in [1, 3] {
            assert_eq!(
                refused(Miscounted(ROLES.iter(), announced), 128),
                StartError::LengthMismatch
            );
        }
    }

    #[test]
    fn spawn_record_with_four_grants_and_max_args_round_trips() {
        let grants = [
            HandleEntry::grant(Handle::new(0, 1), 0),
            HandleEntry::grant(Handle::new(1, 1), 1),
            HandleEntry::grant(Handle::new(2, 1), 2),
            HandleEntry::grant(Handle::new(3, 1), 3),
        ];
        let mut arg = [0u8; MAX_ARGS];
        for (i, byte) in arg.iter_mut().enumerate() {
            *byte = u8::try_from(i % 251).unwrap();
        }
        arg[100] = 0; // Interior NUL inside MAX_ARGS payload.

        let args = [arg.as_slice()];
        // Header (16) + 2 items (32) + 4 handles (64) + len (4) + 256 + NUL (1) = 373.
        assert_eq!(encoded_len(grants.len(), &args), Ok(373));
        let mut out = vec![0x55u8; 373];
        assert_eq!(write(&grants, &args, &mut out), Ok(373));

        let parsed = StartRecord::parse(&out).unwrap();
        for (place, expected) in grants.iter().enumerate() {
            assert_eq!(
                parsed.find(Role::GRANT, u32::try_from(place).unwrap()),
                Some(*expected)
            );
        }
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), [&arg[..]]);
    }

    #[test]
    fn empty_record_no_arguments_empty_argument_and_unaligned_trailing_input() {
        // Empty record: 16 bytes, 0 items.
        assert_eq!(encoded_len(0, &[]), Ok(HEADER_SIZE));
        let mut empty = [0xFFu8; HEADER_SIZE];
        assert_eq!(write(&[], &[], &mut empty), Ok(HEADER_SIZE));
        assert_eq!(empty, [1, 0, 0, 0, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let parsed = StartRecord::parse(&empty).unwrap();
        assert_eq!(parsed.kinds().len(), 0);
        assert_eq!(parsed.handles().len(), 0);
        assert_eq!(parsed.arguments().next(), None);

        // One empty argument vs multiple arguments with interior zero bytes.
        let cases: &[&[&[u8]]] = &[&[b""], &[b"\0", b"a\0\0b", b"", b"tail\0"]];
        for &args in cases {
            let len = encoded_len(0, args).unwrap();
            let mut buf = vec![0xCCu8; len + 19];
            assert_eq!(write(&[], args, &mut buf[3..3 + len]), Ok(len));
            for shift in 0..8 {
                let mut shifted = vec![0xDDu8; shift + len + 11];
                shifted[shift..shift + len].copy_from_slice(&buf[3..3 + len]);
                let parsed = StartRecord::parse(&shifted[shift..]).unwrap();
                assert_eq!(parsed.arguments().collect::<Vec<_>>(), args);
            }
        }

        // Non-zero gap bytes between items are accepted by the parser.
        let arg_bytes = pack_args(&[b"hi"]); // 7 bytes at 48..55, gap byte at 55.
        let handle_bytes = pack_handles(&[HandleEntry::control(Handle::new(0, 1))]);
        let mut gapped = raw_record(&[(2, 1, &arg_bytes), (1, 1, &handle_bytes)]);
        assert_eq!(gapped[55], 0);
        gapped[55] = 0x99;
        let parsed = StartRecord::parse(&gapped).unwrap();
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), [&b"hi"[..]]);
        assert_eq!(
            parsed.find(Role::CONTROL, 0),
            Some(HandleEntry::control(Handle::new(0, 1)))
        );
    }

    #[test]
    fn valid_block_cut_at_every_length_is_refused() {
        let h = pack_handles(&[HandleEntry::control(Handle::new(0, 1))]);
        let a = pack_args(&[b"ok"]);
        let block = raw_record(&[(1, 1, &h), (2, 1, &a), (99, 1, &[1, 2, 3])]);
        assert!(StartRecord::parse(&block).is_ok());

        for cut in 0..block.len() {
            assert_eq!(
                StartRecord::parse(&block[..cut]).unwrap_err(),
                StartError::Truncated
            );
        }
    }

    #[test]
    fn exact_length_is_enforced_in_both_directions() {
        // 0 items: 0..15 -> LengthTooShort, 16 -> Ok, 17..=65_536 -> LengthNotExact.
        for bad_short in 0..16u32 {
            let mut h = [0u8; HEADER_SIZE];
            put_u32(&mut h, 0, FORMAT);
            put_u32(&mut h, 4, bad_short);
            assert_eq!(block_length(&h).unwrap_err(), StartError::LengthTooShort);
            assert_eq!(
                StartRecord::parse(&h).unwrap_err(),
                StartError::LengthTooShort
            );
        }
        for bad_long in [17usize, 24, MAX_LENGTH] {
            let mut buf = vec![0u8; bad_long];
            put_u32(&mut buf, 0, FORMAT);
            put_u32(&mut buf, 4, u32::try_from(bad_long).unwrap());
            assert_eq!(
                block_length(buf.first_chunk().unwrap()),
                Err(StartError::LengthNotExact)
            );
            assert_eq!(
                StartRecord::parse(&buf).unwrap_err(),
                StartError::LengthNotExact
            );
        }

        // With items: shorter than end -> ItemOutOfBounds, longer than end -> LengthNotExact.
        let h = [HandleEntry::control(Handle::new(1, 2))];
        let mut base = vec![0u8; encoded_len(1, &[b"ab"]).unwrap()];
        write(&h, &[b"ab"], &mut base).unwrap(); // 71 bytes
        assert_eq!(base.len(), 71);

        let mut shorter = base.clone();
        put_u32(&mut shorter, 4, 70);
        assert_eq!(
            StartRecord::parse(&shorter).unwrap_err(),
            StartError::ItemOutOfBounds
        );

        for padded_len in [72usize, 80] {
            let mut padded = base.clone();
            padded.resize(padded_len, 0);
            put_u32(&mut padded, 4, u32::try_from(padded_len).unwrap());
            assert_eq!(
                StartRecord::parse(&padded).unwrap_err(),
                StartError::LengthNotExact
            );
        }

        // Dropping the last item from item_count leaves unowned bytes behind -> LengthNotExact.
        let mut dropped = base.clone();
        put_u32(&mut dropped, 8, 1);
        assert_eq!(
            StartRecord::parse(&dropped).unwrap_err(),
            StartError::LengthNotExact
        );

        // Unknown zero-length item at the end: exact length passes, +8 fails.
        let mut zero_end = raw_record(&[(55, 1, &[])]);
        assert_eq!(zero_end.len(), 32);
        assert!(StartRecord::parse(&zero_end).is_ok());
        zero_end.resize(40, 0);
        put_u32(&mut zero_end, 4, 40);
        assert_eq!(
            StartRecord::parse(&zero_end).unwrap_err(),
            StartError::LengthNotExact
        );
    }

    #[test]
    fn each_rule_broken_alone_returns_its_error() {
        let h = pack_handles(&[HandleEntry::control(Handle::new(0, 1))]);
        let a = pack_args(&[b"hi"]);
        let base = raw_record(&[(1, 1, &h), (2, 1, &a)]);

        // Header field violations: (field_offset, bad_value, expected_error).
        let header_cases: &[(usize, u32, StartError)] = &[
            (0, 0, StartError::UnsupportedFormat),
            (0, 2, StartError::UnsupportedFormat),
            (0, u32::MAX, StartError::UnsupportedFormat),
            (12, 1, StartError::ReservedFieldNonZero),
            (12, 1 << 31, StartError::ReservedFieldNonZero),
            (
                4,
                u32::try_from(MAX_LENGTH + 1).unwrap(),
                StartError::LengthTooLarge,
            ),
            (
                4,
                u32::try_from(MAX_LENGTH + 8).unwrap(),
                StartError::LengthTooLarge,
            ),
            (4, u32::MAX, StartError::LengthTooLarge),
            (
                8,
                u32::try_from(MAX_ITEMS + 1).unwrap(),
                StartError::TooManyItems,
            ),
            (8, u32::MAX, StartError::TooManyItems),
            (4, 0, StartError::LengthTooShort),
            (4, 47, StartError::LengthTooShort),
        ];
        for &(at, val, err) in header_cases {
            let mut b = base.clone();
            put_u32(&mut b, at, val);
            assert_eq!(StartRecord::parse(&b).unwrap_err(), err);
        }

        // Zero count and duplicate kinds (adjacent and non-adjacent, known and unknown).
        for (kind, payload) in [(1, &h[..]), (2, &a[..]), (77, &[1, 2, 3][..])] {
            assert_eq!(
                StartRecord::parse(&raw_record(&[(kind, 0, payload)])).unwrap_err(),
                StartError::ZeroCount
            );
        }
        let dup_records = [
            raw_record(&[(1, 1, &h), (1, 1, &h)]),
            raw_record(&[(2, 1, &a), (2, 1, &a)]),
            raw_record(&[(0, 1, &[1]), (0, 1, &[2])]),
            raw_record(&[(1, 1, &h), (2, 1, &a), (1, 1, &h)]),
            raw_record(&[(99, 1, &[1]), (1, 1, &h), (99, 1, &[2])]),
        ];
        for b in dup_records {
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::DuplicateKind
            );
        }

        // Alignment, before table_end, ordering, overlap, out of bounds.
        for delta in [1u32, 4, 7] {
            let mut b = raw_record(&[(99, 1, &[0u8; 16])]);
            put_u32(&mut b, HEADER_SIZE + 8, 32 + delta);
            put_u32(&mut b, HEADER_SIZE + 12, 8);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::OffsetUnaligned
            );
        }
        let mut before_table = base.clone();
        put_u32(&mut before_table, HEADER_SIZE + 8, 32);
        assert_eq!(
            StartRecord::parse(&before_table).unwrap_err(),
            StartError::ItemBeforeTableEnd
        );

        let mut descending = raw_record(&[(10, 1, &[1; 8]), (11, 1, &[2; 8])]);
        put_u32(&mut descending, HEADER_SIZE + 8, 56);
        put_u32(&mut descending, HEADER_SIZE + ITEM_SIZE + 8, 48);
        assert_eq!(
            StartRecord::parse(&descending).unwrap_err(),
            StartError::ItemsNotOrdered
        );

        let mut equal_off = raw_record(&[(10, 1, &[]), (11, 1, &[2; 8])]);
        put_u32(&mut equal_off, HEADER_SIZE + ITEM_SIZE + 8, 48);
        assert_eq!(
            StartRecord::parse(&equal_off).unwrap_err(),
            StartError::ItemsNotOrdered
        );

        let mut overlap = raw_record(&[(10, 1, &[1; 24]), (11, 1, &[2; 16])]);
        put_u32(&mut overlap, HEADER_SIZE + ITEM_SIZE + 8, 56);
        put_u32(&mut overlap, HEADER_SIZE + ITEM_SIZE + 12, 32);
        assert_eq!(
            StartRecord::parse(&overlap).unwrap_err(),
            StartError::ItemsOverlap
        );

        // Handles length mismatch.
        for bad_len in [0u32, 15, 17, 32] {
            let mut b = raw_record(&[(1, 1, &[0u8; 32])]);
            b[32..48].copy_from_slice(&h);
            put_u32(&mut b, HEADER_SIZE + 12, bad_len);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch
            );
        }

        // Handle entry violations (including second-entry zero handle and
        // non-adjacent duplicate roles with an unknown role in between).
        let c0 = HandleEntry::control(Handle::new(0, 1));
        let d0 = HandleEntry::directory(Handle::new(1, 1));
        let m0 = HandleEntry::domain(Handle::new(2, 1));
        let g0 = HandleEntry::grant(Handle::new(3, 1), 0);
        let custom = HandleEntry::new(Handle::new(4, 1), Role::from_raw(0x1000), 7);
        let handle_cases: &[(&[HandleEntry], StartError)] = &[
            (
                &[HandleEntry::from_raw(0, Role::CONTROL, 0)],
                StartError::ZeroHandle,
            ),
            (
                &[c0, HandleEntry::from_raw(0, Role::DIRECTORY, 0)],
                StartError::ZeroHandle,
            ),
            (
                &[g0, HandleEntry::from_raw(0, Role::GRANT, 1)],
                StartError::ZeroHandle,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::CONTROL, 1)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::DIRECTORY, 1)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::DOMAIN, 1)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::grant(Handle::new(0, 1), 4)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::grant(Handle::new(0, 1), u32::MAX)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[c0, HandleEntry::control(Handle::new(5, 1))],
                StartError::DuplicateRole,
            ),
            (
                &[c0, custom, HandleEntry::control(Handle::new(5, 1))],
                StartError::DuplicateRole,
            ),
            (
                &[d0, custom, HandleEntry::directory(Handle::new(5, 1))],
                StartError::DuplicateRole,
            ),
            (
                &[m0, custom, HandleEntry::domain(Handle::new(5, 1))],
                StartError::DuplicateRole,
            ),
            (
                &[g0, HandleEntry::grant(Handle::new(5, 1), 0)],
                StartError::DuplicateRole,
            ),
            (
                &[
                    HandleEntry::grant(Handle::new(0, 1), 3),
                    HandleEntry::grant(Handle::new(1, 1), 3),
                ],
                StartError::DuplicateRole,
            ),
        ];
        for &(entries, err) in handle_cases {
            let payload = pack_handles(entries);
            let b = raw_record(&[(1, u32::try_from(entries.len()).unwrap(), &payload)]);
            assert_eq!(StartRecord::parse(&b).unwrap_err(), err);
        }

        // Argument violations (including second string missing trailing zero).
        let arg_cases: &[(u32, &[u8], StartError)] = &[
            (1, &[2, 0, 0, 0, b'h', b'i'], StartError::LengthMismatch),
            (
                1,
                &[2, 0, 0, 0, b'h', b'i', 1],
                StartError::UnterminatedArgument,
            ),
            (
                2,
                &[1, 0, 0, 0, b'a', 0, 1, 0, 0, 0, b'b', 1],
                StartError::UnterminatedArgument,
            ),
            (
                1,
                &[2, 0, 0, 0, b'h', b'i', 0, 0],
                StartError::LengthMismatch,
            ),
            (2, &[2, 0, 0, 0, b'h', b'i', 0], StartError::LengthMismatch),
            (
                1,
                &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                StartError::LengthMismatch,
            ),
            (1, &[0, 0, 0], StartError::LengthMismatch),
        ];
        for &(count, payload, err) in arg_cases {
            let b = raw_record(&[(2, count, payload)]);
            assert_eq!(StartRecord::parse(&b).unwrap_err(), err);
        }
    }

    #[test]
    fn changing_every_field_of_a_valid_block_behaves_as_specified() {
        let h = [HandleEntry::control(Handle::new(1, 2))];
        let mut base = vec![0u8; encoded_len(1, &[b"ab"]).unwrap()];
        write(&h, &[b"ab"], &mut base).unwrap(); // 71 bytes

        let err_mutations: &[(usize, u32, StartError)] = &[
            (0, 2, StartError::UnsupportedFormat),
            (4, 70, StartError::ItemOutOfBounds),
            (4, 72, StartError::Truncated),
            (8, 1, StartError::LengthNotExact),
            (8, 3, StartError::ItemBeforeTableEnd),
            (12, 1, StartError::ReservedFieldNonZero),
            (16, 2, StartError::LengthMismatch), // item 0 becomes arguments over handle bytes
            (20, 2, StartError::LengthMismatch),
            (24, 56, StartError::ItemOutOfBounds),
            (28, 15, StartError::LengthMismatch),
            (32, 1, StartError::DuplicateKind),
            (36, 2, StartError::LengthMismatch),
            (40, 65, StartError::OffsetUnaligned),
            (44, 6, StartError::LengthMismatch),
            (60, 1, StartError::InvalidRoleArgument),
            (64, 1, StartError::UnterminatedArgument),
        ];
        for &(at, val, err) in err_mutations {
            let mut b = base.clone();
            put_u32(&mut b, at, val);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                err,
                "at={at} val={val}"
            );
        }

        // Handle=0, bad arg terminator, and valid single-field mutations.
        let mut b = base.clone();
        put_u64(&mut b, 48, 0);
        assert_eq!(StartRecord::parse(&b).unwrap_err(), StartError::ZeroHandle);

        let mut b = base.clone();
        b[70] = 1;
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::UnterminatedArgument
        );

        let mut b = base.clone();
        put_u32(&mut b, 16, 77);
        assert_eq!(
            StartRecord::parse(&b).unwrap().kinds().collect::<Vec<_>>(),
            [Kind::from_raw(77), Kind::ARGUMENTS]
        );

        let mut b = base.clone();
        put_u64(&mut b, 48, 0x0009_0008);
        put_u32(&mut b, 56, 0x2000);
        b[68] = b'z';
        let parsed = StartRecord::parse(&b).unwrap();
        assert_eq!(
            parsed.find(Role::from_raw(0x2000), 0),
            Some(HandleEntry::from_raw(
                0x0009_0008,
                Role::from_raw(0x2000),
                0
            ))
        );
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), [&b"zb"[..]]);
    }

    #[test]
    fn unknown_kinds_unknown_roles_and_32_item_limit() {
        let handles = [
            HandleEntry::from_raw(1, Role::from_raw(0), 99),
            HandleEntry::from_raw(2, Role::from_raw(4), 100),
            HandleEntry::from_raw(3, Role::from_raw(15), 101),
            HandleEntry::from_raw(4, Role::from_raw(17), 102),
            HandleEntry::from_raw(5, Role::from_raw(0x1000), 1),
            HandleEntry::from_raw(6, Role::from_raw(0x1000), 1),
            HandleEntry::from_raw(7, Role::from_raw(u32::MAX), u32::MAX),
        ];
        let h_bytes = pack_handles(&handles);
        let a_bytes = pack_args(&[b"x"]);

        // 32 items: zero-length unknown, handles, arguments, kind 0, u32::MAX, plus 27 more.
        let mut specs: Vec<(u32, u32, &[u8])> = vec![
            (55, 7, &[]),
            (1, u32::try_from(handles.len()).unwrap(), &h_bytes),
            (2, 1, &a_bytes),
            (0, 1, &[0xAA, 0xBB, 0xCC]),
            (u32::MAX, 2, &[1, 2, 3, 4, 5]),
        ];
        for kind in 100..127u32 {
            specs.push((kind, 1, &[0x5A; 4]));
        }
        assert_eq!(specs.len(), MAX_ITEMS);

        let block_32 = raw_record(&specs);
        let parsed = StartRecord::parse(&block_32).unwrap();
        assert_eq!(parsed.kinds().len(), MAX_ITEMS);
        assert_eq!(parsed.handles().collect::<Vec<_>>(), handles);
        assert_eq!(parsed.find(Role::from_raw(0x1000), 1), Some(handles[4]));
        assert_eq!(
            parsed.find(Role::from_raw(u32::MAX), u32::MAX),
            Some(handles[6])
        );
        assert_eq!(parsed.arguments().collect::<Vec<_>>(), [&b"x"[..]]);

        specs.push((127, 1, &[0x5A; 4]));
        assert_eq!(
            StartRecord::parse(&raw_record(&specs)).unwrap_err(),
            StartError::TooManyItems
        );

        // Writer round-trips unknown roles.
        let len = encoded_len(handles.len(), &[]).unwrap();
        let mut out = vec![0u8; len];
        assert_eq!(write(&handles, &[], &mut out), Ok(len));
        assert_eq!(
            StartRecord::parse(&out)
                .unwrap()
                .handles()
                .collect::<Vec<_>>(),
            handles
        );
    }

    #[test]
    fn exact_64_kib_block_is_accepted_and_8_bytes_more_refused() {
        // 4,094 handles = 65,536 bytes exact.
        let entries: Vec<HandleEntry> = (0..4094)
            .map(|i| {
                HandleEntry::from_raw(
                    u64::try_from(i + 1).unwrap(),
                    Role::from_raw(USER_ROLE_BASE),
                    u32::try_from(i).unwrap(),
                )
            })
            .collect();
        assert_eq!(encoded_len(entries.len(), &[]), Ok(MAX_LENGTH));
        let mut buf = vec![0xAAu8; MAX_LENGTH];
        assert_eq!(write(&entries, &[], &mut buf), Ok(MAX_LENGTH));
        let parsed = StartRecord::parse(&buf).unwrap();
        assert_eq!(parsed.handles().len(), 4094);
        assert_eq!(parsed.handles().last(), entries.last().copied());

        // One argument filling 65,536 bytes exact; 8 bytes more refused.
        let max_arg = vec![b'a'; MAX_LENGTH - HEADER_SIZE - ITEM_SIZE - ARGUMENT_OVERHEAD];
        assert_eq!(encoded_len(0, &[max_arg.as_slice()]), Ok(MAX_LENGTH));
        let mut arg_buf = vec![0xBBu8; MAX_LENGTH];
        assert_eq!(
            write(&[], &[max_arg.as_slice()], &mut arg_buf),
            Ok(MAX_LENGTH)
        );
        assert_eq!(
            StartRecord::parse(&arg_buf).unwrap().arguments().next(),
            Some(max_arg.as_slice())
        );

        let over_arg = vec![b'a'; max_arg.len() + 8];
        assert_eq!(
            encoded_len(0, &[over_arg.as_slice()]),
            Err(StartError::LengthTooLarge)
        );
        let mut over_buf = arg_buf.clone();
        over_buf.extend([0; 8]);
        assert_eq!(
            write(&[], &[over_arg.as_slice()], &mut over_buf),
            Err(StartError::LengthTooLarge)
        );
        assert_eq!(over_buf[..HEADER_SIZE], [0; HEADER_SIZE]);

        let over_raw = raw_record(&[(99, 1, &vec![0u8; MAX_LENGTH - 32 + 8])]);
        assert_eq!(over_raw.len(), MAX_LENGTH + 8);
        assert_eq!(
            StartRecord::parse(&over_raw).unwrap_err(),
            StartError::LengthTooLarge
        );

        // 13,100 empty arguments fit (65,532 bytes); 13,101 exceed 64 KiB.
        let many: Vec<&[u8]> = vec![b""; 13_100];
        let mut many_buf = vec![0u8; encoded_len(0, &many).unwrap()];
        assert_eq!(write(&[], &many, &mut many_buf), Ok(many_buf.len()));
        assert_eq!(
            StartRecord::parse(&many_buf).unwrap().arguments().count(),
            13_100
        );
        assert_eq!(
            encoded_len(0, &vec![&b""[..]; 13_101]),
            Err(StartError::LengthTooLarge)
        );
    }

    #[test]
    fn offsets_and_lengths_near_u32_max_do_not_overflow() {
        let h_base = raw_record(&[(
            1,
            1,
            &pack_handles(&[HandleEntry::control(Handle::new(0, 1))]),
        )]);
        let u_base = raw_record(&[(99, 1, &[0u8; 16])]);

        for template in [&h_base, &u_base] {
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
                    StartError::ItemOutOfBounds
                );
            }
        }

        for bad_count in [0x1000_0001u32, u32::MAX] {
            let mut b = h_base.clone();
            put_u32(&mut b, HEADER_SIZE + 4, bad_count);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch
            );
        }

        let a_base = raw_record(&[(2, 1, &[0, 0, 0, 0, 0])]);
        let mut b = a_base.clone();
        put_u32(&mut b, HEADER_SIZE + 4, u32::MAX);
        assert_eq!(
            StartRecord::parse(&b).unwrap_err(),
            StartError::LengthMismatch
        );

        for bad_str_len in [u32::MAX, u32::MAX - 1, u32::MAX - 4, u32::MAX - 5] {
            let mut b = a_base.clone();
            put_u32(&mut b, 32, bad_str_len);
            assert_eq!(
                StartRecord::parse(&b).unwrap_err(),
                StartError::LengthMismatch
            );
        }
    }

    #[test]
    fn writer_refuses_invalid_inputs_and_clears_stale_records() {
        let good_h = [HandleEntry::control(Handle::new(0, 1))];
        let good_len = encoded_len(1, &[b"ok"]).unwrap();
        let make_stale = || {
            let mut buf = vec![0u8; good_len + 64];
            assert_eq!(write(&good_h, &[b"ok"], &mut buf), Ok(good_len));
            assert!(StartRecord::parse(&buf).is_ok());
            buf
        };

        for short in [0, 1, 3, 15, good_len - 1] {
            let mut buf = make_stale();
            assert_eq!(
                write(&good_h, &[b"ok"], &mut buf[..short]),
                Err(StartError::BufferTooSmall)
            );
            let cleared = short.min(HEADER_SIZE);
            assert!(buf[..cleared].iter().all(|&byte| byte == 0));
        }

        let bad_cases: &[(&[HandleEntry], StartError)] = &[
            (
                &[HandleEntry::from_raw(0, Role::CONTROL, 0)],
                StartError::ZeroHandle,
            ),
            (
                &[good_h[0], HandleEntry::from_raw(0, Role::DIRECTORY, 0)],
                StartError::ZeroHandle,
            ),
            (
                &[HandleEntry::new(Handle::new(0, 1), Role::CONTROL, 1)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[HandleEntry::grant(Handle::new(0, 1), 4)],
                StartError::InvalidRoleArgument,
            ),
            (
                &[good_h[0], HandleEntry::control(Handle::new(1, 1))],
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
        for &(entries, err) in bad_cases {
            let mut buf = make_stale();
            assert_eq!(write(entries, &[], &mut buf), Err(err));
            assert_eq!(buf[..HEADER_SIZE], [0; HEADER_SIZE]);
        }
    }

    #[test]
    fn error_variants_have_distinct_display_and_error() {
        let all = [
            StartError::Truncated,
            StartError::UnsupportedFormat,
            StartError::ReservedFieldNonZero,
            StartError::LengthTooLarge,
            StartError::TooManyItems,
            StartError::LengthTooShort,
            StartError::LengthNotExact,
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
        let mut seen = BTreeSet::new();
        for err in all {
            let as_error: &dyn core::error::Error = &err;
            let text = as_error.to_string();
            assert!(!text.is_empty());
            assert!(seen.insert(text));
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn range(&mut self, bound: usize) -> usize {
            usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
        }
    }

    #[test]
    fn parser_agrees_with_oracle_and_never_panics_on_mutated_inputs() {
        let handles = [
            HandleEntry::control(Handle::new(0, 1)),
            HandleEntry::grant(Handle::new(1, 1), 0),
            HandleEntry::new(Handle::new(2, 1), Role::from_raw(0x1000), 9),
        ];
        let mut seed_a = vec![0u8; encoded_len(handles.len(), &[b"ab", b"c\0d", b""]).unwrap()];
        write(&handles, &[b"ab", b"c\0d", b""], &mut seed_a).unwrap();

        let seed_b = raw_record(&[
            (2, 1, &[0, 0, 0, 0, 0]),
            (55, 2, &[1, 2, 3]),
            (1, 1, &pack_handles(&[handles[0]])),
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
            65_536,
            65_544,
            0x1000_0001,
            u32::MAX - 7,
            u32::MAX,
        ];

        let mut rng = Rng(0x57A2_710C_4101_A001);
        let mut buf = Vec::with_capacity(512);
        let mut accepted = 0usize;
        let mut rejected = 0usize;

        for round in 0..25_000 {
            buf.clear();
            match round % 6 {
                0 => {
                    let len = rng.range(256);
                    buf.resize(len, 0);
                    for byte in &mut buf {
                        *byte = u8::try_from(rng.next_u64() & 0xff).unwrap();
                    }
                }
                1 => {
                    // Valid block with random extra bytes behind header.length.
                    buf.extend_from_slice(seeds[rng.range(seeds.len())]);
                    for _ in 0..rng.range(24) {
                        buf.push(u8::try_from(rng.next_u64() & 0xff).unwrap());
                    }
                }
                _ => {
                    buf.extend_from_slice(seeds[rng.range(seeds.len())]);
                    for _ in 0..1 + rng.range(5) {
                        match rng.range(5) {
                            0 if !buf.is_empty() => {
                                let at = rng.range(buf.len());
                                buf[at] ^= 1u8 << rng.range(8);
                            }
                            1 if !buf.is_empty() => {
                                let at = rng.range(buf.len());
                                buf[at] = u8::try_from(rng.next_u64() & 0xff).unwrap();
                            }
                            2 if buf.len() >= 4 => {
                                let at = rng.range(buf.len() - 3);
                                put_u32(&mut buf, at, edge_words[rng.range(edge_words.len())]);
                            }
                            3 => {
                                let new_len = rng.range(buf.len() + 1);
                                buf.truncate(new_len);
                            }
                            _ => {
                                for _ in 0..rng.range(16) {
                                    buf.push(u8::try_from(rng.next_u64() & 0xff).unwrap());
                                }
                            }
                        }
                    }
                }
            }

            let expected = oracle_accepts(&buf);
            let parsed = StartRecord::parse(&buf);
            assert_eq!(parsed.is_ok(), expected, "round {round}: buf={buf:?}");
            if let Ok(record) = parsed {
                accepted += 1;
                let _ = record.kinds().count();
                let _ = record.handles().count();
                let _ = record.arguments().count();
                let _ = record.find(Role::CONTROL, 0);
            } else {
                rejected += 1;
            }
        }

        assert!(accepted > 1_000, "too few accepted blocks: {accepted}");
        assert!(rejected > 1_000, "too few rejected blocks: {rejected}");
    }
}
