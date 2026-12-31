//! Fixture tree, mapped guest layout and VM failure case for the probe.

use linux_core::files::{FixtureTree, NodeKind, TreeBuildError, TreeEntry};
use linux_core::guest_memory::GuestMemory;
use linux_core::memory::{
    ExecPolicy, InitialMappingRequest, MaxPermissions, MemoryLedger, MunmapRequest,
    NativePermissions, PageAddr, PageCount, PageSpan, ReservationKind, VmBudget, VmConfig,
    VmEffect, VmExecutor,
};
use linux_probe_fixture::{STACK, check_image};
use linux_recipe::{FixtureRecipe, RecipeEntryKind};
use linux_server::NativeVm;
use user_runtime::abi::AxiomError;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::user::PAGE_SIZE;

const MMAP_START: u64 = 0x2000_0000;
const MMAP_END: u64 = 0x3000_0000;

pub(super) fn tree(recipe: &FixtureRecipe, image: &[u8]) -> Result<FixtureTree, AxiomError> {
    let mut tree = FixtureTree::new().map_err(tree_error)?;
    for entry in &recipe.entries {
        let (kind, data) = match entry.kind {
            RecipeEntryKind::Dir => (NodeKind::Directory, &[][..]),
            RecipeEntryKind::File => (NodeKind::RegularFile, entry.contents.as_slice()),
            RecipeEntryKind::Exe => (NodeKind::RegularFile, image),
            RecipeEntryKind::Null => (NodeKind::NullDevice, &[][..]),
        };
        tree.add(TreeEntry {
            kind,
            path: entry.path.as_bytes(),
            mode: entry.mode,
            data,
        })
        .map_err(tree_error)?;
    }
    tree.set_cwd(recipe.cwd.as_bytes()).map_err(tree_error)?;
    Ok(tree)
}

fn tree_error(error: TreeBuildError) -> AxiomError {
    if error == TreeBuildError::OutOfMemory {
        AxiomError::OutOfMemory
    } else {
        AxiomError::InvalidImage
    }
}

pub(super) fn ledger(bytes: &[u8], info: AddressSpaceInfo) -> Result<MemoryLedger, AxiomError> {
    let image = check_image(bytes)?;
    let brk = image
        .segments()
        .map(|segment| segment.pages().1)
        .max()
        .ok_or(AxiomError::InvalidImage)?;
    let mmap_window = span(MMAP_START, MMAP_END)?;
    let mut ledger = MemoryLedger::new(VmConfig {
        bounds: span(info.lowest, info.end)?,
        mmap_window,
        brk_base: PageAddr::new(brk).ok_or(AxiomError::InvalidImage)?,
        brk_limit: mmap_window.start(),
        budget: VmBudget {
            max_ranges: 128,
            max_committed_pages: PageCount::new(1024),
            max_objects: 128,
            max_page_tables: 64,
        },
        exec_policy: ExecPolicy::RefuseAnonExec,
    })
    .map_err(|_| AxiomError::InvalidImage)?;

    for segment in image.segments() {
        let (start, end) = segment.pages();
        let (permissions, maximum) = match segment.permissions {
            elf_check::Permissions::Read => (NativePermissions::Read, MaxPermissions::Read),
            elf_check::Permissions::ReadWrite => {
                (NativePermissions::ReadWrite, MaxPermissions::ReadWrite)
            }
            elf_check::Permissions::ReadExecute => {
                (NativePermissions::ReadExecute, MaxPermissions::ReadExecute)
            }
        };
        ledger
            .record_initial_mapping(InitialMappingRequest {
                span: span(start, end)?,
                permissions,
                maximum,
            })
            .map_err(|_| AxiomError::InvalidImage)?;
    }
    ledger
        .record_initial_mapping(InitialMappingRequest {
            span: span(STACK.start, STACK.end)?,
            permissions: NativePermissions::ReadWrite,
            maximum: MaxPermissions::ReadWrite,
        })
        .map_err(|_| AxiomError::InvalidImage)?;
    ledger
        .record_initial_reservation(
            span(STACK.start - PAGE_SIZE, STACK.start)?,
            ReservationKind::FixedGuard,
        )
        .map_err(|_| AxiomError::InvalidImage)?;
    Ok(ledger)
}

pub(super) fn test_span() -> Option<PageSpan> {
    span(MMAP_START, MMAP_START + PAGE_SIZE).ok()
}

fn span(start: u64, end: u64) -> Result<PageSpan, AxiomError> {
    let start = PageAddr::new(start).ok_or(AxiomError::InvalidImage)?;
    let end = PageAddr::new(end).ok_or(AxiomError::InvalidImage)?;
    PageSpan::from_bounds(start, end).ok_or(AxiomError::InvalidImage)
}

/// Leaves a stale mapping for the Linux dispatcher to remove.
pub(super) fn break_ledger(
    ledger: &mut MemoryLedger,
    vm: &mut NativeVm,
    memory: &mut impl GuestMemory,
) -> Option<MunmapRequest> {
    let span = test_span()?;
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
