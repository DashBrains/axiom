//! Memory objects and the program's own address space (ADR 0045). These calls
//! are provisional: a program that uses them runs only on a kernel of the
//! ABI version it was built for.
//!
//! The items follow the calls one by one, and deal in addresses. For ordinary
//! data, a program uses the [heap](crate::heap).

use abi::memory::{
    AddressSpaceInfo, MAP_IN_RESERVED, MapRequest, MemoryInfo, Permissions, RegionInfo,
    UNMAP_TO_RESERVED,
};
use abi::{AxiomError, Handle, Rights};

use crate::{Once, address, address_mut, close_quietly, handle_from, raw, syscall};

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

/// The handle that the heap and the threads share. It stays open from the first
/// use on, so that giving memory back never needs a free handle slot.
static OWN_SPACE: Once<AddressSpace> = Once::new();

/// Runs `work` with the shared handle. If the first `work` fails, the program
/// gets the handle slot back.
pub(crate) fn with_own_space<T>(
    work: impl FnOnce(&AddressSpace) -> Result<T, AxiomError>,
) -> Result<T, AxiomError> {
    if let Some(space) = OWN_SPACE.get() {
        return work(space);
    }

    let space = AddressSpace::own()?;
    let value = work(&space)?;
    // If another thread was faster, its handle stays and this one closes.
    OWN_SPACE.call_once(|| space);
    Ok(value)
}

/// What an unmapped range becomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Afterward {
    Free,
    /// A reservation, in which the kernel chooses no address.
    Reserved,
}

/// An address space the program can read or change through its handle.
#[derive(Debug)]
pub struct AddressSpace(Handle);

impl AddressSpace {
    pub(crate) const fn adopt(handle: Handle) -> Self {
        Self(handle)
    }

    /// Converts an owned handle into an [`AddressSpace`] wrapper without
    /// querying the kernel.
    ///
    /// Transfers the handle once. If the handle refers to another object kind,
    /// subsequent address-space calls return `WrongKind`.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if the owner is empty.
    pub fn from_owned(handle: crate::OwnedHandle) -> Result<Self, AxiomError> {
        handle.into_handle().map(Self::adopt)
    }

    /// Hands this address space handle to an [`OwnedHandle`](crate::OwnedHandle)
    /// for transfer.
    pub fn into_owned(self) -> crate::OwnedHandle {
        let handle = self.0;
        core::mem::forget(self);
        crate::OwnedHandle::adopt(handle)
    }

    /// Borrows the handle to this space.
    pub const fn as_handle(&self) -> Handle {
        self.0
    }

    /// # Errors
    ///
    /// `OutOfMemory` if the program has no free handle slot.
    pub fn own() -> Result<Self, AxiomError> {
        syscall(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .and_then(handle_from)
            .map(Self::adopt)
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

    /// Gives every page in `length` bytes at `start` these permissions. The
    /// range can be part of a mapping or cover several. When this returns, no
    /// thread can use the old permissions, and code in the range can run.
    ///
    /// # Safety
    ///
    /// Nothing uses that memory from now on in a way that the permissions do
    /// not allow. A page without write has no `&mut` to it, and a page without
    /// read no reference at all. If the pages become executable, their bytes
    /// are code that may run.
    ///
    /// # Errors
    ///
    /// `InvalidArgument`, `NotFound` if a page of the range is not mapped,
    /// `AccessDenied` for permissions above the maximum of a mapping, or
    /// `OutOfMemory`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub unsafe fn protect(
        &self,
        start: u64,
        length: u64,
        permissions: Permissions,
    ) -> Result<(), AxiomError> {
        syscall(
            syscall::ADDRESS_SPACE_PROTECT,
            [raw(self.0), start, length, u64::from(permissions.bits()), 0],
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
