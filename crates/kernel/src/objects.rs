//! Kernel object registry: the handle table plus the bootstrap handles for
//! the objects that exist at boot.
//!
//! The table is used only from task context under its lock, never from
//! interrupt, exception, or panic paths (docs/invariants.md, H6). Handles are
//! opaque tokens validated by `handle-table`; the `KernelObject` references
//! they resolve to never leave the kernel.

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{HandleTable, TableStats};
use spin::{Mutex, Once};

/// Handle slots available to the kernel.
pub const CAPACITY: usize = 64;

/// Kernel-internal references stored in the handle table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelObject {
    Console,
    ShellTask,
    Heap,
}

static TABLE: Mutex<HandleTable<KernelObject, CAPACITY>> = Mutex::new(HandleTable::new());

/// Handles the kernel holds for its own objects, to delegate later.
#[allow(
    dead_code,
    reason = "only the console is delegated so far; tests read the others"
)]
pub struct BootHandles {
    pub console: Handle,
    pub shell: Handle,
    pub heap: Handle,
}

static BOOT_HANDLES: Once<BootHandles> = Once::new();

/// Registers the boot objects. Runs once, after memory and before the shell.
pub fn init() -> Result<(), AxiomError> {
    let mut table = TABLE.lock();
    if BOOT_HANDLES.get().is_some() {
        return Err(AxiomError::Busy);
    }
    let console = register(
        &mut table,
        ObjectKind::Console,
        Rights::READ | Rights::WRITE | Rights::DUPLICATE,
        KernelObject::Console,
    )?;
    let shell = register(
        &mut table,
        ObjectKind::Task,
        Rights::READ | Rights::ADMIN,
        KernelObject::ShellTask,
    )?;
    let heap = register(
        &mut table,
        ObjectKind::MemoryRegion,
        Rights::READ | Rights::WRITE,
        KernelObject::Heap,
    )?;
    BOOT_HANDLES.call_once(|| BootHandles {
        console,
        shell,
        heap,
    });
    Ok(())
}

/// Inserts an object and checks that its new handle resolves to it with
/// every granted right.
fn register(
    table: &mut HandleTable<KernelObject, CAPACITY>,
    kind: ObjectKind,
    rights: Rights,
    object: KernelObject,
) -> Result<Handle, AxiomError> {
    let handle = table.insert(kind, rights, object)?;
    if table.get(handle, kind, rights)? != object {
        return Err(AxiomError::InvalidHandle);
    }
    Ok(handle)
}

/// Delegates the kernel console into `destination` with `rights`, which must
/// be a subset of the console's rights (invariant H4).
pub fn delegate_console<const M: usize>(
    rights: Rights,
    destination: &mut HandleTable<KernelObject, M>,
) -> Result<Handle, AxiomError> {
    let table = TABLE.lock();
    let console = BOOT_HANDLES.get().ok_or(AxiomError::Busy)?.console;
    table.delegate_to(console, rights, destination)
}

/// The kernel's bootstrap handles, once `init` has run.
#[allow(dead_code, reason = "read by the user-negative test")]
pub fn boot_handles() -> Option<&'static BootHandles> {
    BOOT_HANDLES.get()
}

/// Table statistics (no indices, generations, or addresses).
pub fn stats() -> TableStats {
    TABLE.lock().stats()
}
