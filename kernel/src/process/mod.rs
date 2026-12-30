//! User processes: `spawn`, `wait`, and `close`, with the kernel or a user
//! process as parent.
//!
//! A process owns one address space, one thread, and a private handle table
//! that holds only what its parent delegated into it. A user parent reaches
//! this through the `spawn` and `wait` syscalls (`syscall::process`); the
//! handle it gets back holds only READ and cannot be passed on, so closing
//! it (or the parent's destruction) kills the child. `start` hands its thread
//! to the scheduler. `try_wait` reaps a finished thread without blocking,
//! for kernel tasks that must stay responsive; `wait` lets user threads run
//! until the child finishes. The exit status stays available until the
//! process handle is closed, which also removes a still-running thread from
//! the scheduler (kill).

use core::sync::atomic::{AtomicU64, Ordering};

use abi::process::{ExitStatus, MAX_ARGS, MAX_GRANTS, PROCESS_RIGHTS};
use abi::version::{self, Version};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use elf_check::LoadPlan;
use handle_table::{Access, HandleTable};
use object_arena::{Arena, ObjectId};

use crate::arch::user::{UserEntry, UserFault};
use crate::objects::address_space::{self, AddressSpace};
use crate::objects::{
    self, Delegation, HandleRef, Object, Process, ProcessState, Thread, arena_error,
};
use crate::scheduler::{self, NewThread, ThreadState};
use crate::{ipc, memory::Pages};
use loader::LoadError;

pub(crate) mod loader;
pub(crate) mod services;
pub(crate) mod usermode;

/// How a user program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserReturn {
    /// The program called `exit(code)`.
    Exited(u64),
    /// The program faulted and was terminated.
    Fault(UserFault),
}

impl UserReturn {
    /// The ABI record `wait` reports.
    pub(crate) const fn status(self) -> ExitStatus {
        match self {
            Self::Exited(code) => ExitStatus::Exited(code),
            Self::Fault(fault) => fault.wait_status(),
        }
    }
}

/// Rights on the kernel's handle to a spawned process: what a parent gets,
/// plus ADMIN to configure the process and delegate into it.
const KERNEL_PROCESS_RIGHTS: Rights = PROCESS_RIGHTS.union(Rights::ADMIN);
/// Rights on a kernel handle to a process's thread.
#[cfg(feature = "qemu-test")]
const THREAD_RIGHTS: Rights = Rights::READ;

/// The object arena, as every process operation borrows it.
type ObjectArena = Arena<Object, { objects::OBJECT_CAPACITY }>;
/// A process's own handle table.
type ProcessHandles = HandleTable<ObjectId, { objects::PROCESS_HANDLES }>;

/// What to load into a new process.
#[derive(Clone, Copy)]
pub(crate) enum ProgramImage<'a> {
    /// A static ELF, validated before anything is allocated (U11).
    Elf(&'a [u8]),
    /// The embedded test programs (test kernels only).
    #[cfg(feature = "qemu-test")]
    Embedded,
}

/// A program image that passed validation, so mapping it cannot be refused
/// for its contents.
#[cfg_attr(
    feature = "qemu-test",
    expect(
        clippy::large_enum_variant,
        reason = "a short-lived stack value; the small variant exists only in test kernels"
    )
)]
enum ValidatedImage<'a> {
    Elf {
        bytes: &'a [u8],
        plan: LoadPlan,
    },
    #[cfg(feature = "qemu-test")]
    Embedded,
}

impl<'a> ValidatedImage<'a> {
    fn new(image: ProgramImage<'a>) -> Result<Self, LoadError> {
        match image {
            ProgramImage::Elf(bytes) => {
                let plan = loader::check(bytes)?;
                Ok(Self::Elf { bytes, plan })
            }
            #[cfg(feature = "qemu-test")]
            ProgramImage::Embedded => Ok(Self::Embedded),
        }
    }

    /// Maps the program into the address space `space` and returns its entry
    /// point.
    fn map(&self, space: ObjectId) -> Result<u64, LoadError> {
        match self {
            Self::Elf { bytes, plan } => {
                loader::map_segments(space, bytes, plan)?;
                Ok(plan.entry)
            }
            #[cfg(feature = "qemu-test")]
            Self::Embedded => Ok(usermode::map_embedded(space)?),
        }
    }

    /// The ABI version the program was built for. A program without a note is
    /// a 1.0 program, and so are the embedded test programs.
    fn version(&self) -> Version {
        match self {
            Self::Elf { plan, .. } => plan.abi_note.unwrap_or(version::LEGACY),
            #[cfg(feature = "qemu-test")]
            Self::Embedded => version::LEGACY,
        }
    }
}

/// Where a new process's grants come from: the kernel's own table, or the
/// handle table of the user process calling `spawn`.
#[derive(Clone, Copy)]
pub(crate) enum GrantSource {
    Kernel,
    /// Kernel grants with one existing reader moved into a boot service.
    BootService {
        reader: Handle,
    },
    Process(ObjectId),
}

/// What `create` builds a process from.
pub(crate) struct NewProcess<'a> {
    pub image: ProgramImage<'a>,
    /// Argument bytes for the program (`r8`, `r9`).
    pub args: &'a [u8],
    pub source: GrantSource,
    /// Handles to delegate from `source`, each with the rights to grant.
    pub grants: &'a [(Handle, Rights)],
}

/// What is created before the process object owns it; given back on drop
/// unless disarmed. Dropped without the `OBJECTS` lock.
struct Partial {
    space: Option<ObjectId>,
    kernel_stack: Option<usize>,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(space) = self.space.take() {
            objects::release(&[space]);
        }
        if let Some(slot) = self.kernel_stack.take() {
            usermode::free_kernel_stack(slot);
        }
    }
}

/// Creates a process from `image`, delegating each `(handle, rights)` grant
/// from the kernel's table into its handle table (the source handle needs
/// `DUPLICATE` and every granted right; H4), and returns the kernel's handle
/// to it. The i-th granted handle is the program's i-th entry argument. The
/// process does not run until `start` (or `wait`).
#[cfg(feature = "qemu-test")]
pub(crate) fn spawn(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
) -> Result<Handle, LoadError> {
    spawn_with_args(image, grants, &[])
}

/// `spawn`, with argument bytes for the program (entry arguments five and six).
pub(crate) fn spawn_with_args(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
    args: &[u8],
) -> Result<Handle, LoadError> {
    spawn_kernel(image, args, (GrantSource::Kernel, grants))
}

fn spawn_kernel(
    image: ProgramImage<'_>,
    args: &[u8],
    (source, grants): (GrantSource, &[(Handle, Rights)]),
) -> Result<Handle, LoadError> {
    let id = create(NewProcess {
        image,
        args,
        source,
        grants,
    })?;

    let inserted = objects::with_objects(|_, kernel| {
        kernel.insert(Access::new(ObjectKind::Process, KERNEL_PROCESS_RIGHTS), id)
    });
    inserted.map_err(|error| {
        objects::release(&[id]);
        LoadError::Map(error)
    })
}

/// Labels share one counter. Zero is reserved for the kernel. Once the
/// counter reaches zero again, no further label can be issued.
static NEXT_LABEL: AtomicU64 = AtomicU64::new(1);

fn new_label() -> Result<u64, AxiomError> {
    NEXT_LABEL
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |label| {
            (label != 0).then(|| label.wrapping_add(1))
        })
        .map_err(|_| AxiomError::OutOfMemory)
}

/// Builds a process and returns its id, holding one reference that the
/// caller must store in a handle table or release. Validates the image
/// before allocating anything (U11); every failure undoes what was built.
pub(crate) fn create(request: NewProcess<'_>) -> Result<ObjectId, LoadError> {
    let NewProcess {
        image,
        args,
        source,
        grants,
    } = request;
    if grants.len() > MAX_GRANTS || args.len() > MAX_ARGS {
        return Err(LoadError::Map(AxiomError::InvalidArgument));
    }

    let image = ValidatedImage::new(image)?;
    let process_label = new_label().map_err(LoadError::Map)?;
    let thread_label = new_label().map_err(LoadError::Map)?;

    let kernel_stack = usermode::allocate_kernel_stack()?;
    let mut partial = Partial {
        space: None,
        kernel_stack: Some(kernel_stack),
    };
    let space = address_space::create()?;
    partial.space = Some(space);

    let entry = image.map(space)?;
    let args_address = usermode::map_stack(space, args)?;

    let mut undo = Undo::new();
    let result = objects::with_objects(|arena, kernel| {
        let mut registration = Registration {
            arena,
            kernel,
            source,
            undo: &mut undo,
        };

        let mut handles = ProcessHandles::new();
        let mut registers = [0, 0, 0, 0, args_address, args.len() as u64];
        for (&grant, register) in grants.iter().zip(registers.iter_mut()) {
            let handle = registration.delegate(grant, &mut handles)?;
            *register = u64::from(handle.to_raw());
        }

        let thread = registration.insert(Object::Thread(Thread {
            entry,
            stack_top: args_address,
            args: registers,
            kernel_stack,
            building: None,
            label: thread_label,
            call: None,
        }))?;
        partial.kernel_stack = None;

        let process = registration.insert(Object::Process(Process {
            handles,
            address_space: space,
            thread,
            kernel_stack,
            state: ProcessState::Ready,
            version: image.version(),
            label: process_label,
        }))?;
        partial.space = None;
        Ok(process)
    });

    result.map_err(|error| {
        for reference in undo.refs.into_iter().rev().flatten() {
            objects::release_handle(reference);
        }
        LoadError::Map(error)
    })
}

/// Ids whose references must be released if `create` fails midway: each
/// grant, the thread, and the process.
struct Undo {
    refs: [Option<HandleRef>; MAX_GRANTS + 2],
    count: usize,
}

impl Undo {
    fn new() -> Self {
        Self {
            refs: [None; MAX_GRANTS + 2],
            count: 0,
        }
    }

    fn push(&mut self, reference: HandleRef) {
        let Some(slot) = self.refs.get_mut(self.count) else {
            panic!("process creation rollback list full");
        };
        *slot = Some(reference);
        self.count += 1;
    }
}

/// The objects `create` registers for a new process, under the `OBJECTS`
/// lock. Each reference taken is recorded in `undo`.
struct Registration<'a> {
    arena: &'a mut ObjectArena,
    kernel: &'a mut HandleTable<ObjectId, { objects::CAPACITY }>,
    source: GrantSource,
    undo: &'a mut Undo,
}

impl Registration<'_> {
    fn insert(&mut self, object: Object) -> Result<ObjectId, AxiomError> {
        let id = self.arena.insert(object).map_err(arena_error)?;
        self.undo.push(HandleRef::new(id, Rights::NONE));
        Ok(id)
    }

    /// Delegates `grant` from the source's table into `destination`.
    fn delegate(
        &mut self,
        grant: (Handle, Rights),
        destination: &mut ProcessHandles,
    ) -> Result<Handle, AxiomError> {
        let (handle, rights) = grant;
        let delegated = match self.source {
            GrantSource::BootService { reader } if handle == reader => {
                let access = Access::new(ObjectKind::Channel, rights);
                let (kind, held, id) = self.kernel.resolve(handle)?;
                if kind != access.kind || held != rights {
                    return Err(AxiomError::AccessDenied);
                }

                let target = destination.insert(access, id)?;
                // The same reader reference now belongs to the new table.
                self.kernel.close(handle)?;
                target
            }
            GrantSource::Kernel | GrantSource::BootService { .. } => {
                let delegation = Delegation {
                    table: self.kernel,
                    source: handle,
                    rights,
                };
                objects::delegate(self.arena, delegation, destination)?
            }
            GrantSource::Process(parent) => {
                let version = version(self.arena, parent)?;
                with_handles_taken(self.arena, parent, |arena, table| {
                    let resolved = resolve_spawn_grant(table, version, grant)?;
                    objects::delegate_resolved(arena, resolved, destination)
                })?
            }
        };
        let (_, rights, id) = destination.resolve(delegated)?;
        self.undo.push(HandleRef::new(id, rights));
        Ok(delegated)
    }
}

/// Runs `f` with the arena and the handle table of the process `id`, which
/// is taken out of the arena while `f` runs so `f` can borrow the arena for
/// new references, and put back afterwards.
fn with_handles_taken<R>(
    arena: &mut ObjectArena,
    id: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    let mut handles = core::mem::take(&mut process_mut(arena, id)?.handles);
    let result = f(arena, &mut handles);
    if let Ok(process) = process_mut(arena, id) {
        process.handles = handles;
    }
    result
}

fn process_ref(arena: &ObjectArena, id: ObjectId) -> Result<&Process, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_process()
}

fn process_mut(arena: &mut ObjectArena, id: ObjectId) -> Result<&mut Process, AxiomError> {
    arena.get_mut(id).map_err(arena_error)?.as_process_mut()
}

fn thread_ref(arena: &ObjectArena, id: ObjectId) -> Result<&Thread, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_thread()
}

fn thread_mut(arena: &mut ObjectArena, id: ObjectId) -> Result<&mut Thread, AxiomError> {
    arena.get_mut(id).map_err(arena_error)?.as_thread_mut()
}

fn space_ref(arena: &ObjectArena, id: ObjectId) -> Result<&AddressSpace, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_address_space()
}

/// The address space of the process `id`.
pub(crate) fn address_space(
    arena: &ObjectArena,
    id: ObjectId,
) -> Result<&AddressSpace, AxiomError> {
    space_ref(arena, address_space_id(arena, id)?)
}

/// The address space object of the process `id`, which holds the reference.
pub(crate) fn address_space_id(arena: &ObjectArena, id: ObjectId) -> Result<ObjectId, AxiomError> {
    Ok(process_ref(arena, id)?.address_space)
}

/// The ABI version the program of the process `id` was built for.
pub(crate) fn version(arena: &ObjectArena, id: ObjectId) -> Result<Version, AxiomError> {
    Ok(process_ref(arena, id)?.version)
}

/// Releases new channel handles when a process ends, even if its process
/// object is still held elsewhere. Old channels keep their old lifetime.
pub(crate) fn close_ended_channels(process_id: ObjectId) {
    let mut refs = [None; objects::PROCESS_HANDLES];
    objects::with_objects(|arena, _| {
        let Ok(process) = process_mut(arena, process_id) else {
            // A process destroyed before this cleanup already closed its table.
            return;
        };
        let mut handles = core::mem::take(&mut process.handles);
        let mut refs = refs.iter_mut();
        handles.close_matching(
            |_, id| ipc::endpoint(arena, id).is_some_and(ipc::Endpoint::is_native),
            |access, id| {
                if let Some(slot) = refs.next() {
                    *slot = Some(HandleRef::new(id, access.rights));
                }
            },
        );
        if let Ok(process) = process_mut(arena, process_id) {
            process.handles = handles;
        }
    });
    for reference in refs.into_iter().flatten() {
        objects::release_handle(reference);
    }
}

/// The rights of a copy after the named rights have been validated. The
/// compatibility rule in ADR 0046 can only preserve an existing right.
pub(crate) const fn copied_rights(version: Version, source: Rights, named: Rights) -> Rights {
    if !version.has_provisional_calls()
        && named.contains(Rights::DUPLICATE)
        && source.contains(Rights::TRANSFER)
    {
        return named.union(Rights::TRANSFER);
    }

    named
}

/// Checks a user spawn grant without taking a reference. The final grant
/// and the check before a page wait both follow this rule.
pub(crate) fn resolve_spawn_grant(
    table: &ProcessHandles,
    version: Version,
    grant: (Handle, Rights),
) -> Result<(Access, ObjectId), AxiomError> {
    let (handle, rights) = grant;
    let (kind, held, object) = table.resolve(handle)?;
    let required = Rights::DUPLICATE | Rights::TRANSFER | rights;
    if !held.contains(required) {
        return Err(AxiomError::AccessDenied);
    }
    check_can_leave(kind)?;

    Ok((
        Access::new(kind, copied_rights(version, held, rights)),
        object,
    ))
}

/// Only kinds whose outgoing references cannot form a cycle can travel.
/// Channel references also need the queue checks in X5.
pub(crate) const fn check_can_leave(kind: ObjectKind) -> Result<(), AxiomError> {
    match kind {
        ObjectKind::Channel
        | ObjectKind::Console
        | ObjectKind::MemoryRegion
        | ObjectKind::File
        | ObjectKind::Directory
        | ObjectKind::NetDevice => Ok(()),
        ObjectKind::Task | ObjectKind::Process | ObjectKind::Thread | ObjectKind::AddressSpace => {
            Err(AxiomError::Unsupported)
        }
    }
}

/// Gives `pages` to the thread of the running process `id`, which is about to
/// give up the CPU and can be ended there.
pub(crate) fn keep_pages(id: ObjectId, pages: Pages) -> Result<(), AxiomError> {
    // Outside the hold, so a failure frees them after it (O3).
    let mut pages = Some(pages);
    objects::with_objects(|arena, _| {
        let thread = process_ref(arena, id)?.thread;
        thread_mut(arena, thread)?.building = pages.take();
        Ok(())
    })
}

/// Takes back what [`keep_pages`] stored.
pub(crate) fn take_pages(id: ObjectId) -> Result<Pages, AxiomError> {
    objects::with_objects(|arena, _| {
        let thread = process_ref(arena, id)?.thread;
        thread_mut(arena, thread)?
            .building
            .take()
            .ok_or(AxiomError::Busy)
    })
}

/// Gives back a reference taken a moment ago, so it is not the last and
/// destroys nothing.
#[cfg(feature = "qemu-test")]
fn unretain(arena: &mut ObjectArena, id: ObjectId) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the reference was just taken, so releasing it cannot fail"
    )]
    let _ = arena.release(id);
}

/// Makes a process that has not run yet runnable. Needs READ on the process
/// handle. Starting a process that already started is `Busy`.
pub(crate) fn start(process: Handle) -> Result<(), AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, Rights::READ))?;
        start_locked(arena, id)
    })
}

/// `start`, closing the handle if starting fails. Returns the handle on
/// success.
pub(crate) fn start_owned(process: Handle) -> Result<Handle, LoadError> {
    if let Err(error) = start(process) {
        close_quietly(process);
        return Err(LoadError::Map(error));
    }
    Ok(process)
}

/// `start` under the `OBJECTS` lock; the scheduler lock is taken inside it
/// and never switches (S2).
pub(crate) fn start_locked(arena: &mut ObjectArena, id: ObjectId) -> Result<(), AxiomError> {
    let process = process_ref(arena, id)?;
    let (space, thread, state) = (process.address_space, process.thread, process.state);
    if state != ProcessState::Ready {
        return Err(AxiomError::Busy);
    }

    let root = space_ref(arena, space)?.root();
    let thread = thread_ref(arena, thread)?;
    let entry = UserEntry {
        instruction_pointer: thread.entry,
        stack_pointer: thread.stack_top,
        args: thread.args,
    };
    let kernel_stack = thread.kernel_stack;

    scheduler::start(NewThread {
        slot: kernel_stack,
        process: id,
        root,
        entry: &entry,
    })?;
    set_state(arena, id, ProcessState::Running)
}

/// Whether a child has finished, or the scheduler slot to wait on.
pub(crate) enum Poll {
    Done(UserReturn),
    Pending(usize),
}

/// What [`poll`] would find, without reaping the thread. For a process that
/// has been started, as every child of a user process is.
///
/// # Errors
///
/// `Busy` if the process has not been started.
pub(crate) fn peek(arena: &ObjectArena, id: ObjectId) -> Result<Poll, AxiomError> {
    let process = process_ref(arena, id)?;
    match process.state {
        ProcessState::Finished(result) => Ok(Poll::Done(result)),
        ProcessState::Ready => Err(AxiomError::Busy),
        ProcessState::Running => Ok(match scheduler::state(process.kernel_stack) {
            ThreadState::Finished(result) => Poll::Done(result),
            ThreadState::Free
            | ThreadState::Runnable
            | ThreadState::Running
            | ThreadState::Blocked(_) => Poll::Pending(process.kernel_stack),
        }),
    }
}

/// Reaps the process's thread if it has finished (starting it first if it
/// has not run yet). Runs under the `OBJECTS` lock; never switches (S2).
pub(crate) fn poll(arena: &mut ObjectArena, id: ObjectId) -> Result<Poll, AxiomError> {
    let process = process_ref(arena, id)?;
    let (state, kernel_stack) = (process.state, process.kernel_stack);
    match state {
        ProcessState::Finished(result) => Ok(Poll::Done(result)),
        ProcessState::Ready => start_locked(arena, id).map(|()| Poll::Pending(kernel_stack)),
        ProcessState::Running => match scheduler::reap(kernel_stack) {
            Some(result) => {
                set_state(arena, id, ProcessState::Finished(result))?;
                Ok(Poll::Done(result))
            }
            None => Ok(Poll::Pending(kernel_stack)),
        },
    }
}

/// The exit status if the process has finished, without blocking; starts
/// it first if it has not run yet. Needs READ on the process handle.
pub(crate) fn try_wait(process: Handle) -> Result<Option<UserReturn>, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, Rights::READ))?;
        Ok(match poll(arena, id)? {
            Poll::Done(result) => Some(result),
            Poll::Pending(_) => None,
        })
    })
}

/// Runs user threads until the process finishes (starting it first if it
/// has not run yet), and returns its exit status. For the kernel thread
/// only; no lock is held while other threads run (S2). Test kernels only:
/// the shell polls `try_wait`, and user programs use the `wait` syscall.
#[cfg(feature = "qemu-test")]
pub(crate) fn wait(process: Handle) -> Result<UserReturn, AxiomError> {
    loop {
        if let Some(result) = try_wait(process)? {
            return Ok(result);
        }
        scheduler::kernel_yield();
    }
}

/// The kernel stack slot (and scheduler slot) of the process's thread (test
/// kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn thread_slot(process: Handle) -> Result<usize, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(process_ref(arena, id)?.kernel_stack)
    })
}

fn set_state(arena: &mut ObjectArena, id: ObjectId, state: ProcessState) -> Result<(), AxiomError> {
    process_mut(arena, id)?.state = state;
    Ok(())
}

/// Closes the kernel's handle to a process; the last reference destroys it
/// and everything it owns.
pub(crate) fn close(process: Handle) -> Result<(), AxiomError> {
    objects::close_kernel_handle(process)
}

/// Closes a kernel handle on a cleanup path, where a failed close cannot be
/// acted on.
pub(crate) fn close_quietly(handle: Handle) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a failed close on a cleanup path cannot be acted on"
    )]
    let _ = close(handle);
}

/// Runs `f` on the process behind a kernel handle that holds `rights`.
#[cfg(feature = "qemu-test")]
fn with_process<R>(
    process: Handle,
    rights: Rights,
    f: impl FnOnce(
        &mut ObjectArena,
        &mut HandleTable<ObjectId, { objects::CAPACITY }>,
        ObjectId,
    ) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, rights))?;
        f(arena, kernel, id)
    })
}

/// Sets where a not-yet-run process starts and its first four entry arguments.
#[cfg(feature = "qemu-test")]
pub(crate) fn configure(process: Handle, entry: u64, args: [u64; 4]) -> Result<(), AxiomError> {
    let [a0, a1, a2, a3] = args;
    with_process(process, Rights::ADMIN, |arena, _, id| {
        let process = process_ref(arena, id)?;
        let (thread, state) = (process.thread, process.state);
        if state != ProcessState::Ready {
            return Err(AxiomError::Busy);
        }

        let thread = thread_mut(arena, thread)?;
        thread.entry = entry;
        thread.args = [a0, a1, a2, a3, 0, 0];
        Ok(())
    })
}

/// Delegates the kernel handle `source` into the process's table.
#[cfg(feature = "qemu-test")]
pub(crate) fn delegate_into(
    process: Handle,
    source: Handle,
    rights: Rights,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, id| {
        with_handles_taken(arena, id, |arena, handles| {
            let delegation = Delegation {
                table: kernel,
                source,
                rights,
            };
            objects::delegate(arena, delegation, handles)
        })
    })
}

/// The kind and rights of each handle a child was started with, read from
/// its entry registers, and how many handles its table holds (test
/// kernels). `child` is a handle in `parent`'s own table.
#[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
pub(crate) fn child_grants(
    parent: Handle,
    child: Handle,
) -> Result<(alloc::vec::Vec<(ObjectKind, Rights)>, usize), AxiomError> {
    with_process(parent, Rights::READ, |arena, _, id| {
        let child = process_ref(arena, id)?
            .handles
            .get(child, Access::new(ObjectKind::Process, Rights::READ))?;
        let process = process_ref(arena, child)?;
        let thread = thread_ref(arena, process.thread)?;

        let mut grants = alloc::vec::Vec::new();
        for &raw in thread.args.iter().take(MAX_GRANTS) {
            if raw != 0 {
                let handle =
                    Handle::from_raw(u32::try_from(raw).map_err(|_| AxiomError::InvalidHandle)?);
                let (kind, rights, _) = process.handles.resolve(handle)?;
                grants.push((kind, rights));
            }
        }
        Ok((grants, process.handles.stats().in_use))
    })
}

/// The process's address space object, which the process keeps alive.
#[cfg(feature = "qemu-test")]
pub(crate) fn address_space_object(process: Handle) -> Result<ObjectId, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        address_space_id(arena, id)
    })
}

/// Physical root of the process's address space.
#[cfg(feature = "qemu-test")]
pub(crate) fn address_space_root(process: Handle) -> Result<u64, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(address_space(arena, id)?.root())
    })
}

/// Makes a not-yet-run process one whose program was built for `version`.
#[cfg(feature = "qemu-test")]
pub(crate) fn set_version(process: Handle, version: Version) -> Result<(), AxiomError> {
    with_process(process, Rights::ADMIN, |arena, _, id| {
        process_mut(arena, id)?.version = version;
        Ok(())
    })
}

/// The ABI version of the process's program.
#[cfg(feature = "qemu-test")]
pub(crate) fn program_version(process: Handle) -> Result<Version, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| version(arena, id))
}

/// A new kernel handle to the process's thread (READ only; test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn thread_handle(process: Handle) -> Result<Handle, AxiomError> {
    with_process(process, Rights::READ, |arena, kernel, id| {
        let thread = process_ref(arena, id)?.thread;
        arena.retain(thread).map_err(arena_error)?;
        kernel
            .insert(Access::new(ObjectKind::Thread, THREAD_RIGHTS), thread)
            .inspect_err(|_| unretain(arena, thread))
    })
}

/// The arena id behind a kernel handle (test kernels, for stale-id checks).
#[cfg(feature = "qemu-test")]
pub(crate) fn object_id(handle: Handle) -> Result<ObjectId, AxiomError> {
    objects::with_objects(|_, kernel| Ok(kernel.resolve(handle)?.2))
}

/// Whether the arena id still names a live object (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn is_live(id: ObjectId) -> bool {
    objects::with_objects(|arena, _| arena.get(id).is_ok())
}

/// Closes a handle in the process's own table (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn close_in(process: Handle, handle: Handle) -> Result<(), AxiomError> {
    let (id, queue) = with_process(process, Rights::ADMIN, |arena, _, pid| {
        with_handles_taken(arena, pid, |arena, handles| {
            objects::close_handle(arena, handles, handle)
        })
    })?;
    objects::release_closed(id, queue);
    Ok(())
}

/// Inserts a handle with arbitrary kind and rights to the object behind the
/// kernel handle `source` into the process's table (test kernels: builds
/// wrong-kind handles).
#[cfg(feature = "qemu-test")]
pub(crate) fn grant_in(
    process: Handle,
    access: Access,
    source: Handle,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, pid| {
        let (_, _, object) = kernel.resolve(source)?;
        ipc::check_copy(arena, object, access.rights)?;
        arena.retain(object).map_err(arena_error)?;
        let inserted =
            process_mut(arena, pid).and_then(|process| process.handles.insert(access, object));
        if inserted.is_err() {
            unretain(arena, object);
        } else {
            ipc::add_copy(arena, object, access.rights);
        }
        inserted
    })
}
