//! Kernel objects (ADR 0007, ADR 0011): a reference-counted arena of objects,
//! the kernel's own handle table, and the bootstrap handles for the objects
//! that exist at boot.
//!
//! - **Identity:** handle tables (the kernel's, and each process's) store
//!   `ObjectId`s. Every stored id owns one arena reference, as does a
//!   process's reference to its address space and thread.
//! - **Destruction:** releasing the last reference destroys the object. That
//!   work (freeing an address space's frames, a thread's kernel stack, a
//!   process's handles, a file or directory's node pin, a channel
//!   endpoint's queued handles) runs after the `OBJECTS` lock is dropped
//!   (O3).
//! - **Context:** everything here runs in task or syscall context, never from
//!   interrupt, exception, or panic paths (H6). Lock order is `OBJECTS`, then
//!   `MEMORY`, then the console (A6).

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable, TableStats};
use object_arena::{Arena, ArenaError, ObjectId};
use spin::{Mutex, Once};

use crate::arch::ring3::UserReturn;
use crate::filesystem;
use crate::process::usermode;
use crate::{console, memory, scheduler};

/// Handle slots in the kernel's own table.
pub(crate) const CAPACITY: usize = 64;
/// Live objects at once.
pub(crate) const OBJECT_CAPACITY: usize = 64;
/// Handle slots in each process's table.
pub(crate) const PROCESS_HANDLES: usize = 16;
/// References one release chain can be holding at once: a process's
/// handles, address space, and thread, a child process's, and (M18) an
/// endpoint's queued handles plus those of an endpoint queued in it
/// (nesting is one level deep, ADR 0021).
const RELEASE_BATCH: usize =
    2 * PROCESS_HANDLES + 8 + 2 * abi::channel::QUEUE_MESSAGES * abi::channel::MAX_HANDLES;

/// A kernel object.
pub(crate) enum Object {
    Console,
    /// The kernel shell task.
    KernelTask,
    /// The kernel heap, as a memory region.
    Heap,
    Process(Process),
    Thread(Thread),
    AddressSpace(AddressSpace),
    /// An open-file description; it pins its node (ADR 0013).
    File(vfs::OpenFile),
    /// An open directory; it pins its node.
    Directory(vfs::NodeId),
    /// One end of a channel, with the messages sent to it (ADR 0020).
    Channel(crate::ipc::Endpoint),
    /// The network device (ADR 0022); the driver itself is
    /// `devices::net`'s.
    NetDevice,
}

impl Object {
    pub(crate) fn kind(&self) -> ObjectKind {
        match self {
            Self::Console => ObjectKind::Console,
            Self::KernelTask => ObjectKind::Task,
            Self::Heap => ObjectKind::MemoryRegion,
            Self::Process(_) => ObjectKind::Process,
            Self::Thread(_) => ObjectKind::Thread,
            Self::AddressSpace(_) => ObjectKind::AddressSpace,
            Self::File(_) => ObjectKind::File,
            Self::Directory(_) => ObjectKind::Directory,
            Self::Channel(_) => ObjectKind::Channel,
            Self::NetDevice => ObjectKind::NetDevice,
        }
    }
}

/// A user process: its own handle table, and one reference each to its
/// address space and thread.
pub(crate) struct Process {
    pub handles: HandleTable<ObjectId, PROCESS_HANDLES>,
    pub address_space: ObjectId,
    pub thread: ObjectId,
    /// Its thread's ring-0 stack slot, which is also its scheduler slot.
    pub kernel_stack: usize,
    pub state: ProcessState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessState {
    /// Created, not yet run.
    Ready,
    /// Its thread was handed to the scheduler and has not been reaped.
    Running,
    /// Its thread exited or was terminated by a fault.
    Finished(UserReturn),
}

/// A thread's entry state and ring-0 stack slot. Once started, its saved
/// kernel context lives on that stack and in the scheduler (ADR 0012).
pub(crate) struct Thread {
    pub entry: u64,
    pub stack_top: u64,
    /// Initial `rdi`..`rcx` (granted handles), `r8`/`r9` (arguments).
    pub args: [u64; 6],
    /// Slot in the ring-0 stack pool (`usermode::kernel_stack_top`).
    pub kernel_stack: usize,
}

/// A user address space: its level-4 table.
pub(crate) struct AddressSpace {
    pub root: u64,
}

struct Objects {
    arena: Arena<Object, OBJECT_CAPACITY>,
    kernel: HandleTable<ObjectId, CAPACITY>,
}

static OBJECTS: Mutex<Objects> = Mutex::new(Objects {
    arena: Arena::new(),
    kernel: HandleTable::new(),
});

/// Handles the kernel holds for its own objects, to delegate later.
#[allow(
    dead_code,
    reason = "only the console is delegated so far; tests read the others"
)]
pub(crate) struct BootHandles {
    pub console: Handle,
    pub shell: Handle,
    pub heap: Handle,
    /// The file system's root directory.
    pub root: Handle,
}

static BOOT_HANDLES: Once<BootHandles> = Once::new();

/// The kernel's handle to the network device object, once one is bound
/// (ADR 0022). Only the kernel holds it; it hands it out by delegation.
static NET_DEVICE: Once<Handle> = Once::new();

/// Registers the network device object, once, after `devices::init` bound
/// a device.
pub(crate) fn register_net_device() -> Result<Handle, AxiomError> {
    if let Some(handle) = NET_DEVICE.get() {
        return Ok(*handle);
    }
    let handle = register(
        &mut OBJECTS.lock(),
        Object::NetDevice,
        Rights::READ | Rights::WRITE | Rights::DUPLICATE,
    )?;
    Ok(*NET_DEVICE.call_once(|| handle))
}

/// The kernel's handle to the network device, if one is bound.
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub(crate) fn net_device() -> Option<Handle> {
    NET_DEVICE.get().copied()
}

pub(crate) fn arena_error(error: ArenaError) -> AxiomError {
    match error {
        ArenaError::Stale => AxiomError::InvalidHandle,
        ArenaError::Full | ArenaError::TooManyReferences => AxiomError::OutOfMemory,
    }
}

/// Registers the boot objects (the console, the shell task, the heap, and
/// the file system's root directory). Runs once, after memory and
/// `filesystem::init`, and before the shell.
pub(crate) fn init() -> Result<(), AxiomError> {
    let mut objects = OBJECTS.lock();
    if BOOT_HANDLES.get().is_some() {
        return Err(AxiomError::Busy);
    }
    let console = register(
        &mut objects,
        Object::Console,
        Rights::READ | Rights::WRITE | Rights::DUPLICATE,
    )?;
    let shell = register(
        &mut objects,
        Object::KernelTask,
        Rights::READ | Rights::ADMIN,
    )?;
    let heap = register(&mut objects, Object::Heap, Rights::READ | Rights::WRITE)?;
    let root = register(
        &mut objects,
        Object::Directory(filesystem::open_root()?),
        Rights::READ | Rights::WRITE | Rights::DUPLICATE,
    )?;
    BOOT_HANDLES.call_once(|| BootHandles {
        console,
        shell,
        heap,
        root,
    });
    Ok(())
}

/// Inserts a boot object into the arena and the kernel table, and checks
/// that its new handle resolves to it with every granted right.
fn register(objects: &mut Objects, object: Object, rights: Rights) -> Result<Handle, AxiomError> {
    let kind = object.kind();
    let id = objects.arena.insert(object).map_err(arena_error)?;
    let handle = objects.kernel.insert(Access::new(kind, rights), id)?;
    if objects.kernel.get(handle, Access::new(kind, rights))? != id {
        return Err(AxiomError::InvalidHandle);
    }
    Ok(handle)
}

/// The kernel's bootstrap handles, once `init` has run.
#[allow(dead_code, reason = "read by the user-negative test")]
pub(crate) fn boot_handles() -> Option<&'static BootHandles> {
    BOOT_HANDLES.get()
}

/// Kernel handle-table statistics and live objects per kind.
pub(crate) struct Stats {
    pub handles: TableStats,
    pub live_objects: usize,
    #[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
    live_by_kind: [usize; ObjectKind::ALL.len()],
}

impl Stats {
    #[cfg(feature = "qemu-test")]
    pub(crate) fn live(&self, kind: ObjectKind) -> usize {
        self.live_by_kind[kind.index()]
    }
}

/// References held on the object behind a kernel handle (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn references(handle: Handle) -> Result<u32, AxiomError> {
    let objects = OBJECTS.lock();
    let (_, _, id) = objects.kernel.resolve(handle)?;
    objects.arena.references(id).map_err(arena_error)
}

/// Statistics (no indices, generations, or addresses).
pub(crate) fn stats() -> Stats {
    let objects = OBJECTS.lock();
    let mut live_by_kind = [0; ObjectKind::ALL.len()];
    for (_, object) in objects.arena.iter() {
        live_by_kind[object.kind().index()] += 1;
    }
    Stats {
        handles: objects.kernel.stats(),
        live_objects: objects.arena.live(),
        live_by_kind,
    }
}

/// Runs `f` with the arena and the kernel table, under the `OBJECTS` lock.
/// Returns ids whose references `f` gave up, for `release` after the lock.
pub(crate) fn with_objects<R>(
    f: impl FnOnce(&mut Arena<Object, OBJECT_CAPACITY>, &mut HandleTable<ObjectId, CAPACITY>) -> R,
) -> R {
    let mut objects = OBJECTS.lock();
    let Objects { arena, kernel } = &mut *objects;
    f(arena, kernel)
}

/// Delegates `source` from `table` (the kernel's, or a parent process's)
/// into `destination` with `rights` (a subset of the source's; the source
/// must hold `DUPLICATE`), taking a new reference to the object (H4).
pub(crate) fn delegate<const N: usize, const M: usize>(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
    table: &HandleTable<ObjectId, N>,
    source: Handle,
    rights: Rights,
    destination: &mut HandleTable<ObjectId, M>,
) -> Result<Handle, AxiomError> {
    let (access, object) = table.attenuate(source, rights)?;
    let handle = destination.insert(access, object)?;
    if let Err(error) = arena.retain(object) {
        // Undo the insert; the reference was never taken.
        let _ = destination.close(handle);
        return Err(arena_error(error));
    }
    Ok(handle)
}

/// Closes a handle in the kernel's table and releases its reference.
pub(crate) fn close_kernel_handle(handle: Handle) -> Result<(), AxiomError> {
    let id = OBJECTS.lock().kernel.close(handle)?;
    release(&[id]);
    Ok(())
}

/// Drops one reference to each id, destroying objects whose last reference
/// goes, and following their references in turn (a process releases its
/// handles, address space, and thread). Runs without holding `OBJECTS`
/// across destruction work (O3).
pub(crate) fn release(ids: &[ObjectId]) {
    let mut pending = [None; RELEASE_BATCH];
    let mut count = 0;
    let push =
        |pending: &mut [Option<ObjectId>; RELEASE_BATCH], count: &mut usize, id| match pending
            .get_mut(*count)
        {
            Some(slot) => {
                *slot = Some(id);
                *count += 1;
            }
            None => console::write_fmt(format_args!(
                "objects: release batch full; leaking {id:?}\n"
            )),
        };
    for &id in ids {
        push(&mut pending, &mut count, id);
    }
    while let Some(index) = count.checked_sub(1) {
        count = index;
        let Some(id) = pending.get_mut(index).and_then(Option::take) else {
            continue;
        };
        let doomed = OBJECTS.lock().arena.release(id);
        match doomed {
            Ok(Some(object)) => {
                let mut children = [None; PROCESS_HANDLES + 2];
                let released = finalize(object, &mut children);
                for child in children.iter().take(released).flatten() {
                    push(&mut pending, &mut count, *child);
                }
            }
            Ok(None) => {}
            Err(error) => console::write_fmt(format_args!(
                "objects: release of {id:?} failed: {error:?}\n"
            )),
        }
    }
}

/// Destroys an object that just lost its last reference, outside the lock.
/// Writes the ids it held into `children` and returns how many.
fn finalize(object: Object, children: &mut [Option<ObjectId>; PROCESS_HANDLES + 2]) -> usize {
    let mut count = 0;
    match object {
        Object::Process(mut process) => {
            // Kill: a thread that is still scheduled never runs again (S5).
            // It runs neither now (the destroyer is running) nor later.
            scheduler::remove(process.kernel_stack);
            process.handles.close_all(|id| {
                if let Some(slot) = children.get_mut(count) {
                    *slot = Some(id);
                    count += 1;
                }
            });
            for id in [process.address_space, process.thread] {
                if let Some(slot) = children.get_mut(count) {
                    *slot = Some(id);
                    count += 1;
                }
            }
        }
        Object::AddressSpace(space) => {
            if let Err(error) = memory::destroy_address_space(space.root) {
                console::write_fmt(format_args!(
                    "objects: address space teardown failed: {error:?}\n"
                ));
            }
        }
        Object::Thread(thread) => usermode::free_kernel_stack(thread.kernel_stack),
        // The last handle to an open description or directory is gone:
        // unpin the node, which frees it if it has no name left. A
        // description that wrote syncs its volume (bounded block I/O; this
        // runs in thread context, never in an interrupt or exception).
        Object::File(file) => {
            if let Err(error) = filesystem::close_file(file.node(), file.written()) {
                console::write_fmt(format_args!("objects: sync on close failed: {error:?}\n"));
            }
        }
        Object::Directory(node) => filesystem::close(node),
        // The handles in undelivered messages go with it; the peer learns
        // it is gone.
        Object::Channel(endpoint) => crate::ipc::finalize(endpoint, |id| {
            if let Some(slot) = children.get_mut(count) {
                *slot = Some(id);
                count += 1;
            }
        }),
        Object::Console | Object::KernelTask | Object::Heap | Object::NetDevice => {}
    }
    count
}
