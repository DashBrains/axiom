//! Creation and control of processes through handles (ADR 0063).

use abi::channel::{HandleTransfer, MESSAGE_HANDLES};
use abi::process::{ExitInfo, ProcessCreated, ProcessRequest};
use abi::{AxiomError, syscall as numbers};

use crate::memory::AddressSpace;
use crate::messages::{MessageTransfer, encode_transfers};
use crate::{OwnedHandle, address, address_mut, raw, syscall};

/// An empty process and the separate handle that can change its address space.
pub struct CreatedProcess {
    pub process: OwnedHandle,
    pub address_space: AddressSpace,
    /// Zero until the kernel provides an entry library.
    pub entry_library: u64,
}

/// Creates a stopped process. The last process handle closes it before it
/// starts, regardless of its flags.
///
/// # Errors
///
/// `InvalidArgument` for malformed fields, `AbiMismatch` for an unsupported
/// version, or `OutOfMemory` if the kernel or caller has no room.
pub fn process_create(request: &ProcessRequest) -> Result<CreatedProcess, AxiomError> {
    let request = request.encode();
    let mut result = [0; ProcessCreated::SIZE];
    syscall(
        numbers::PROCESS_CREATE,
        [address(&request), address_mut(&mut result), 0, 0, 0],
    )?;

    let created = ProcessCreated::decode(&result).ok_or(AxiomError::InvalidArgument)?;
    Ok(CreatedProcess {
        process: OwnedHandle::adopt(created.process),
        address_space: AddressSpace::adopt(created.address_space),
        entry_library: created.entry_library,
    })
}

/// Installs one to eight handles in a stopped process using `WRITE`. On
/// success, moved owners become empty and the first `transfers.len()` slots
/// of `installed` contain the handle values in the child's table, in order.
/// Pass these values to the child, for example in its start record.
///
/// # Errors
///
/// A short output slice or an invalid count returns `InvalidArgument`. The
/// kernel refuses lent handles, a target that has started or ended, and a
/// batch that does not fit. A failure leaves the owners and output intact.
pub fn process_install(
    process: &OwnedHandle,
    transfers: &mut [MessageTransfer<'_>],
    installed: &mut [u64],
) -> Result<(), AxiomError> {
    let target = process.as_handle()?;
    let installed = installed
        .get_mut(..transfers.len())
        .filter(|installed| !installed.is_empty())
        .ok_or(AxiomError::InvalidArgument)?;
    let mut records = [HandleTransfer::default(); MESSAGE_HANDLES];
    let records = encode_transfers(transfers, &mut records)?;
    syscall(
        numbers::PROCESS_INSTALL,
        [
            raw(target),
            address(records),
            records.len() as u64,
            address_mut(installed),
            0,
        ],
    )?;
    for transfer in transfers {
        transfer.sent();
    }
    Ok(())
}

/// Ends a process using `ADMIN`. Its threads and resources can still be in
/// teardown when this returns. Ending the caller never returns.
///
/// # Errors
///
/// `InvalidHandle` for a stale handle, `WrongKind` for another kind, or
/// `AccessDenied` without `ADMIN`.
pub fn process_end(process: &OwnedHandle) -> Result<(), AxiomError> {
    syscall(
        numbers::PROCESS_END,
        [raw(process.as_handle()?), 0, 0, 0, 0],
    )
    .map(|_| ())
}

/// Reads the result of a settled process using `READ`. Returns `Busy` while
/// the process can still run or has resources to release.
///
/// # Errors
///
/// `Busy` until settlement, `InvalidHandle` for a stale handle, `WrongKind`
/// for another kind, or `AccessDenied` without `READ`.
pub fn process_exit_info(process: &OwnedHandle) -> Result<ExitInfo, AxiomError> {
    let mut record = [0; ExitInfo::SIZE];
    syscall(
        numbers::PROCESS_EXIT_INFO,
        [raw(process.as_handle()?), address_mut(&mut record), 0, 0, 0],
    )?;
    ExitInfo::decode(&record).ok_or(AxiomError::InvalidArgument)
}
