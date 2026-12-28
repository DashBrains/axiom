//! Validated user memory: the only way a syscall touches the caller's
//! address space (U6, U7).
//!
//! A [`UserSlice`] is built once from the register values and proves that
//! its range lies in the user window and is mapped, with the access its
//! direction needs, in the running process's address space. It cannot be
//! built any other way, so every copy through it is safe.

use core::marker::PhantomData;
use core::sync::atomic::Ordering;

use abi::{AxiomError, syscall, user};

use super::CURRENT_ROOT;
use crate::arch;
use crate::arch::paging::UserAccess;
use crate::memory;

/// The longest slice [`UserSlice::new`] accepts, as a kernel buffer size.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the bound is 1024 bytes, which fits any usize"
)]
pub(super) const MAX_COPY: usize = syscall::MAX_WRITE_LEN as usize;

/// What a [`UserSlice`] may do with the memory it names.
pub(super) trait Direction {
    /// Whether a page with `access` may be used in this direction.
    fn permits(access: UserAccess) -> bool;
}

/// A slice the kernel reads: user pages need only be mapped.
pub(super) enum Read {}

/// A slice the kernel writes: user pages must also be writable.
pub(super) enum Write {}

impl Direction for Read {
    fn permits(_: UserAccess) -> bool {
        true
    }
}

impl Direction for Write {
    fn permits(access: UserAccess) -> bool {
        access.writable
    }
}

/// A user range checked against the running process's address space.
///
/// User pages are removed only when their address space is destroyed, which
/// cannot happen while the process's thread runs, so a slice stays valid
/// until the syscall returns, even across a block (U7). A slice must not
/// outlive its syscall.
pub(super) struct UserSlice<D: Direction> {
    pointer: u64,
    length: usize,
    direction: PhantomData<D>,
}

impl<D: Direction> UserSlice<D> {
    /// Checks `[pointer, pointer + length)`, at most
    /// [`syscall::MAX_WRITE_LEN`] bytes.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `length` is over the bound, the range leaves the
    /// user window or overflows, or a page is unmapped or (for [`Write`])
    /// read-only.
    pub(super) fn new(pointer: u64, length: u64) -> Result<Self, AxiomError> {
        Self::with_limit(pointer, length, syscall::MAX_WRITE_LEN)
    }

    /// Like [`new`](Self::new), but an empty slice names no memory, so its
    /// pointer is ignored.
    ///
    /// # Errors
    ///
    /// As for [`new`](Self::new).
    pub(super) fn new_unless_empty(pointer: u64, length: u64) -> Result<Self, AxiomError> {
        if length == 0 {
            return Ok(Self::empty());
        }

        Self::new(pointer, length)
    }

    /// Like [`new`](Self::new), with `limit` as the length bound.
    ///
    /// # Errors
    ///
    /// As for [`new`](Self::new).
    pub(super) fn with_limit(pointer: u64, length: u64, limit: u64) -> Result<Self, AxiomError> {
        if length > limit {
            return Err(AxiomError::InvalidArgument);
        }
        let end = user::range(pointer, length)?;

        let root = CURRENT_ROOT.load(Ordering::Acquire);
        let mut page = pointer & !(user::PAGE_SIZE - 1);
        while page < end {
            let access = memory::user_access(root, page).ok_or(AxiomError::InvalidArgument)?;
            if !D::permits(access) {
                return Err(AxiomError::InvalidArgument);
            }
            page += user::PAGE_SIZE;
        }

        let length = usize::try_from(length).map_err(|_| AxiomError::InvalidArgument)?;
        Ok(Self {
            pointer,
            length,
            direction: PhantomData,
        })
    }

    /// The slice that names no memory.
    pub(super) const fn empty() -> Self {
        Self {
            pointer: user::WINDOW_START,
            length: 0,
            direction: PhantomData,
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.length
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// The address `offset` bytes in, if `count` bytes from there stay in
    /// the slice.
    fn address(&self, offset: usize, count: usize) -> Result<u64, AxiomError> {
        let end = offset
            .checked_add(count)
            .ok_or(AxiomError::InvalidArgument)?;
        if end > self.length {
            return Err(AxiomError::InvalidArgument);
        }

        u64::try_from(offset)
            .ok()
            .and_then(|offset| self.pointer.checked_add(offset))
            .ok_or(AxiomError::InvalidArgument)
    }
}

impl UserSlice<Read> {
    /// Fills `destination` from the start of the slice.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `destination` is longer than the slice.
    pub(super) fn read_into(&self, destination: &mut [u8]) -> Result<(), AxiomError> {
        self.read_at(0, destination)
    }

    /// Fills `destination` from `offset` bytes into the slice.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the bytes would pass the end of the slice.
    pub(super) fn read_at(&self, offset: usize, destination: &mut [u8]) -> Result<(), AxiomError> {
        let source = self.address(offset, destination.len())?;
        if destination.is_empty() {
            return Ok(());
        }

        // SAFETY: the constructor checked that the slice lies in the user
        // window and is mapped user-readable in the running process's
        // address space, `address` that the copy stays inside it, and the
        // pages stay mapped until the syscall returns (U6, U7).
        unsafe { arch::user::copy_from_user(source, destination) };
        Ok(())
    }

    /// Fills the front of `buffer` with the whole slice and returns the
    /// filled part.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `buffer` is shorter than the slice.
    pub(super) fn read_to<'a>(&self, buffer: &'a mut [u8]) -> Result<&'a [u8], AxiomError> {
        let filled = buffer
            .get_mut(..self.length)
            .ok_or(AxiomError::InvalidArgument)?;
        self.read_into(filled)?;

        Ok(filled)
    }
}

impl UserSlice<Write> {
    /// Copies `source` to the start of the slice.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `source` is longer than the slice.
    pub(super) fn write_from(&self, source: &[u8]) -> Result<(), AxiomError> {
        let destination = self.address(0, source.len())?;
        if source.is_empty() {
            return Ok(());
        }

        // SAFETY: the constructor checked that the slice lies in the user
        // window and is mapped user-writable in the running process's
        // address space, `address` that the copy stays inside it, and the
        // pages stay mapped until the syscall returns (U6, U7).
        unsafe { arch::user::copy_to_user(destination, source) };
        Ok(())
    }
}
