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
//!   interrupt, exception, or panic paths (H6). The release list lock
//!   precedes `OBJECTS`, `MEMORY`, and the console (A6).

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable, TableStats};
use object_arena::{Arena, ArenaError, ObjectId};
use spin::{Mutex, Once};

use crate::filesystem;
use crate::ipc::{self, Endpoint, NativeMessage, NativeQueue, QUEUE_REFERENCES};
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

/// A queue, including a detached queue, can release 32 children.
/// A process releases at most 19: 16 table slots shared with reply handles,
/// its thread and address space, and the call's endpoint.
/// The simple bound below counts the reply handles separately.
const RELEASE_CHILDREN: usize = QUEUE_REFERENCES;
const _: () = assert!(RELEASE_CHILDREN >= PROCESS_HANDLES + 3 + abi::channel::MESSAGE_HANDLES);

/// Conservative depth-first bound of 302 pending references. The simple
/// count allows 32 initial references, up to eight processes adding 26
/// each, and a queue and nested endpoint adding 31 each (X5).
const RELEASE_BATCH: usize = QUEUE_REFERENCES
    + usermode::KERNEL_STACK_SLOTS * (PROCESS_HANDLES + 2 + abi::channel::MESSAGE_HANDLES)
    + 2 * (QUEUE_REFERENCES - 1);

/// An owning reference, including the rights to withdraw if it is a handle.
#[derive(Clone, Copy)]
pub(crate) struct HandleRef {
    id: ObjectId,
    rights: Rights,
}

impl HandleRef {
    pub(crate) const fn new(id: ObjectId, rights: Rights) -> Self {
        Self { id, rights }
    }

    const fn bare(id: ObjectId) -> Self {
        Self::new(id, Rights::NONE)
    }
}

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
    pub label: u64,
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
    pub label: u64,
    pub call: Option<alloc::boxed::Box<[ipc::calls::Call; 1]>>,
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
    ipc::check_copy(arena, object, access.rights)?;
    let handle = destination.insert(access, object)?;
    if let Err(error) = arena.retain(object) {
        undo_insert(destination, handle);
        return Err(arena_error(error));
    }

    ipc::add_copy(arena, object, access.rights);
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

/// Closes a table entry and withdraws its rights under the same lock.
pub(crate) fn close_handle<const N: usize>(
    arena: &mut ObjectArena,
    handles: &mut HandleTable<ObjectId, N>,
    handle: Handle,
) -> Result<(ObjectId, Option<NativeQueue>), AxiomError> {
    let (_, rights, id) = handles.resolve(handle)?;
    handles.close(handle)?;
    let queue = ipc::remove_rights(arena, id, rights);
    Ok((id, queue))
}

/// Closes a handle in the kernel's table and releases its reference.
pub(crate) fn close_kernel_handle(handle: Handle) -> Result<(), AxiomError> {
    let (id, queue) = with_objects(|arena, handles| close_handle(arena, handles, handle))?;
    release_closed(id, queue);
    Ok(())
}

pub(crate) fn release_closed(id: ObjectId, queue: Option<NativeQueue>) {
    release(&[id]);
    if let Some(queue) = queue {
        release_queue(queue);
    }
}

/// Drops a queue detached from a surviving endpoint. Its references have
/// left the channel graph and still own their rights until released here.
pub(crate) fn release_queue(queue: NativeQueue) {
    if queue.is_empty() {
        return;
    }
    release_refs(
        queue
            .iter()
            .flat_map(NativeMessage::handles)
            .map(|transfer| transfer.reference()),
    );
}

/// A bounded stack of references waiting to be released.
struct ReleaseStack<const N: usize> {
    refs: [HandleRef; N],
    len: usize,
}

impl<const N: usize> ReleaseStack<N> {
    // Initialize in the caller's frame so debug code does not copy a
    // second release list across the guarded syscall stack.
    #[inline(always)]
    const fn new() -> Self {
        Self {
            refs: [HandleRef::bare(ObjectId::from_raw(0)); N],
            len: 0,
        }
    }

    fn push(&mut self, reference: HandleRef) {
        let Some(slot) = self.refs.get_mut(self.len) else {
            panic!("object release batch full");
        };

        *slot = reference;
        self.len += 1;
    }

    fn pop(&mut self) -> Option<HandleRef> {
        let top = self.len.checked_sub(1)?;
        self.len = top;
        self.refs.get(top).copied()
    }

    fn iter(&self) -> impl Iterator<Item = HandleRef> {
        self.refs.iter().take(self.len).copied()
    }
}

// The pending chain is too large to keep beside a debug syscall's locals
// and object finalizers on a 16 KiB kernel stack. A chain never yields.
// Address space finalization releases only memory objects and uses the
// leaf path, which does not take this lock.
static PENDING_RELEASES: Mutex<ReleaseStack<RELEASE_BATCH>> = Mutex::new(ReleaseStack::new());

/// Drops owning references that did not carry channel rights. A leaf can
/// be destroyed directly, including memory released by an address space
/// that is already being finalized.
pub(crate) fn release(ids: &[ObjectId]) {
    for &id in ids.iter().rev() {
        release_handle(HandleRef::bare(id));
    }
}

pub(crate) fn release_handle(HandleRef { id, rights }: HandleRef) {
    let (object, queue) = detach(id, rights);
    if let Some(object) = object {
        match object {
            Object::Process(_) | Object::Channel(_) => release_children(object),
            Object::Console
            | Object::KernelTask
            | Object::Heap
            | Object::Thread(_)
            | Object::AddressSpace(_)
            | Object::Memory(_)
            | Object::File(_)
            | Object::Directory(_)
            | Object::NetDevice => finalize(object, |_| panic!("leaf object owns a release list")),
        }
    }
    if let Some(queue) = queue {
        release_queue(queue);
    }
}

#[inline(never)]
fn release_children(object: Object) {
    let mut children = ReleaseStack::<RELEASE_CHILDREN>::new();
    finalize(object, |child| children.push(child));
    release_refs(children.iter());
}

fn detach(id: ObjectId, rights: Rights) -> (Option<Object>, Option<NativeQueue>) {
    let (result, queue) = with_objects(|arena, _| {
        let queue = ipc::remove_rights(arena, id, rights);
        (arena.release(id), queue)
    });
    let object = match result {
        Ok(object) => object,
        Err(error) => {
            console::write_fmt(format_args!(
                "objects: release of {id:?} failed: {error:?}\n"
            ));
            None
        }
    };
    (object, queue)
}

/// Drops owning references and their rights. Destruction work runs outside
/// `OBJECTS` (O3).
pub(crate) fn release_refs(refs: impl IntoIterator<Item = HandleRef>) {
    let mut pending = PENDING_RELEASES.lock();
    for reference in refs {
        pending.push(reference);
    }
    release_pending(&mut pending);
}

#[inline(never)]
fn release_pending(pending: &mut ReleaseStack<RELEASE_BATCH>) {
    while let Some(HandleRef { id, rights }) = pending.pop() {
        let (object, queue) = detach(id, rights);
        let mut children = ReleaseStack::<RELEASE_CHILDREN>::new();
        if let Some(object) = object {
            finalize(object, |child| children.push(child));
        }
        if let Some(queue) = queue {
            for transfer in queue.iter().flat_map(NativeMessage::handles) {
                children.push(transfer.reference());
            }
        }
        for child in children.iter() {
            pending.push(child);
        }
    }
}

/// Destroys an object that just lost its last reference, outside the lock.
/// Pushes the ids it held onto `children`.
fn finalize(object: Object, mut release: impl FnMut(HandleRef)) {
    match object {
        Object::Process(mut process) => {
            // Kill: a thread that is still scheduled never runs again (S5).
            // It runs neither now (the destroyer is running) nor later.
            scheduler::remove(process.kernel_stack);
            let call = with_objects(|arena, _| {
                ipc::calls::take(arena, process.thread, &mut process.handles)
            });
            if let Some(owner) = call {
                let [call] = owner.as_ref();
                for reference in call.references() {
                    release(reference);
                }
            }
            process.handles.close_matching(
                |_, _| true,
                |access, id| release(HandleRef::new(id, access.rights)),
            );
            release(HandleRef::bare(process.address_space));
            release(HandleRef::bare(process.thread));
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
        Object::Channel(endpoint) => ipc::finalize(endpoint, release),
        Object::Console | Object::KernelTask | Object::Heap | Object::NetDevice => {}
    }
}
