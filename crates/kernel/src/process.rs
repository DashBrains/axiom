//! User processes (M9; ADR 0011): `spawn`, `wait`, and `close`, with the
//! kernel as parent.
//!
//! A process owns one address space, one thread, and a private handle table
//! that holds only what `spawn` delegated into it. `wait` runs the child's
//! thread to completion on the caller's CPU and returns its exit status; the
//! status stays available until the process handle is closed. Blocking waits
//! and concurrency arrive with M10.

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::HandleTable;
use object_arena::ObjectId;

use crate::arch::ring3::UserReturn;
use crate::loader::{self, LoadError};
use crate::objects::{self, AddressSpace, Object, Process, ProcessState, Thread, arena_error};
use crate::{memory, usermode};

/// Rights on the kernel's handle to a spawned process: READ to wait for it,
/// ADMIN to configure it and delegate into it.
pub const PROCESS_RIGHTS: Rights = Rights::READ.union(Rights::ADMIN);
/// Rights on a kernel handle to a process's thread.
pub const THREAD_RIGHTS: Rights = Rights::READ;
/// Handles `spawn` may delegate into a new process.
pub const MAX_GRANTS: usize = 4;

/// What to load into a new process.
#[derive(Clone, Copy)]
pub enum ProgramImage<'a> {
    /// A static ELF, validated before anything is allocated (U11).
    Elf(&'a [u8]),
    /// The embedded M7 test programs (test kernels only).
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

/// Creates a process from `image`, delegating each `(kernel handle, rights)`
/// grant into its handle table, and returns the kernel's handle to it.
/// The i-th granted handle is passed to the program in the i-th argument
/// register (`rdi`, `rsi`, `rdx`, `rcx`). The process does not run until
/// `wait`.
pub fn spawn(image: ProgramImage<'_>, grants: &[(Handle, Rights)]) -> Result<Handle, LoadError> {
    if grants.len() > MAX_GRANTS {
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
    usermode::map_stack(root)?;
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
        let mut args = [0; 4];
        for (&(source, rights), arg) in grants.iter().zip(args.iter_mut()) {
            let handle = objects::delegate(arena, kernel, source, rights, &mut handles)?;
            let (_, _, id) = handles.resolve(handle)?;
            undo.push(id);
            *arg = u64::from(handle.to_raw());
        }
        let thread = arena
            .insert(Object::Thread(Thread {
                entry,
                stack_top: usermode::STACK_TOP,
                args,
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
                state: ProcessState::Ready,
            }))
            .map_err(arena_error)?;
        // The process now owns the references above; only it needs undoing.
        undo.reset();
        undo.push(process);
        let handle = kernel.insert(ObjectKind::Process, PROCESS_RIGHTS, process)?;
        undo.reset();
        Ok::<Handle, AxiomError>(handle)
    });
    match result {
        Ok(handle) => Ok(handle),
        Err(error) => {
            let ids: [ObjectId; MAX_GRANTS + 3] =
                rollback.map(|id| id.unwrap_or(ObjectId::from_raw(0)));
            let live = rollback.iter().filter(|id| id.is_some()).count();
            objects::release(&ids[..live]);
            Err(LoadError::Map(error))
        }
    }
}

/// Ids whose references must be released if `spawn` fails midway.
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

enum WaitStep {
    Done(UserReturn),
    Run {
        root: u64,
        entry: u64,
        stack_top: u64,
        args: [u64; 4],
        kernel_stack: usize,
    },
}

/// Runs the process to completion if it has not run yet, and returns its
/// exit status. Needs READ on the process handle.
pub fn wait(process: Handle) -> Result<UserReturn, AxiomError> {
    let (id, step) = objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, ObjectKind::Process, Rights::READ)?;
        let (space, thread, state) = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => (process.address_space, process.thread, process.state),
            _ => return Err(AxiomError::WrongKind),
        };
        match state {
            ProcessState::Finished(result) => return Ok((id, WaitStep::Done(result))),
            ProcessState::Running => return Err(AxiomError::Busy),
            ProcessState::Ready => {}
        }
        let root = match arena.get(space).map_err(arena_error)? {
            Object::AddressSpace(space) => space.root,
            _ => return Err(AxiomError::WrongKind),
        };
        let step = match arena.get(thread).map_err(arena_error)? {
            Object::Thread(thread) => WaitStep::Run {
                root,
                entry: thread.entry,
                stack_top: thread.stack_top,
                args: thread.args,
                kernel_stack: thread.kernel_stack,
            },
            _ => return Err(AxiomError::WrongKind),
        };
        set_state(arena, id, ProcessState::Running)?;
        Ok((id, step))
    })?;
    let WaitStep::Run {
        root,
        entry,
        stack_top,
        args,
        kernel_stack,
    } = step
    else {
        let WaitStep::Done(result) = step else {
            return Err(AxiomError::Busy);
        };
        return Ok(result);
    };
    // No lock is held while the child runs (U5).
    let outcome = usermode::run_thread(id, root, entry, stack_top, args, kernel_stack);
    objects::with_objects(|arena, _| {
        let state = match outcome {
            Ok(result) => ProcessState::Finished(result),
            Err(_) => ProcessState::Ready,
        };
        set_state(arena, id, state)
    })?;
    outcome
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
pub fn close(process: Handle) -> Result<(), AxiomError> {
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
        let id = kernel.get(process, ObjectKind::Process, rights)?;
        f(arena, kernel, id)
    })
}

/// Sets where a not-yet-run process starts and its initial `rdi`..`rcx`.
#[cfg(feature = "qemu-test")]
pub fn configure(process: Handle, entry: u64, args: [u64; 4]) -> Result<(), AxiomError> {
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
                thread.args = args;
                Ok(())
            }
            _ => Err(AxiomError::WrongKind),
        }
    })
}

/// Delegates the kernel handle `source` into the process's table.
#[cfg(feature = "qemu-test")]
pub fn delegate_into(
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

/// Physical root of the process's address space.
#[cfg(feature = "qemu-test")]
pub fn address_space_root(process: Handle) -> Result<u64, AxiomError> {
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
pub fn thread_handle(process: Handle) -> Result<Handle, AxiomError> {
    with_process(process, Rights::READ, |arena, kernel, id| {
        let thread = match arena.get(id).map_err(arena_error)? {
            Object::Process(process) => process.thread,
            _ => return Err(AxiomError::WrongKind),
        };
        arena.retain(thread).map_err(arena_error)?;
        kernel
            .insert(ObjectKind::Thread, THREAD_RIGHTS, thread)
            .inspect_err(|_| {
                let _ = arena.release(thread);
            })
    })
}

/// The arena id behind a kernel handle (test kernels, for stale-id checks).
#[cfg(feature = "qemu-test")]
pub fn object_id(handle: Handle) -> Result<ObjectId, AxiomError> {
    objects::with_objects(|_, kernel| Ok(kernel.resolve(handle)?.2))
}

/// Whether the arena id still names a live object (test kernels).
#[cfg(feature = "qemu-test")]
pub fn is_live(id: ObjectId) -> bool {
    objects::with_objects(|arena, _| arena.get(id).is_ok())
}

/// Closes a handle in the process's own table (test kernels).
#[cfg(feature = "qemu-test")]
pub fn close_in(process: Handle, handle: Handle) -> Result<(), AxiomError> {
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
pub fn grant_in(
    process: Handle,
    kind: ObjectKind,
    rights: Rights,
    source: Handle,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, pid| {
        let (_, _, object) = kernel.resolve(source)?;
        arena.retain(object).map_err(arena_error)?;
        let inserted = match arena.get_mut(pid).map_err(arena_error)? {
            Object::Process(process) => process.handles.insert(kind, rights, object),
            _ => Err(AxiomError::WrongKind),
        };
        if inserted.is_err() {
            let _ = arena.release(object);
        }
        inserted
    })
}
