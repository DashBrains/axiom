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

use abi::process::{MAX_ARGS, MAX_GRANTS, PROCESS_RIGHTS};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable};
use object_arena::ObjectId;

use crate::arch::ring3::{UserEntry, UserReturn};
use crate::objects::{self, AddressSpace, Object, Process, ProcessState, Thread, arena_error};
use crate::{memory, scheduler};
use loader::LoadError;

pub(crate) mod loader;
pub(crate) mod services;
pub(crate) mod usermode;

/// Rights on the kernel's handle to a spawned process: what a parent gets,
/// plus ADMIN to configure the process and delegate into it.
pub(crate) const KERNEL_PROCESS_RIGHTS: Rights = PROCESS_RIGHTS.union(Rights::ADMIN);
/// Rights on a kernel handle to a process's thread.
pub(crate) const THREAD_RIGHTS: Rights = Rights::READ;

/// What to load into a new process.
#[derive(Clone, Copy)]
pub(crate) enum ProgramImage<'a> {
    /// A static ELF, validated before anything is allocated (U11).
    Elf(&'a [u8]),
    /// The embedded test programs (test kernels only).
    #[cfg(feature = "qemu-test")]
    Embedded,
}

/// Resources created before the process object owns them; freed on drop
/// unless disarmed.
struct Partial {
    root: Option<u64>,
    kernel_stack: Option<usize>,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = memory::destroy_address_space(root);
        }
        if let Some(slot) = self.kernel_stack.take() {
            usermode::free_kernel_stack(slot);
        }
    }
}

/// Where a new process's grants come from: the kernel's own table, or the
/// handle table of the user process calling `spawn`.
#[derive(Clone, Copy)]
pub(crate) enum GrantSource {
    Kernel,
    Process(ObjectId),
}

/// Creates a process from `image`, delegating each `(handle, rights)` grant
/// from `source` into its handle table (the source handle needs
/// `DUPLICATE` and every granted right; H4), and returns the kernel's handle
/// to it. The i-th granted handle is passed to the program in the i-th
/// argument register (`rdi`, `rsi`, `rdx`, `rcx`). The process does not run
/// until `start` (or `wait`).
#[cfg(feature = "qemu-test")]
pub(crate) fn spawn(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
) -> Result<Handle, LoadError> {
    spawn_with_args(image, grants, &[])
}

/// `spawn`, with argument bytes for the program (`r8`, `r9`).
pub(crate) fn spawn_with_args(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
    args: &[u8],
) -> Result<Handle, LoadError> {
    let id = create(image, args, GrantSource::Kernel, grants)?;

    let inserted = objects::with_objects(|_, kernel| {
        kernel.insert(Access::new(ObjectKind::Process, KERNEL_PROCESS_RIGHTS), id)
    });
    inserted.map_err(|error| {
        objects::release(&[id]);
        LoadError::Map(error)
    })
}

/// Builds a process and returns its id, holding one reference that the
/// caller must store in a handle table or release. Validates the image
/// before allocating anything (U11); every failure undoes what was built.
pub(crate) fn create(
    image: ProgramImage<'_>,
    args: &[u8],
    source: GrantSource,
    grants: &[(Handle, Rights)],
) -> Result<ObjectId, LoadError> {
    if grants.len() > MAX_GRANTS || args.len() > MAX_ARGS {
        return Err(LoadError::Map(AxiomError::InvalidArgument));
    }

    let plan = match image {
        ProgramImage::Elf(bytes) => {
            Some(elf_check::validate(bytes, &loader::policy()).map_err(LoadError::Invalid)?)
        }
        #[cfg(feature = "qemu-test")]
        ProgramImage::Embedded => None,
    };

    let mut partial = Partial {
        root: None,
        kernel_stack: Some(usermode::allocate_kernel_stack()?),
    };
    let root = memory::create_address_space().map_err(AxiomError::from)?;
    partial.root = Some(root);

    let entry = match (image, plan) {
        (ProgramImage::Elf(bytes), Some(plan)) => {
            loader::map_segments(root, bytes, &plan)?;
            plan.entry
        }
        #[cfg(feature = "qemu-test")]
        (ProgramImage::Embedded, _) => usermode::map_embedded(root)?,
        _ => return Err(LoadError::Map(AxiomError::InvalidArgument)),
    };
    let args_address = usermode::map_stack(root, args)?;
    let kernel_stack = partial.kernel_stack.unwrap_or_default();

    let mut rollback = [None; MAX_GRANTS + 3];
    let result = objects::with_objects(|arena, kernel| {
        let mut undo = Undo {
            ids: &mut rollback,
            count: 0,
        };

        let space = arena
            .insert(Object::AddressSpace(AddressSpace { root }))
            .map_err(arena_error)?;
        // The address space object now owns the page tables.
        partial.root = None;
        undo.push(space);

        let mut handles = HandleTable::<ObjectId, { objects::PROCESS_HANDLES }>::new();
        let mut registers = [0, 0, 0, 0, args_address, args.len() as u64];
        for (&(from, rights), register) in grants.iter().zip(registers.iter_mut()) {
            let handle = delegate_from(arena, kernel, source, from, rights, &mut handles)?;
            let (_, _, id) = handles.resolve(handle)?;
            undo.push(id);
            *register = u64::from(handle.to_raw());
        }

        let thread = arena
            .insert(Object::Thread(Thread {
                entry,
                stack_top: args_address,
                args: registers,
                kernel_stack,
            }))
            .map_err(arena_error)?;
        partial.kernel_stack = None;
        undo.push(thread);

        let process = arena
            .insert(Object::Process(Process {
                handles,
                address_space: space,
                thread,
                kernel_stack,
                state: ProcessState::Ready,
            }))
            .map_err(arena_error)?;
        // The process now owns the references above.
        undo.reset();
        Ok::<ObjectId, AxiomError>(process)
    });

    match result {
        Ok(process) => Ok(process),
        Err(error) => {
            let ids: [ObjectId; MAX_GRANTS + 3] =
                rollback.map(|id| id.unwrap_or(ObjectId::from_raw(0)));
            let live = rollback.iter().filter(|id| id.is_some()).count();
            objects::release(&ids[..live]);
            Err(LoadError::Map(error))
        }
    }
}

/// Delegates `handle` from `source`'s table into `destination`.
fn delegate_from<const M: usize>(
    arena: &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
    kernel: &HandleTable<ObjectId, { objects::CAPACITY }>,
    source: GrantSource,
    handle: Handle,
    rights: Rights,
    destination: &mut HandleTable<ObjectId, M>,
) -> Result<Handle, AxiomError> {
    match source {
        GrantSource::Kernel => objects::delegate(arena, kernel, handle, rights, destination),
        GrantSource::Process(parent) => {
            // Take the parent's table out, so the arena can be borrowed for
            // the new reference, then put it back.
            let table = match arena.get_mut(parent).map_err(arena_error)? {
                Object::Process(process) => core::mem::take(&mut process.handles),
                _ => return Err(AxiomError::WrongKind),
            };
            let result = objects::delegate(arena, &table, handle, rights, destination);
            if let Ok(Object::Process(process)) = arena.get_mut(parent) {
                process.handles = table;
            }
            result
        }
    }
}

/// Ids whose references must be released if `create` fails midway.
struct Undo<'a> {
    ids: &'a mut [Option<ObjectId>; MAX_GRANTS + 3],
    count: usize,
}

impl Undo<'_> {
    fn push(&mut self, id: ObjectId) {
        if let Some(slot) = self.ids.get_mut(self.count) {
            *slot = Some(id);
            self.count += 1;
        }
    }

    fn reset(&mut self) {
        self.ids.fill(None);
        self.count = 0;
    }
}

/// Makes a process that has not run yet runnable. Needs READ on the process
/// handle. Starting a process that already started is `Busy`.
pub(crate) fn start(process: Handle) -> Result<(), AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, Rights::READ))?;
        start_locked(arena, id)
    })
}

/// `start` under the `OBJECTS` lock; the scheduler lock is taken inside it
/// and never switches (S2).
pub(crate) fn start_locked(
    arena: &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
    id: ObjectId,
) -> Result<(), AxiomError> {
    let (space, thread, state) = match arena.get(id).map_err(arena_error)? {
        Object::Process(process) => (process.address_space, process.thread, process.state),
        _ => return Err(AxiomError::WrongKind),
    };
    if state != ProcessState::Ready {
        return Err(AxiomError::Busy);
    }
    let root = match arena.get(space).map_err(arena_error)? {
        Object::AddressSpace(space) => space.root,
        _ => return Err(AxiomError::WrongKind),
    };
    let (entry, kernel_stack) = match arena.get(thread).map_err(arena_error)? {
        Object::Thread(thread) => (
            UserEntry {
                rip: thread.entry,
                rsp: thread.stack_top,
                args: thread.args,
            },
            thread.kernel_stack,
        ),
        _ => return Err(AxiomError::WrongKind),
    };
    scheduler::start(kernel_stack, id, root, &entry)?;
    set_state(arena, id, ProcessState::Running)
}

/// Whether a child has finished, or the scheduler slot to wait on.
pub(crate) enum Poll {
    Done(UserReturn),
    Pending(usize),
}

/// Reaps the process's thread if it has finished (starting it first if it
/// has not run yet). Runs under the `OBJECTS` lock; never switches (S2).
pub(crate) fn poll(
    arena: &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
    id: ObjectId,
) -> Result<Poll, AxiomError> {
    let (state, kernel_stack) = match arena.get(id).map_err(arena_error)? {
        Object::Process(process) => (process.state, process.kernel_stack),
        _ => return Err(AxiomError::WrongKind),
    };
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

/// The ring-0 stack slot (and scheduler slot) of the process's thread (test
/// kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn thread_slot(process: Handle) -> Result<usize, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => Ok(process.kernel_stack),
            _ => Err(AxiomError::WrongKind),
        }
    })
}

fn set_state(
    arena: &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
    id: ObjectId,
    state: ProcessState,
) -> Result<(), AxiomError> {
    match arena.get_mut(id).map_err(arena_error)? {
        Object::Process(process) => {
            process.state = state;
            Ok(())
        }
        _ => Err(AxiomError::WrongKind),
    }
}

/// Closes the kernel's handle to a process; the last reference destroys it
/// and everything it owns.
pub(crate) fn close(process: Handle) -> Result<(), AxiomError> {
    objects::close_kernel_handle(process)
}

/// Runs `f` on the process behind a kernel handle that holds `rights`.
fn with_process<R>(
    process: Handle,
    rights: Rights,
    f: impl FnOnce(
        &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
        &mut HandleTable<ObjectId, { objects::CAPACITY }>,
        ObjectId,
    ) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, rights))?;
        f(arena, kernel, id)
    })
}

/// Sets where a not-yet-run process starts and its initial `rdi`..`rcx`.
#[cfg(feature = "qemu-test")]
pub(crate) fn configure(process: Handle, entry: u64, args: [u64; 4]) -> Result<(), AxiomError> {
    let [a0, a1, a2, a3] = args;
    with_process(process, Rights::ADMIN, |arena, _, id| {
        let (thread, state) = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => (process.thread, process.state),
            _ => return Err(AxiomError::WrongKind),
        };
        if state != ProcessState::Ready {
            return Err(AxiomError::Busy);
        }
        match arena.get_mut(thread).map_err(arena_error)? {
            Object::Thread(thread) => {
                thread.entry = entry;
                thread.args = [a0, a1, a2, a3, 0, 0];
                Ok(())
            }
            _ => Err(AxiomError::WrongKind),
        }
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
        // Take the process's table out, so the arena can be borrowed for the
        // new reference, then put it back.
        let mut handles = match arena.get_mut(id).map_err(arena_error)? {
            Object::Process(process) => core::mem::take(&mut process.handles),
            _ => return Err(AxiomError::WrongKind),
        };
        let result = objects::delegate(arena, kernel, source, rights, &mut handles);
        if let Ok(Object::Process(process)) = arena.get_mut(id) {
            process.handles = handles;
        }
        result
    })
}

/// The kind and rights of each handle a child was started with, read from
/// its entry registers, and how many handles its table holds (test
/// kernels). `child` is a handle in `parent`'s own table.
#[cfg(feature = "test-spawn")]
pub(crate) fn child_grants(
    parent: Handle,
    child: Handle,
) -> Result<(alloc::vec::Vec<(ObjectKind, Rights)>, usize), AxiomError> {
    with_process(parent, Rights::READ, |arena, _, id| {
        let child = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => process
                .handles
                .get(child, Access::new(ObjectKind::Process, Rights::READ))?,
            _ => return Err(AxiomError::WrongKind),
        };
        let Object::Process(process) = arena.get(child).map_err(arena_error)? else {
            return Err(AxiomError::WrongKind);
        };
        let Object::Thread(thread) = arena.get(process.thread).map_err(arena_error)? else {
            return Err(AxiomError::WrongKind);
        };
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

/// Physical root of the process's address space.
#[cfg(feature = "qemu-test")]
pub(crate) fn address_space_root(process: Handle) -> Result<u64, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        let space = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => process.address_space,
            _ => return Err(AxiomError::WrongKind),
        };
        match arena.get(space).map_err(arena_error)? {
            Object::AddressSpace(space) => Ok(space.root),
            _ => Err(AxiomError::WrongKind),
        }
    })
}

/// A new kernel handle to the process's thread (READ only).
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub(crate) fn thread_handle(process: Handle) -> Result<Handle, AxiomError> {
    with_process(process, Rights::READ, |arena, kernel, id| {
        let thread = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => process.thread,
            _ => return Err(AxiomError::WrongKind),
        };
        arena.retain(thread).map_err(arena_error)?;
        kernel
            .insert(Access::new(ObjectKind::Thread, THREAD_RIGHTS), thread)
            .inspect_err(|_| {
                let _ = arena.release(thread);
            })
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
    let id = with_process(process, Rights::ADMIN, |arena, _, pid| {
        match arena.get_mut(pid).map_err(arena_error)? {
            Object::Process(process) => process.handles.close(handle),
            _ => Err(AxiomError::WrongKind),
        }
    })?;
    objects::release(&[id]);
    Ok(())
}

/// Inserts a handle with arbitrary kind and rights to the object behind the
/// kernel handle `source` into the process's table (test kernels: builds
/// wrong-kind handles).
#[cfg(feature = "qemu-test")]
pub(crate) fn grant_in(
    process: Handle,
    kind: ObjectKind,
    rights: Rights,
    source: Handle,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, pid| {
        let (_, _, object) = kernel.resolve(source)?;
        arena.retain(object).map_err(arena_error)?;
        let inserted = match arena.get_mut(pid).map_err(arena_error)? {
            Object::Process(process) => process.handles.insert(Access::new(kind, rights), object),
            _ => Err(AxiomError::WrongKind),
        };
        if inserted.is_err() {
            let _ = arena.release(object);
        }
        inserted
    })
}
