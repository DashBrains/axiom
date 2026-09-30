//! Running user code: the user-window layout, the ring-0 stack pool, and
//! syscall dispatch (ADR 0009, ADR 0011, ADR 0012; invariants U1–U12).
//!
//! Processes are created by `process::spawn` and their threads run under the
//! scheduler, which records the running process and address space here on
//! every switch. Syscalls run on the thread's own ring-0 stack; `read` and
//! `sleep` block, and `yield` gives up the CPU, holding no lock (S2).

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use object_arena::ObjectId;

#[cfg(feature = "qemu-test")]
use crate::arch::paging::UserAccess;
use crate::arch::paging::UserPage;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::UserReturn;
#[cfg(feature = "qemu-test")]
use crate::arch::ring3::programs::{self, Program};
use crate::arch::ring3::{self, SyscallFrame};
#[cfg(feature = "qemu-test")]
use crate::loader::LoadError;
use crate::objects::{self, Object, arena_error};
#[cfg(feature = "qemu-test")]
use crate::process;
#[cfg(feature = "qemu-test")]
use crate::process::ProgramImage;
use crate::scheduler::{self, Block};
use crate::{clock, fs};
use crate::{console, memory};

/// Where the embedded test-program image is mapped (read + execute).
#[cfg(feature = "qemu-test")]
pub const CODE_BASE: u64 = user::WINDOW_START + 0x40_0000;
/// Top of the user stack (read + write, no-execute), shared with user code
/// and host tools through the ABI (ADR 0015).
pub const STACK_TOP: u64 = abi::process::STACK_TOP;
/// Mapped user stack pages; the page below them stays unmapped as a guard.
pub const STACK_PAGES: u64 = abi::process::STACK_PAGES;
/// The stack's guard page and the stack itself, which no program segment
/// may use.
pub const STACK_REGION: (u64, u64) = abi::process::STACK_REGION;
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

/// Top of the ring-0 stack in `slot`.
pub(crate) fn kernel_stack_top(slot: usize) -> u64 {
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
/// address space `root`, leaving the page below it unmapped as a guard (U2),
/// with `args` copied to its top (ADR 0015). Returns the arguments' address,
/// which is 16-byte aligned and is also the initial stack pointer.
pub fn map_stack(root: u64, args: &[u8]) -> Result<u64, AxiomError> {
    if args.len() > abi::process::MAX_ARGS {
        return Err(AxiomError::InvalidArgument);
    }
    let reserved = args.len().next_multiple_of(16);
    let address = STACK_TOP - reserved as u64;
    for page in 1..=STACK_PAGES {
        memory::map_user_page(
            root,
            STACK_TOP - page * user::PAGE_SIZE,
            UserPage::Data,
            |bytes| {
                if page == 1 {
                    let offset = user::PAGE_SIZE as usize - reserved;
                    if let Some(slot) = bytes.get_mut(offset..offset + args.len()) {
                        slot.copy_from_slice(args);
                    }
                }
            },
        )?;
    }
    Ok(address)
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

/// Records the running process (raw `ObjectId`; 0 = none) and its address
/// space. Called by the scheduler on every switch, with interrupts disabled.
pub(crate) fn set_running(process: u32, root: u64) {
    CURRENT_PROCESS.store(process, Ordering::Release);
    CURRENT_ROOT.store(root, Ordering::Release);
}

/// A spawned process driven directly by kernel code (test kernels): a
/// kernel handle that is closed, destroying the process, on drop.
#[cfg(feature = "qemu-test")]
pub struct UserContext {
    process: Handle,
}

#[cfg(feature = "qemu-test")]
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
            LoadError::Invalid(_) | LoadError::NotFound => AxiomError::InvalidArgument,
        })?;
        Ok(Self::from_process(process))
    }

    /// Delegates the kernel console into the process with `rights`.
    #[cfg(feature = "qemu-test")]
    pub fn delegate_console(&mut self, rights: Rights) -> Result<Handle, AxiomError> {
        let console = objects::boot_handles().ok_or(AxiomError::Busy)?.console;
        process::delegate_into(self.process, console, rights)
    }

    /// The kernel's handle to the process (test kernels).
    #[cfg(feature = "test-spawn")]
    pub fn handle(&self) -> Handle {
        self.process
    }

    /// Delegates the kernel handle `source` into the process with `rights`.
    pub fn delegate(&mut self, source: Handle, rights: Rights) -> Result<Handle, AxiomError> {
        process::delegate_into(self.process, source, rights)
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

    /// Starts an embedded test program without waiting for it; dropping
    /// the context before it finishes kills it.
    pub fn start(&mut self, program: Program, args: [u64; 4]) -> Result<(), AxiomError> {
        process::configure(self.process, CODE_BASE + programs::offset(program), args)?;
        process::start(self.process)
    }

    /// The exit status, if the program has finished.
    pub fn try_wait(&self) -> Result<Option<UserReturn>, AxiomError> {
        process::try_wait(self.process)
    }

    /// Lets user threads run until the program finishes.
    pub fn wait(&self) -> Result<UserReturn, AxiomError> {
        process::wait(self.process)
    }

    /// The thread's scheduler slot.
    pub fn slot(&self) -> Result<usize, AxiomError> {
        process::thread_slot(self.process)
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

#[cfg(feature = "qemu-test")]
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
/// stack with interrupts enabled. The timer never preempts it (S1); it may
/// give up the CPU only where it holds no lock (S2). Writes the status to `rax` and the value to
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
        syscall::YIELD => {
            scheduler::yield_now();
            Ok(0)
        }
        syscall::READ => read(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::SLEEP => sleep(frame.rdi),
        syscall::OPEN => fs::open(process, frame.rdi, frame.rsi, frame.rdx, frame.r10),
        syscall::SEEK => fs::seek(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::TRUNCATE => fs::truncate(process, frame.rdi, frame.rsi),
        syscall::STAT => fs::stat(process, frame.rdi, frame.rsi),
        syscall::READDIR => fs::readdir(process, frame.rdi, frame.rsi, frame.rdx, frame.r10),
        syscall::MKDIR => fs::mkdir(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::UNLINK => fs::unlink(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::RMDIR => fs::rmdir(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::RENAME => fs::rename(
            process, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8,
        ),
        syscall::SPAWN => crate::process::spawn_syscall(
            process, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8,
        ),
        syscall::WAIT => crate::process::wait_syscall(process, frame.rdi, frame.rsi),
        _ => Err(AxiomError::InvalidArgument),
    }
}

pub(crate) fn user_handle(raw: u64) -> Result<Handle, AxiomError> {
    u32::try_from(raw)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Runs `f` on the calling process's handle table, under the `OBJECTS` lock.
pub(crate) fn with_own_handles<R>(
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

/// Checks that the caller's `handle` names the console with `right`.
/// The kind of the caller's handle (slot and generation checked), so `read`
/// and `write` can serve both consoles and files.
fn handle_kind(process: ObjectId, handle: u64) -> Result<ObjectKind, AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |_, handles| Ok(handles.resolve(handle)?.0))
}

fn console_handle(process: ObjectId, handle: u64, right: Rights) -> Result<(), AxiomError> {
    let handle = user_handle(handle)?;
    with_own_handles(process, |arena, handles| {
        let object = handles.get(handle, ObjectKind::Console, right)?;
        match arena.get(object).map_err(arena_error)? {
            Object::Console => Ok(()),
            _ => Err(AxiomError::WrongKind),
        }
    })
}

/// Checks that `[pointer, pointer + length)` lies in the user window and is
/// mapped for user access (and writable, if `write`) in the running
/// process's address space. Returns its root.
pub(crate) fn check_user_range(pointer: u64, length: u64, write: bool) -> Result<u64, AxiomError> {
    if length > syscall::MAX_WRITE_LEN {
        return Err(AxiomError::InvalidArgument);
    }
    let end = user::range(pointer, length)?;
    let root = CURRENT_ROOT.load(Ordering::Acquire);
    let mut page = pointer & !(user::PAGE_SIZE - 1);
    while page < end {
        let access = memory::user_access(root, page).ok_or(AxiomError::InvalidArgument)?;
        if write && !access.writable {
            return Err(AxiomError::InvalidArgument);
        }
        page += user::PAGE_SIZE;
    }
    Ok(root)
}

/// `write(handle, pointer, length)`: everything is validated before any byte
/// is copied (U6).
fn write(process: ObjectId, handle: u64, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    if handle_kind(process, handle)? == ObjectKind::File {
        return fs::write(process, user_handle(handle)?, pointer, length);
    }
    console_handle(process, handle, Rights::WRITE)?;
    check_user_range(pointer, length, false)?;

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

/// `read(handle, pointer, length)`: validated like `write` (the handle needs
/// READ, the buffer must be user-writable), then blocks until console input
/// is available and copies up to `length` bytes. Returns the count.
fn read(process: ObjectId, handle: u64, pointer: u64, length: u64) -> Result<u64, AxiomError> {
    if handle_kind(process, handle)? == ObjectKind::File {
        return fs::read(process, user_handle(handle)?, pointer, length);
    }
    console_handle(process, handle, Rights::READ)?;
    check_user_range(pointer, length, true)?;
    if length == 0 {
        return Ok(0);
    }
    // A byte that arrives between the check and the block is not lost: the
    // scheduler wakes an input waiter whenever input is available (S6).
    while !console::input_available() {
        scheduler::block_current(Block::Input);
    }

    let mut buffer = [0u8; COPY_CHUNK];
    let mut count = 0;
    let limit = (length as usize).min(COPY_CHUNK);
    while count < limit {
        let Some(byte) = console::try_read_byte() else {
            break;
        };
        if let Some(slot) = buffer.get_mut(count) {
            *slot = byte;
        }
        count += 1;
    }
    let bytes = buffer.get(..count).ok_or(AxiomError::InvalidArgument)?;
    // SAFETY: `[pointer, pointer + length)` was checked above to lie in the
    // user window and be mapped user-writable in this thread's address space,
    // which stays active and mapped while the thread runs (U6, U7), and
    // `count <= length`.
    unsafe { ring3::copy_to_user(pointer, bytes) };
    Ok(count as u64)
}

/// `sleep(ticks)`: blocks for at least `ticks` timer ticks; 0 yields.
fn sleep(ticks: u64) -> Result<u64, AxiomError> {
    if ticks == 0 {
        scheduler::yield_now();
    } else {
        scheduler::block_current(Block::Until(clock::ticks().saturating_add(ticks)));
    }
    Ok(0)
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
