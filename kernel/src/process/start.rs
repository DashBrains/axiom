//! What a new program finds at its start: its handles and its arguments, at the top of
//! its stack and in its registers (invariant U4, ADR 0063).
//!
//! The version in the program's note decides the form. A program of version 1.0 keeps
//! its registers. Every later one gets a start record.

use abi::process::{MAX_ARGS, MAX_GRANTS};
use abi::start::{self, HandleEntry, StartError};
use abi::version::{self, Version};
use abi::{AxiomError, Handle};

use crate::arch::paging::UserAddress;
use crate::memory;

/// Room for the longest record of `spawn`: the header, both items, each grant, and one
/// argument between its length and its zero byte.
const RECORD_BYTES: usize = start::HEADER_SIZE
    + 2 * start::ITEM_SIZE
    + MAX_GRANTS * start::HANDLE_ENTRY_SIZE
    + size_of::<u32>()
    + MAX_ARGS
    + 1;

/// The version of a new program, and its argument bytes.
#[derive(Clone, Copy)]
pub(super) struct Start<'a> {
    pub version: Version,
    pub args: &'a [u8],
}

impl Start<'_> {
    fn has_record(&self) -> bool {
        self.version != version::LEGACY
    }

    /// Bytes that the start needs at the top of the stack of a program with `grants`
    /// handles.
    pub(super) fn length(&self, grants: usize) -> Result<usize, AxiomError> {
        if !self.has_record() {
            return Ok(self.args.len());
        }

        with_arguments(self.args, |arguments| start::encoded_len(grants, arguments))
            .map_err(refused)
    }

    /// Writes the start to `at`, in the stack of a program that does not run yet, and
    /// returns its first six argument registers. `handles` are its grants in order.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the start does not fit the bounds of `spawn` or the stack.
    pub(super) fn write(
        &self,
        at: UserAddress,
        handles: &[Handle],
    ) -> Result<[u64; 6], AxiomError> {
        if self.has_record() {
            write_record(at, handles, self.args)?;
            // No entry library exists yet, so its address is 0.
            return Ok([0, at.virt, 0, 0, 0, 0]);
        }

        memory::write_user(at, self.args).ok_or(AxiomError::InvalidArgument)?;
        let mut registers = [0, 0, 0, 0, at.virt, self.args.len() as u64];
        for (register, handle) in registers.iter_mut().zip(handles) {
            *register = u64::from(handle.to_raw());
        }
        Ok(registers)
    }
}

/// Writes the start record with each handle as the grant of its place. A function of its
/// own, so that the block is on the kernel stack only here.
#[inline(never)]
fn write_record(at: UserAddress, handles: &[Handle], args: &[u8]) -> Result<(), AxiomError> {
    let mut entries = [HandleEntry::grant(Handle::from_raw(0), 0); MAX_GRANTS];
    let entries = entries
        .get_mut(..handles.len())
        .ok_or(AxiomError::InvalidArgument)?;
    for ((entry, &handle), place) in entries.iter_mut().zip(handles).zip(0..) {
        *entry = HandleEntry::grant(handle, place);
    }

    let mut block = [0; RECORD_BYTES];
    let length = with_arguments(args, |arguments| {
        start::write(entries, arguments, &mut block)
    })
    .map_err(refused)?;
    let record = block.get(..length).ok_or(AxiomError::InvalidArgument)?;
    memory::write_user(at, record).ok_or(AxiomError::InvalidArgument)
}

/// Runs `f` with the arguments of a record: all bytes of `spawn` are one argument, and
/// no bytes are none.
fn with_arguments<R>(args: &[u8], f: impl FnOnce(&[&[u8]]) -> R) -> R {
    if args.is_empty() { f(&[]) } else { f(&[args]) }
}

/// The caller has checked the counts, so only a mistake of the kernel gets here.
const fn refused(_: StartError) -> AxiomError {
    AxiomError::InvalidArgument
}
