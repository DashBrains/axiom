//! Memory objects in the address space of the program.

use core::ptr;

use user_runtime::OwnedHandle;
use user_runtime::abi::AxiomError;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::memory::AddressSpace;

/// Maps the first `length` bytes of `object`, readable and writable, and returns their start.
/// The mapping stays until the program ends. It needs no handle.
pub(crate) fn map(object: &OwnedHandle, length: u64) -> Result<*mut u8, AxiomError> {
    let request = MapRequest {
        object: object.as_handle()?.to_raw().into(),
        length,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    // The handle to the address space is closed again. The driver needs no mapping later.
    let start = AddressSpace::own()?.map(&request)?;
    let start = usize::try_from(start).map_err(|_| AxiomError::InvalidArgument)?;

    Ok(ptr::with_exposed_provenance_mut(start))
}
