//! The recipe tree and guest address-space layout shared by the fixtures.

use elf_check::LinuxImage;
use linux_core::files::{FixtureTree, NodeKind, TreeBuildError, TreeEntry};
use linux_core::memory::{
    ExecPolicy, InitialMappingRequest, MaxPermissions, MemoryLedger, NativePermissions, PageAddr,
    PageCount, PageSpan, ReservationKind, VmBudget, VmConfig,
};
use linux_recipe::{FixtureRecipe, RecipeEntryKind};
use user_runtime::abi::AxiomError;
use user_runtime::abi::memory::AddressSpaceInfo;
use user_runtime::abi::user::PAGE_SIZE;

use crate::STACK;

const MMAP_START: u64 = 0x2000_0000;
const MMAP_END: u64 = 0x3000_0000;

/// Builds the read-only tree declared by the fixture recipe.
///
/// # Errors
///
/// Returns `OutOfMemory` on allocation failure or `InvalidImage` on an
/// inconsistent tree.
pub fn tree(recipe: &FixtureRecipe, image: &[u8]) -> Result<FixtureTree, AxiomError> {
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

/// Records the checked image segments, stack and guard in the guest ledger.
///
/// # Errors
///
/// Returns `InvalidImage` if the ranges conflict or exceed the fixture limits.
pub fn ledger(image: &LinuxImage<'_>, info: AddressSpaceInfo) -> Result<MemoryLedger, AxiomError> {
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

/// The first page of the anonymous mapping window used by VM failure tests.
pub fn test_span() -> Option<PageSpan> {
    span(MMAP_START, MMAP_START + PAGE_SIZE).ok()
}

fn span(start: u64, end: u64) -> Result<PageSpan, AxiomError> {
    let start = PageAddr::new(start).ok_or(AxiomError::InvalidImage)?;
    let end = PageAddr::new(end).ok_or(AxiomError::InvalidImage)?;
    PageSpan::from_bounds(start, end).ok_or(AxiomError::InvalidImage)
}
