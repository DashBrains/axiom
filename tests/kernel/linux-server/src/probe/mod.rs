//! VM failure fixture for the owned probe.

use linux_core::guest_memory::GuestMemory;
use linux_core::memory::{
    InitialMappingRequest, MaxPermissions, MemoryLedger, MunmapRequest, NativePermissions,
    VmEffect, VmExecutor,
};
use linux_server::NativeVm;

pub(super) use linux_probe_fixture::test_span;

/// Leaves a stale mapping for the Linux dispatcher to remove.
pub(super) fn break_ledger(
    ledger: &mut MemoryLedger,
    vm: &mut NativeVm,
    memory: &mut impl GuestMemory,
) -> Option<MunmapRequest> {
    let span = test_span()?;
    vm.execute(VmEffect::Reserve { span }).ok()?;
    vm.execute(VmEffect::CreateAndMapInReserved {
        span,
        permissions: NativePermissions::ReadWrite,
        maximum: MaxPermissions::ReadWrite,
    })
    .ok()?;
    vm.execute(VmEffect::Unmap { span }).ok()?;

    vm.execute(VmEffect::CreateAndMap {
        span,
        permissions: NativePermissions::ReadWrite,
        maximum: MaxPermissions::ReadWrite,
    })
    .ok()?;
    let addr = span.start().as_guest_addr();
    vm.execute(VmEffect::UnmapToReserved { span }).ok()?;
    vm.execute(VmEffect::CreateAndMapInReserved {
        span,
        permissions: NativePermissions::ReadWrite,
        maximum: MaxPermissions::ReadWrite,
    })
    .ok()?;
    memory.copy_out(addr, b"vm").ok()?;
    vm.execute(VmEffect::Protect {
        span,
        permissions: NativePermissions::Read,
    })
    .ok()?;
    if memory.copy_out(addr, b"bad") != Err(linux_core::guest_memory::GuestCopyError::Refused) {
        return None;
    }
    let mut bytes = [0; 2];
    memory.copy_in(addr, &mut bytes).ok()?;
    if bytes != *b"vm" {
        return None;
    }

    ledger
        .record_initial_mapping(InitialMappingRequest {
            span,
            permissions: NativePermissions::Read,
            maximum: MaxPermissions::ReadWrite,
        })
        .ok()?;
    vm.execute(VmEffect::Unmap { span }).ok()?;
    Some(MunmapRequest {
        addr,
        length: span.byte_len(),
    })
}
