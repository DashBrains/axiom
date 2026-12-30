//! Kernel objects: a reference-counted arena of objects, the kernel's own
//! handle table, and the bootstrap handles for the objects that exist at
//! boot.
//!
//! - **Identity:** handle tables (the kernel's, and each process's) store
//!   `ObjectId`s. Every stored id owns one arena reference, as does a
//!   process's reference to its address space and thread.
//! - **Destruction:** releasing the last reference destroys the object. That
//!   work (freeing an address space's page tables, a memory object's frames,
//!   a thread's kernel stack, a process's handles, a file or directory's node pin, a channel
//!   endpoint's queued handles) runs after the `OBJECTS` lock is dropped
//!   (O3).
//! - **Context:** everything here runs in task or syscall context, never from
//!   interrupt, exception, or panic paths (H6). Lock order is `OBJECTS`, then
//!   `MEMORY`, then the console (A6).

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable, TableStats};
use object_arena::{Arena, ArenaError, ObjectId};
use spin::{Mutex, Once};

use crate::filesystem;
use crate::ipc::Endpoint;
use crate::memory::Pages;
use crate::process::UserReturn;
use crate::process::usermode;
use crate::{console, scheduler};
use abi::version::Version;
use address_space::AddressSpace;

pub(crate) mod address_space;

/// Handle slots in the kernel's own table.
pub(crate) const CAPACITY: usize = 64;
/// Live objects at once. Each program segment and stack is one, so a process
/// needs up to 12: itself, its thread, its address space, 8 segments, and its
/// stack.
pub(crate) const OBJECT_CAPACITY: usize = 128;
/// Handle slots in each process's table.
pub(crate) const PROCESS_HANDLES: usize = 16;
/// The arena that owns every kernel object.
pub(crate) type ObjectArena = Arena<Object, OBJECT_CAPACITY>;
/// A process's handle table.
pub(crate) type ProcessHandles = HandleTable<ObjectId, PROCESS_HANDLES>;

/// References one release chain can be holding at once: a process's
/// handles, address space, and thread, a child process's, and an
/// endpoint's queued handles plus those of an endpoint queued in it
/// (nesting is one level deep).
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
    /// A memory object: cleared pages, all committed (ADR 0045).
    Memory(Pages),
    /// An open-file description; it pins its node.
    File(vfs::OpenFile),
    /// An open directory; it pins its node.
    Directory(vfs::NodeId),
    /// One end of a channel, with the messages sent to it.
    Channel(Endpoint),
    /// The network device; the driver itself is `devices::net`'s.
    NetDevice,
}

impl Object {
    pub(crate) fn kind(&self) -> ObjectKind {
        match self {
            Self::Console => ObjectKind::Console,
            Self::KernelTask => ObjectKind::Task,
            Self::Heap | Self::Memory(_) => ObjectKind::MemoryRegion,
            Self::Process(_) => ObjectKind::Process,
            Self::Thread(_) => ObjectKind::Thread,
            Self::AddressSpace(_) => ObjectKind::AddressSpace,
            Self::File(_) => ObjectKind::File,
            Self::Directory(_) => ObjectKind::Directory,
            Self::Channel(_) => ObjectKind::Channel,
            Self::NetDevice => ObjectKind::NetDevice,
        }
    }

    /// Checks that this is the console.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_console(&self) -> Result<(), AxiomError> {
        let Self::Console = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(())
    }

    /// The process.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_process(&self) -> Result<&Process, AxiomError> {
        let Self::Process(process) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(process)
    }

    /// The process, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_process_mut(&mut self) -> Result<&mut Process, AxiomError> {
        let Self::Process(process) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(process)
    }

    /// The thread.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_thread(&self) -> Result<&Thread, AxiomError> {
        let Self::Thread(thread) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(thread)
    }

    /// The thread, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_thread_mut(&mut self) -> Result<&mut Thread, AxiomError> {
        let Self::Thread(thread) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(thread)
    }

    /// The address space.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_address_space(&self) -> Result<&AddressSpace, AxiomError> {
        let Self::AddressSpace(space) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(space)
    }

    /// The address space, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_address_space_mut(&mut self) -> Result<&mut AddressSpace, AxiomError> {
        let Self::AddressSpace(space) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(space)
    }

    /// The pages of a memory object.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object, the kernel heap included.
    pub(crate) fn as_memory(&self) -> Result<&Pages, AxiomError> {
        let Self::Memory(pages) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(pages)
    }

    /// The open-file description.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_file(&self) -> Result<&vfs::OpenFile, AxiomError> {
        let Self::File(file) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(file)
    }

    /// The open-file description, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_file_mut(&mut self) -> Result<&mut vfs::OpenFile, AxiomError> {
        let Self::File(file) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(file)
    }

    /// The node behind an open file or directory.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_node(&self) -> Result<vfs::NodeId, AxiomError> {
        match self {
            Self::File(file) => Ok(file.node()),
            Self::Directory(node) => Ok(*node),
            Self::Console
            | Self::KernelTask
            | Self::Heap
            | Self::Process(_)
            | Self::Thread(_)
            | Self::AddressSpace(_)
            | Self::Memory(_)
            | Self::Channel(_)
            | Self::NetDevice => Err(AxiomError::WrongKind),
        }
    }

    /// The channel endpoint.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_channel(&self) -> Result<&Endpoint, AxiomError> {
        let Self::Channel(endpoint) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(endpoint)
    }

    /// The channel endpoint, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_channel_mut(&mut self) -> Result<&mut Endpoint, AxiomError> {
        let Self::Channel(endpoint) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(endpoint)
    }
}

/// A user process: its own handle table, and one reference each to its
/// address space and thread.
pub(crate) struct Process {
    pub handles: HandleTable<ObjectId, PROCESS_HANDLES>,
    pub address_space: ObjectId,
    pub thread: ObjectId,
    /// Its thread's kernel stack slot, which is also its scheduler slot.
    pub kernel_stack: usize,
    pub state: ProcessState,
    /// The ABI version its program was built for, which decides the calls and
    /// the rights it can name.
    pub version: Version,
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

/// A thread's entry state and kernel stack slot. Once started, its saved
/// kernel context lives on that stack and in the scheduler.
pub(crate) struct Thread {
    pub entry: u64,
    pub stack_top: u64,
    /// The six entry arguments: four granted handles, then the program's
    /// argument bytes and their length.
    pub args: [u64; 6],
    /// Slot in the kernel stack pool (`usermode::kernel_stack_top`).
    pub kernel_stack: usize,
    /// The pages of an object that this thread is creating, while it gives up
    /// the CPU. They go with the thread if it is ended there.
    pub building: Option<Pages>,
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
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(
        dead_code,
        reason = "only the console is delegated so far; tests read the others"
    )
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
/// Only the kernel holds it; it hands it out by delegation.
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
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
    )?;
    Ok(*NET_DEVICE.call_once(|| handle))
}

/// The kernel's handle to the network device, if one is bound.
pub(crate) fn net_device() -> Option<Handle> {
    NET_DEVICE.get().copied()
}

pub(crate) fn arena_error(error: ArenaError) -> AxiomError {
    match error {
        ArenaError::Stale => AxiomError::InvalidHandle,
        ArenaError::Full | ArenaError::TooManyReferences => AxiomError::OutOfMemory,
    }
}

/// Stores a memory object that holds `pages`, with one reference. Without a
/// free slot the pages stay where they are, so the caller, who keeps them
/// outside the hold, frees them after it (O3).
///
/// # Errors
///
/// `OutOfMemory` if every slot is in use.
pub(crate) fn insert_memory(
    arena: &mut ObjectArena,
    pages: &mut Option<Pages>,
) -> Result<ObjectId, AxiomError> {
    let pages = pages
        .take_if(|_| arena.has_free_slot())
        .ok_or(AxiomError::OutOfMemory)?;
    arena.insert(Object::Memory(pages)).map_err(arena_error)
}

/// Whether anything holds the object lock (the hooks).
#[cfg(feature = "user-page-hooks")]
pub(crate) fn is_locked() -> bool {
    OBJECTS.is_locked()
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
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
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
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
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
pub(crate) fn boot_handles() -> Option<&'static BootHandles> {
    BOOT_HANDLES.get()
}

/// Kernel handle-table statistics and live objects per kind.
pub(crate) struct Stats {
    pub handles: TableStats,
    pub live_objects: usize,
    #[cfg_attr(
        not(feature = "qemu-test"),
        expect(dead_code, reason = "read by the test cases")
    )]
    live_by_kind: [usize; ObjectKind::ALL.len()],
}

impl Stats {
    #[cfg(feature = "qemu-test")]
    pub(crate) fn live(&self, kind: ObjectKind) -> usize {
        let counts = ObjectKind::ALL.iter().zip(&self.live_by_kind);
        for (counted, &count) in counts {
            if *counted == kind {
                return count;
            }
        }

        0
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
    for (count, kind) in live_by_kind.iter_mut().zip(ObjectKind::ALL) {
        *count = objects
            .arena
            .iter()
            .filter(|(_, object)| object.kind() == kind)
            .count();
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

/// A handle to delegate: `source` in `table` (the kernel's, or a parent
/// process's), attenuated to `rights`.
pub(crate) struct Delegation<'a, const N: usize> {
    pub table: &'a HandleTable<ObjectId, N>,
    pub source: Handle,
    pub rights: Rights,
}

/// Delegates a handle into `destination` with the delegation's rights (a
/// subset of the source's; the source must hold `DUPLICATE`), taking a new
/// reference to the object (H4).
pub(crate) fn delegate<const N: usize, const M: usize>(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
    delegation: Delegation<'_, N>,
    destination: &mut HandleTable<ObjectId, M>,
) -> Result<Handle, AxiomError> {
    let resolved = delegation
        .table
        .attenuate(delegation.source, delegation.rights)?;
    delegate_resolved(arena, resolved, destination)
}

/// Inserts the result of a checked delegation and takes its reference.
pub(crate) fn delegate_resolved<const N: usize>(
    arena: &mut ObjectArena,
    resolved: (Access, ObjectId),
    destination: &mut HandleTable<ObjectId, N>,
) -> Result<Handle, AxiomError> {
    let (access, object) = resolved;
    let handle = destination.insert(access, object)?;
    if let Err(error) = arena.retain(object) {
        undo_insert(destination, handle);
        return Err(arena_error(error));
    }

    Ok(handle)
}

/// Closes a handle that `insert` returned a moment ago, to undo it when a
/// later step fails. The handle cannot be stale, so a failure here breaks
/// the table's invariants and is only reported.
pub(crate) fn undo_insert<const N: usize>(handles: &mut HandleTable<ObjectId, N>, handle: Handle) {
    if let Err(error) = handles.close(handle) {
        console::write_fmt(format_args!(
            "objects: undoing a handle insert failed: {error:?}\n"
        ));
    }
}

/// Gives back a reference that was just taken or created, to undo it when a
/// later step fails. It drops an object whose last reference this was
/// without finalizing it, so the object must hold nothing to undo: an
/// endpoint with an empty queue, or a file whose pin the caller releases.
pub(crate) fn drop_reference(arena: &mut Arena<Object, OBJECT_CAPACITY>, id: ObjectId) {
    if let Err(error) = arena.release(id) {
        console::write_fmt(format_args!(
            "objects: giving back a reference to {id:?} failed: {error:?}\n"
        ));
    }
}

/// Closes a handle in the kernel's table and releases its reference.
pub(crate) fn close_kernel_handle(handle: Handle) -> Result<(), AxiomError> {
    let id = OBJECTS.lock().kernel.close(handle)?;
    release(&[id]);
    Ok(())
}

/// A bounded stack of ids waiting to be released. An id that does not fit
/// is reported and leaked.
struct IdStack<const N: usize> {
    ids: [Option<ObjectId>; N],
    len: usize,
}

impl<const N: usize> IdStack<N> {
    const fn new() -> Self {
        Self {
            ids: [None; N],
            len: 0,
        }
    }

    fn push(&mut self, id: ObjectId) {
        let Some(slot) = self.ids.get_mut(self.len) else {
            console::write_fmt(format_args!(
                "objects: release batch full; leaking {id:?}\n"
            ));
            return;
        };

        *slot = Some(id);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<ObjectId> {
        let top = self.len.checked_sub(1)?;
        self.len = top;
        self.ids.get_mut(top)?.take()
    }

    /// The ids in the order they were pushed.
    fn iter(&self) -> impl Iterator<Item = ObjectId> {
        self.ids.iter().take(self.len).flatten().copied()
    }
}

/// Drops one reference to each id, destroying objects whose last reference
/// goes, and following their references in turn (a process releases its
/// handles, address space, and thread). Runs without holding `OBJECTS`
/// across destruction work (O3).
pub(crate) fn release(ids: &[ObjectId]) {
    let mut pending = IdStack::<RELEASE_BATCH>::new();
    for &id in ids {
        pending.push(id);
    }

    while let Some(id) = pending.pop() {
        let doomed = OBJECTS.lock().arena.release(id);
        match doomed {
            Ok(Some(object)) => {
                let mut children = IdStack::new();
                finalize(object, &mut children);
                for child in children.iter() {
                    pending.push(child);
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
/// Pushes the ids it held onto `children`.
fn finalize(object: Object, children: &mut IdStack<{ PROCESS_HANDLES + 2 }>) {
    match object {
        Object::Process(mut process) => {
            // Kill: a thread that is still scheduled never runs again (S5).
            // It runs neither now (the destroyer is running) nor later.
            scheduler::remove(process.kernel_stack);
            process.handles.close_all(|id| children.push(id));
            children.push(process.address_space);
            children.push(process.thread);
        }
        Object::AddressSpace(space) => space.destroy(),
        // No mapping is left, because each owns a reference (F2).
        Object::Memory(pages) => drop(pages),
        Object::Thread(thread) => usermode::free_kernel_stack(thread.kernel_stack),
        // The last handle to an open description or directory is gone:
        // unpin the node, which frees it if it has no name left. A
        // description that wrote syncs its volume (bounded block I/O; this
        // runs in thread context, never in an interrupt or exception).
        Object::File(file) => {
            if let Err(error) = filesystem::close_file(&file) {
                console::write_fmt(format_args!("objects: sync on close failed: {error:?}\n"));
            }
        }
        Object::Directory(node) => filesystem::close(node),
        // The handles in undelivered messages go with it; the peer learns
        // it is gone.
        Object::Channel(endpoint) => crate::ipc::finalize(endpoint, |id| children.push(id)),
        Object::Console | Object::KernelTask | Object::Heap | Object::NetDevice => {}
    }
}
