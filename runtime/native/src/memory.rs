//! Memory objects and the program's own address space (ADR 0045). These calls
//! are provisional: a program that uses them runs only on a kernel of the
//! ABI version it was built for.
//!
//! [`Buffer`] is memory a program can use at once. The other items follow the
//! calls one by one, and deal in addresses.

use core::fmt;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use abi::memory::{
    AddressSpaceInfo, MAP_IN_RESERVED, MapRequest, MemoryInfo, Permissions, RegionInfo,
    UNMAP_TO_RESERVED,
};
use abi::{AxiomError, Handle, Rights, user};

use crate::{address, address_mut, best_effort, close_quietly, handle_from, raw, syscall, word};

/// Creates a memory object of `size` cleared bytes, which are whole pages.
///
/// # Errors
///
/// `InvalidArgument` for a size that is not whole pages or a right that no
/// memory object has, and `OutOfMemory`.
pub fn create(size: u64, rights: Rights) -> Result<Handle, AxiomError> {
    syscall(
        syscall::MEMORY_CREATE,
        [size, u64::from(rights.bits()), 0, 0, 0],
    )
    .and_then(handle_from)
}

/// Describes a memory object, whose handle needs `READ`.
///
/// # Errors
///
/// `InvalidHandle`, `WrongKind`, or `AccessDenied`.
pub fn info(object: Handle) -> Result<MemoryInfo, AxiomError> {
    let mut record = [0u8; MemoryInfo::SIZE];
    syscall(
        syscall::MEMORY_INFO,
        [raw(object), address_mut(&mut record), 0, 0, 0],
    )?;
    Ok(MemoryInfo::decode(&record))
}

/// What an unmapped range becomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Afterward {
    Free,
    /// A reservation, in which the kernel chooses no address.
    Reserved,
}

/// The program's own address space.
#[derive(Debug)]
pub struct AddressSpace(Handle);

impl AddressSpace {
    /// # Errors
    ///
    /// `OutOfMemory` if the program has no free handle slot.
    pub fn own() -> Result<Self, AxiomError> {
        syscall(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .and_then(handle_from)
            .map(Self)
    }

    /// Its limits, and how much of it is mapped.
    ///
    /// # Errors
    ///
    /// None that a program with a valid handle can cause.
    pub fn info(&self) -> Result<AddressSpaceInfo, AxiomError> {
        let mut record = [0u8; AddressSpaceInfo::SIZE];
        syscall(
            syscall::ADDRESS_SPACE_INFO,
            [raw(self.0), address_mut(&mut record), 0, 0, 0],
        )?;
        Ok(AddressSpaceInfo::decode(&record))
    }

    /// Maps part of a memory object into a free range and returns the address.
    /// A range that touches a mapping or a reservation is refused, so this
    /// changes nothing that the program already uses. To map into a
    /// reservation, call [`map_in_reserved`](Self::map_in_reserved).
    ///
    /// # Errors
    ///
    /// As ADR 0045 lists them, `AlreadyExists` and `OutOfMemory` among them.
    /// `InvalidArgument` also for a request with [`MAP_IN_RESERVED`], which
    /// never reaches the kernel.
    pub fn map(&self, request: &MapRequest) -> Result<u64, AxiomError> {
        if request.flags & MAP_IN_RESERVED != 0 {
            return Err(AxiomError::InvalidArgument);
        }

        self.request_map(request)
    }

    /// Maps part of a memory object into a reservation, at the address in
    /// `request`, and returns the address. Adds [`MAP_IN_RESERVED`] to the
    /// flags.
    ///
    /// # Safety
    ///
    /// The whole range is a reservation that the caller owns, made with
    /// [`reserve`](Self::reserve) or [`Afterward::Reserved`]. It is no guard
    /// page of a stack and no other reservation of the runtime: a program
    /// relies on a fault there.
    ///
    /// # Errors
    ///
    /// As ADR 0045 lists them: `AlreadyExists` if the range touches a mapping,
    /// and `NotFound` if a page of it is not reserved, among them.
    pub unsafe fn map_in_reserved(&self, request: &MapRequest) -> Result<u64, AxiomError> {
        self.request_map(&MapRequest {
            flags: request.flags | MAP_IN_RESERVED,
            ..*request
        })
    }

    fn request_map(&self, request: &MapRequest) -> Result<u64, AxiomError> {
        let record = request.encode();
        syscall(
            syscall::ADDRESS_SPACE_MAP,
            [raw(self.0), address(&record), 0, 0, 0],
        )
    }

    /// Reserves `length` bytes at `start`, or where the kernel chooses if
    /// `start` is 0, and returns the address.
    ///
    /// # Errors
    ///
    /// `InvalidArgument`, `AlreadyExists`, or `OutOfMemory`.
    pub fn reserve(&self, start: u64, length: u64) -> Result<u64, AxiomError> {
        syscall(
            syscall::ADDRESS_SPACE_RESERVE,
            [raw(self.0), start, length, 0, 0],
        )
    }

    /// Removes every mapping and reservation in `length` bytes at `start`.
    ///
    /// # Safety
    ///
    /// Nothing uses that memory from now on: no reference or pointer into it,
    /// no code, and no stack.
    ///
    /// # Errors
    ///
    /// `InvalidArgument`, `NotFound` if a page of the range is free, or
    /// `OutOfMemory`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub unsafe fn unmap(
        &self,
        start: u64,
        length: u64,
        afterward: Afterward,
    ) -> Result<(), AxiomError> {
        let flags = match afterward {
            Afterward::Free => 0,
            Afterward::Reserved => u64::from(UNMAP_TO_RESERVED),
        };
        syscall(
            syscall::ADDRESS_SPACE_UNMAP,
            [raw(self.0), start, length, flags, 0],
        )
        .map(|_| ())
    }

    /// The whole range around `at`, which can be any address.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` outside the limits of the address space.
    pub fn query(&self, at: u64) -> Result<RegionInfo, AxiomError> {
        let mut record = [0u8; RegionInfo::SIZE];
        syscall(
            syscall::ADDRESS_SPACE_QUERY,
            [raw(self.0), at, address_mut(&mut record), 0, 0],
        )?;
        Ok(RegionInfo::decode(&record))
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        close_quietly(self.0);
    }
}

/// Cleared memory of its own, readable and writable, given back on drop.
pub struct Buffer<'space> {
    space: &'space AddressSpace,
    start: NonNull<u8>,
    length: usize,
    owned: PhantomData<[u8]>,
}

impl<'space> Buffer<'space> {
    /// At least `length` bytes: a whole number of pages.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a length of 0, and `OutOfMemory`.
    pub fn new(space: &'space AddressSpace, length: usize) -> Result<Self, AxiomError> {
        let size = word(length)
            .checked_next_multiple_of(user::PAGE_SIZE)
            .ok_or(AxiomError::OutOfMemory)?;
        let object = create(size, Rights::READ.union(Rights::WRITE))?;
        let mapped = space.map(&MapRequest {
            object: raw(object),
            length: size,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            ..MapRequest::default()
        });
        // The mapping keeps the object alive.
        close_quietly(object);

        let start = usize::try_from(mapped?).map_err(|_| AxiomError::OutOfMemory)?;
        let start = NonNull::new(core::ptr::with_exposed_provenance_mut(start))
            .ok_or(AxiomError::OutOfMemory)?;
        Ok(Self {
            space,
            start,
            length: usize::try_from(size).map_err(|_| AxiomError::OutOfMemory)?,
            owned: PhantomData,
        })
    }
}

impl fmt::Debug for Buffer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Buffer")
            .field("start", &self.start)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl Deref for Buffer<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the kernel mapped `length` cleared bytes at `start`, readable
        // and writable, for this buffer alone, and they stay until it is
        // dropped.
        unsafe { core::slice::from_raw_parts(self.start.as_ptr(), self.length) }
    }
}

impl DerefMut for Buffer<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`, and `&mut self` is the only way to the bytes.
        unsafe { core::slice::from_raw_parts_mut(self.start.as_ptr(), self.length) }
    }
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        let start = word(self.start.as_ptr().expose_provenance());

        // SAFETY: the range is this buffer's own, and no borrow of its bytes
        // outlives it.
        let unmapped = unsafe { self.space.unmap(start, word(self.length), Afterward::Free) };
        // A refused unmap leaks the memory until the program ends.
        best_effort(unmapped);
    }
}
