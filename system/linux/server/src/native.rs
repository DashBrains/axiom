use linux_core::guest_memory::{GuestCopyError, GuestMemory, MAX_GUEST_COPY};
use linux_core::lifecycle::Ticket;
use linux_core::memory::{
    GuestAddr, MaxPermissions, NativePermissions, PageSpan, VmEffect, VmExecError, VmExecutor,
};
use user_runtime::abi::AxiomError;
use user_runtime::abi::memory::{AddressSpaceInfo, MapRequest};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{FaultAddress, OwnedHandle, fault_memory_read, fault_memory_write};

/// Native implementation of the core guest-copy interface for one ticket.
pub struct TicketMemory<'a> {
    pub(crate) port: &'a OwnedHandle,
    pub(crate) ticket: Ticket,
    pub(crate) bounds: AddressSpaceInfo,
}

impl TicketMemory<'_> {
    fn checked(&self, address: GuestAddr, length: usize) -> Result<FaultAddress, GuestCopyError> {
        if length == 0 || length > MAX_GUEST_COPY {
            return Err(GuestCopyError::CopyBroken);
        }
        if address.raw() < self.bounds.lowest
            || address
                .checked_add(length as u64)
                .is_none_or(|end| end.raw() > self.bounds.end)
        {
            return Err(GuestCopyError::Refused);
        }
        Ok(FaultAddress {
            ticket: self.ticket.raw(),
            address: address.raw(),
        })
    }
}

impl GuestMemory for TicketMemory<'_> {
    fn copy_in(&mut self, address: GuestAddr, output: &mut [u8]) -> Result<(), GuestCopyError> {
        let remote = self.checked(address, output.len())?;
        fault_memory_read(self.port, remote, output).map_err(copy_error)
    }

    fn copy_out(&mut self, address: GuestAddr, input: &[u8]) -> Result<(), GuestCopyError> {
        let remote = self.checked(address, input.len())?;
        fault_memory_write(self.port, remote, input).map_err(copy_error)
    }
}

fn copy_error(error: AxiomError) -> GuestCopyError {
    if error == AxiomError::NotFound {
        GuestCopyError::TargetEnded
    } else if error == AxiomError::AccessDenied {
        GuestCopyError::Refused
    } else {
        GuestCopyError::CopyBroken
    }
}

/// Carries out memory ledger effects in the guest address space.
pub struct NativeVm {
    pub(crate) space: AddressSpace,
}

enum Placement {
    Free,
    Reserved,
}

struct Mapping {
    span: PageSpan,
    permissions: NativePermissions,
    maximum: MaxPermissions,
}

impl NativeVm {
    fn map(&self, mapping: Mapping, placement: Placement) -> Result<(), AxiomError> {
        let Mapping {
            span,
            permissions,
            maximum,
        } = mapping;
        let memory = OwnedHandle::adopt(memory::create(span.byte_len(), maximum.rights())?);
        let request = MapRequest {
            object: u64::from(memory.as_handle()?.to_raw()),
            address: span.start().raw(),
            length: span.byte_len(),
            permissions: permissions.to_abi().bits(),
            maximum: maximum.to_abi().bits(),
            ..MapRequest::default()
        };
        let mapped = match placement {
            Placement::Free => self.space.map(&request)?,
            Placement::Reserved => {
                // SAFETY: the ledger requests replacement only for its own
                // anonymous reservation while the only guest thread is stopped.
                unsafe { self.space.map_in_reserved(&request) }?
            }
        };
        exact_address(mapped, span.start().raw())
    }
}

impl VmExecutor for NativeVm {
    fn execute(&mut self, effect: VmEffect) -> Result<(), VmExecError> {
        let result = match effect {
            VmEffect::CreateAndMap {
                span,
                permissions,
                maximum,
            } => self.map(
                Mapping {
                    span,
                    permissions,
                    maximum,
                },
                Placement::Free,
            ),
            VmEffect::CreateAndMapInReserved {
                span,
                permissions,
                maximum,
            } => self.map(
                Mapping {
                    span,
                    permissions,
                    maximum,
                },
                Placement::Reserved,
            ),
            VmEffect::Reserve { span } => self
                .space
                .reserve(span.start().raw(), span.byte_len())
                .and_then(|mapped| exact_address(mapped, span.start().raw())),
            VmEffect::Unmap { span } | VmEffect::UnmapToReserved { span } => {
                let afterward = if matches!(effect, VmEffect::UnmapToReserved { .. }) {
                    Afterward::Reserved
                } else {
                    Afterward::Free
                };
                // SAFETY: no service references alias guest mappings, and the
                // guest cannot use these pages during the change.
                unsafe {
                    self.space
                        .unmap(span.start().raw(), span.byte_len(), afterward)
                }
            }
            VmEffect::Protect { span, permissions } => {
                // SAFETY: no service references alias guest mappings, and the
                // stopped guest uses the new permissions on resume.
                unsafe {
                    self.space
                        .protect(span.start().raw(), span.byte_len(), permissions.to_abi())
                }
            }
        };
        result.map_err(|error| {
            if self.space.info() == Err(AxiomError::NotFound) {
                VmExecError::TargetEnded
            } else {
                error.into()
            }
        })
    }
}

fn exact_address(actual: u64, requested: u64) -> Result<(), AxiomError> {
    if actual == requested {
        Ok(())
    } else {
        Err(AxiomError::InvalidArgument)
    }
}
