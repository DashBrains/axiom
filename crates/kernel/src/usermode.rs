//! Running user code: the user-window layout, the ring-0 stack pool, entering
//! a process's thread, and syscall dispatch (ADR 0009, ADR 0011; invariants
//! U1–U12).
//!
//! Processes are created by `process::spawn`. `run_thread` switches to the
//! process's address space, points `RSP0` at the thread's own ring-0 stack,
//! and enters ring 3 until the program exits or faults. One thread runs at a
//! time (U5); no lock is held while it runs.

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use object_arena::ObjectId;

#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
use crate::arch::paging::UserPage;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::programs::{self, Program};
use crate::arch::ring3::{self, SyscallFrame, UserEntry, UserReturn};
#[cfg(feature = "qemu-test")]
use crate::loader::LoadError;
use crate::objects::{self, Object, arena_error};
use crate::process;
#[cfg(feature = "qemu-test")]
use crate::process::ProgramImage;
use crate::{arch, console, memory};

/// Where the embedded test-program image is mapped (read + execute).
#[cfg(feature = "qemu-test")]
pub const CODE_BASE: u64 = user::WINDOW_START + 0x40_0000;
/// Top of the user stack (read + write, no-execute).
pub const STACK_TOP: u64 = user::WINDOW_START + 0x80_0000;
/// Mapped user stack pages; the page below them stays unmapped as a guard.
pub const STACK_PAGES: u64 = 4;
/// The stack's guard page and the stack itself, which no program segment
/// may use.
pub const STACK_REGION: (u64, u64) = (STACK_TOP - (STACK_PAGES + 1) * user::PAGE_SIZE, STACK_TOP);
/// Level-4 entry holding the user window (U1).
const USER_LEVEL_4_INDEX: u16 = 1;
/// Ring-0 stack pool (`RSP0`): kernel-managed region, 1 GiB in. Slot `n`
/// starts at `BASE + n * STRIDE` with a guard page, followed by its pages.
const KERNEL_STACK_BASE: u64 = memory::KERNEL_MANAGED_START + 0x4000_0000;
const KERNEL_STACK_STRIDE: u64 = 0x1_0000;
const KERNEL_STACK_PAGES: u64 = 4;
/// Threads that can exist at once (one ring-0 stack each).
pub const KERNEL_STACK_SLOTS: usize = 8;
/// Bytes copied from user memory per step of `write`.
const COPY_CHUNK: usize = 256;

/// Bitmask of ring-0 stack slots in use.
static KERNEL_STACKS_USED: AtomicU8 = AtomicU8::new(0);
/// The running process (raw `ObjectId`; 0 = none) and its address space.
static CURRENT_PROCESS: AtomicU32 = AtomicU32::new(0);
static CURRENT_ROOT: AtomicU64 = AtomicU64::new(0);

/// Prepares ring-3 support: checks that the kernel's own table leaves the
/// user window's level-4 entry unused (U1), and maps the guarded ring-0 stack
/// pool. Runs once, after memory and objects, before any address space is
/// created (the pool must exist before the kernel half freezes, P6).
pub fn init() -> Result<(), AxiomError> {
    if memory::level_4_entry_present(USER_LEVEL_4_INDEX)? {
        return Err(AxiomError::Busy);
    }
    for slot in 0..KERNEL_STACK_SLOTS as u64 {
        memory::map_kernel_stack(
            KERNEL_STACK_BASE + slot * KERNEL_STACK_STRIDE,
            KERNEL_STACK_PAGES,
        )?;
    }
    Ok(())
}

fn kernel_stack_top(slot: usize) -> u64 {
    KERNEL_STACK_BASE
        + slot as u64 * KERNEL_STACK_STRIDE
        + (KERNEL_STACK_PAGES + 1) * user::PAGE_SIZE
}

/// Reserves a ring-0 stack slot for a new thread.
pub fn allocate_kernel_stack() -> Result<usize, AxiomError> {
    let mut used = KERNEL_STACKS_USED.load(Ordering::Acquire);
    loop {
        let slot = (!used).trailing_zeros() as usize;
        if slot >= KERNEL_STACK_SLOTS {
            return Err(AxiomError::OutOfMemory);
        }
        match KERNEL_STACKS_USED.compare_exchange(
            used,
            used | (1 << slot),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Ok(slot),
            Err(current) => used = current,
        }
    }
}

/// Returns a ring-0 stack slot (its thread is destroyed).
pub fn free_kernel_stack(slot: usize) {
    if slot < KERNEL_STACK_SLOTS {
        KERNEL_STACKS_USED.fetch_and(!(1 << slot), Ordering::AcqRel);
    }
}

/// Ring-0 stack slots in use.
#[cfg(feature = "qemu-test")]
pub fn kernel_stacks_in_use() -> u32 {
    KERNEL_STACKS_USED.load(Ordering::Acquire).count_ones()
}

/// Maps the user stack (read + write, no-execute) below `STACK_TOP` in the
/// address space `root`, leaving the page below it unmapped as a guard (U2).
pub fn map_stack(root: u64) -> Result<(), AxiomError> {
    for page in 1..=STACK_PAGES {
        memory::map_user_page(
            root,
            STACK_TOP - page * user::PAGE_SIZE,
            UserPage::Data,
            |_| {},
        )?;
    }
    Ok(())
}

/// Maps the embedded test-program image at `CODE_BASE` (test kernels only)
/// and returns the default entry point.
#[cfg(feature = "qemu-test")]
pub fn map_embedded(root: u64) -> Result<u64, AxiomError> {
    let image = programs::image();
    if image.len() as u64 > user::PAGE_SIZE {
        return Err(AxiomError::InvalidArgument);
    }
    memory::map_user_page(root, CODE_BASE, UserPage::Code, |bytes| {
        if let Some(code) = bytes.get_mut(..image.len()) {
            code.copy_from_slice(image);
        }
    })?;
    Ok(CODE_BASE + programs::offset(Program::Hello))
}

/// Runs a thread until its program exits or faults: switches to its address
/// space, points `RSP0` at its ring-0 stack, enters ring 3, and switches back
/// to the kernel's table afterwards. The caller holds no lock (U5).
pub fn run_thread(
    process: ObjectId,
    root: u64,
    entry: u64,
    stack_top: u64,
    args: [u64; 4],
    kernel_stack: usize,
) -> Result<UserReturn, AxiomError> {
    if kernel_stack >= KERNEL_STACK_SLOTS {
        return Err(AxiomError::InvalidArgument);
    }
    let kernel_root = memory::kernel_root()?;
    // SAFETY: the slot's pages were mapped by `init` and belong to this
    // thread (its `Thread` object owns the slot); no user code is running.
    unsafe { arch::set_kernel_entry_stack(kernel_stack_top(kernel_stack)) };
    memory::activate(root)?;
    CURRENT_PROCESS.store(process.to_raw(), Ordering::Release);
    CURRENT_ROOT.store(root, Ordering::Release);
    let result = ring3::enter(&UserEntry {
        rip: entry,
        rsp: stack_top,
        args,
    });
    CURRENT_PROCESS.store(0, Ordering::Release);
    CURRENT_ROOT.store(0, Ordering::Release);
    if memory::activate(kernel_root).is_err() {
        panic!("cannot switch back to the kernel's page table");
    }
    result
}

/// A spawned process driven directly by kernel code (the shell, tests): a
/// kernel handle that is closed, destroying the process, on drop.
pub struct UserContext {
    process: Handle,
}

impl UserContext {
    pub(crate) fn from_process(process: Handle) -> Self {
        Self { process }
    }

    /// A process with the embedded test programs mapped at `CODE_BASE`
    /// (test kernels only).
    #[cfg(feature = "qemu-test")]
    pub fn new() -> Result<Self, AxiomError> {
        let process = process::spawn(ProgramImage::Embedded, &[]).map_err(|error| match error {
            LoadError::Map(error) => error,
            LoadError::Invalid(_) | LoadError::NoProgram => AxiomError::InvalidArgument,
        })?;
        Ok(Self::from_process(process))
    }

    /// Delegates the kernel console into the process with `rights`.
    #[cfg(feature = "qemu-test")]
    pub fn delegate_console(&mut self, rights: Rights) -> Result<Handle, AxiomError> {
        let console = objects::boot_handles().ok_or(AxiomError::Busy)?.console;
        process::delegate_into(self.process, console, rights)
    }

    /// Closes a handle in the process's table.
    #[cfg(feature = "qemu-test")]
    pub fn close(&mut self, handle: Handle) -> Result<(), AxiomError> {
        process::close_in(self.process, handle)
    }

    /// Inserts a handle of any kind and rights to the object behind the
    /// kernel handle `source` (tests only).
    #[cfg(feature = "qemu-test")]
    pub fn grant(
        &mut self,
        kind: ObjectKind,
        rights: Rights,
        source: Handle,
    ) -> Result<Handle, AxiomError> {
        process::grant_in(self.process, kind, rights, source)
    }

    /// Runs an embedded test program (test kernels only).
    #[cfg(feature = "qemu-test")]
    pub fn run(self, program: Program, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        self.run_at(CODE_BASE + programs::offset(program), args)
    }

    /// Runs the program from `rip` with `args` in `rdi`, `rsi`, `rdx`, `rcx`
    /// until it exits or faults. The process is destroyed when this returns.
    #[cfg(feature = "qemu-test")]
    pub fn run_at(self, rip: u64, args: [u64; 4]) -> Result<UserReturn, AxiomError> {
        process::configure(self.process, rip, args)?;
        process::wait(self.process)
    }

    /// Effective user access to `virt` in this process's address space.
    #[cfg(feature = "qemu-test")]
    pub fn user_access(&self, virt: u64) -> Option<UserAccess> {
        let root = process::address_space_root(self.process).ok()?;
        memory::user_access(root, virt)
    }

    /// Root of this process's address space.
    #[cfg(feature = "qemu-test")]
    pub fn root(&self) -> Option<u64> {
        process::address_space_root(self.process).ok()
    }
}

impl Drop for UserContext {
    fn drop(&mut self) {
        if let Err(error) = process::close(self.process) {
            console::write_fmt(format_args!(
                "usermode: closing a process failed: {error:?}\n"
            ));
        }
    }
}

/// Runs the embedded M7 hello program with a WRITE-only console handle
/// (test kernels only).
#[cfg(feature = "qemu-test")]
pub fn run_hello() -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console = context.delegate_console(Rights::WRITE)?;
    context.run(Program::Hello, [u64::from(console.to_raw()), 0, 0, 0])
}

/// `int 0x80` dispatcher, called by the entry stub on the thread's ring-0
/// stack with interrupts enabled. Writes the status to `rax` and the value to
/// `rdx`.
pub(crate) fn syscall(frame: &mut SyscallFrame) {
    let (status, value) = match dispatch(frame) {
        Ok(value) => (syscall::STATUS_OK, value),
        Err(error) => (u64::from(error.code()), 0),
    };
    frame.rax = status;
    frame.rdx = value;
}

fn dispatch(frame: &SyscallFrame) -> Result<u64, AxiomError> {
    if !frame.is_from_user() {
        return Err(AxiomError::InvalidArgument);
    }
    let process = match CURRENT_PROCESS.load(Ordering::Acquire) {
        0 => return Err(AxiomError::Busy),
        raw => ObjectId::from_raw(raw),
    };
    match frame.rax {
        syscall::WRITE => write(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::EXIT => ring3::exit_to_kernel(frame.rdi),
        syscall::CLOSE => close(process, frame.rdi).map(|()| 0),
        syscall::DUPLICATE => duplicate(process, frame.rdi, frame.rsi),
        syscall::YIELD => Ok(0),
        _ => Err(AxiomError::InvalidArgument),
    }
}

fn user_handle(raw: u64) -> Result<Handle, AxiomError> {
    u32::try_from(raw)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Runs `f` on the calling process's handle table, under the `OBJECTS` lock.
fn with_own_handles<R>(
    process: ObjectId,
    f: impl FnOnce(
        &mut object_arena::Arena<Object, { objects::OBJECT_CAPACITY }>,
        &mut handle_table::HandleTable<ObjectId, { objects::PROCESS_HANDLES }>,
    ) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    objects::with_objects(|arena, _| {
        let mut handles = match arena.get_mut(process).map_err(arena_error)? {
            Object::Process(process) => core::mem::take(&mut process.handles),
            _ => return Err(AxiomError::WrongKind),
        };
        let result = f(arena, &mut handles);
        if let Ok(Object::Process(process)) = arena.get_mut(process) {
            process.handles = handles;
        }
        result
    })
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
fn write(process: ObjectId, handle: u64, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |arena, handles| {
        let object = handles.get(handle, ObjectKind::Console, Rights::WRITE)?;
        match arena.get(object).map_err(arena_error)? {
            Object::Console => Ok(()),
            _ => Err(AxiomError::WrongKind),
        }
    })?;
    if length > syscall::MAX_WRITE_LEN {
        return Err(AxiomError::InvalidArgument);
    }
    let end = user::range(pointer, length)?;
    let root = CURRENT_ROOT.load(Ordering::Acquire);
    let mut page = pointer & !(user::PAGE_SIZE - 1);
    while page < end {
        memory::user_access(root, page).ok_or(AxiomError::InvalidArgument)?;
        page += user::PAGE_SIZE;
    }

    let mut buffer = [0u8; COPY_CHUNK];
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(COPY_CHUNK as u64) as usize;
        let chunk = buffer.get_mut(..count).ok_or(AxiomError::InvalidArgument)?;
        // SAFETY: the whole range was checked above to lie in the user window
        // and be mapped user-readable in the active address space, and it
        // stays mapped until this syscall returns (U6, U7).
        unsafe { ring3::copy_from_user(pointer + offset, chunk) };
        console::write_bytes(chunk);
        offset += count as u64;
    }
    Ok(length)
}

/// `close(handle)`: closes a handle in the caller's table and drops its
/// reference.
fn close(process: ObjectId, handle: u64) -> Result<(), AxiomError> {
    let handle = user_handle(handle)?;
    let object = with_own_handles(process, |_, handles| handles.close(handle))?;
    objects::release(&[object]);
    Ok(())
}

/// `duplicate(handle, rights)`: a new handle with a subset of the rights
/// (the source must hold `DUPLICATE`; H4). Returns the new handle.
fn duplicate(process: ObjectId, handle: u64, rights: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(handle)?;
    let rights = u16::try_from(rights)
        .ok()
        .and_then(Rights::from_bits)
        .ok_or(AxiomError::InvalidArgument)?;
    with_own_handles(process, |arena, handles| {
        let copy = handles.duplicate(handle, rights)?;
        let (_, _, object) = handles.resolve(copy)?;
        if let Err(error) = arena.retain(object) {
            let _ = handles.close(copy);
            return Err(arena_error(error));
        }
        Ok(u64::from(copy.to_raw()))
    })
}
