//! System calls (ADR 0009, ADR 0011–ADR 0013, ADR 0015): the `int 0x80`
//! dispatcher and the validation helpers every syscall shares (U6, U7).
//!
//! The scheduler records the running process and its address space here on
//! every switch. Syscalls run on the thread's own ring-0 stack and are never
//! preempted (S1); `read`, `sleep`, `wait`, and `receive` block, and
//! `yield` gives up the CPU, holding no lock (S2).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use abi::{AxiomError, Handle, syscall, user};
use object_arena::ObjectId;

use crate::arch::ring3::{self, SyscallFrame};
use crate::devices::{self, entropy};
use crate::memory;
use crate::objects::{self, Object, arena_error};
use crate::scheduler::{self, Block, clock};

mod console;
pub(crate) mod fs;
mod handles;
mod ipc;
mod net;
mod process;

/// The running process (raw `ObjectId`; 0 = none) and its address space.
static CURRENT_PROCESS: AtomicU32 = AtomicU32::new(0);
static CURRENT_ROOT: AtomicU64 = AtomicU64::new(0);

/// Records the running process (raw `ObjectId`; 0 = none) and its address
/// space. Called by the scheduler on every switch, with interrupts disabled.
pub(crate) fn set_running(process: u32, root: u64) {
    CURRENT_PROCESS.store(process, Ordering::Release);
    CURRENT_ROOT.store(root, Ordering::Release);
}

/// `int 0x80` dispatcher, called by the entry stub on the thread's ring-0
/// stack with interrupts enabled. The timer never preempts it (S1); it may
/// give up the CPU only where it holds no lock (S2). Writes the status to
/// `rax` and the value to `rdx`.
pub(crate) fn handle(frame: &mut SyscallFrame) {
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
        syscall::WRITE => console::write(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::EXIT => ring3::exit_to_kernel(frame.rdi),
        syscall::CLOSE => handles::close(process, frame.rdi).map(|()| 0),
        syscall::DUPLICATE => handles::duplicate(process, frame.rdi, frame.rsi),
        syscall::YIELD => {
            scheduler::yield_now();
            Ok(0)
        }
        syscall::READ => console::read(process, frame.rdi, frame.rsi, frame.rdx),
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
        syscall::SPAWN => process::spawn(
            process, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8,
        ),
        syscall::WAIT => process::wait(process, frame.rdi, frame.rsi),
        syscall::SYNC => fs::sync(process, frame.rdi),
        syscall::CHANNEL => ipc::channel(process),
        syscall::SEND => ipc::send(
            process, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8,
        ),
        syscall::RECEIVE => ipc::receive(
            process, frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8,
        ),
        syscall::WAIT_ANY => ipc::wait_any(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::NET_SEND => net::send(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::NET_RECEIVE => net::receive(process, frame.rdi, frame.rsi, frame.rdx),
        syscall::NET_INFO => net::info(process, frame.rdi, frame.rsi),
        syscall::TICKS => Ok(clock::ticks()),
        syscall::TIME => devices::wall_clock::now().ok_or(AxiomError::Unavailable),
        syscall::RANDOM => random(frame.rdi, frame.rsi),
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

/// `sleep(ticks)`: blocks for at least `ticks` timer ticks; 0 yields.
fn sleep(ticks: u64) -> Result<u64, AxiomError> {
    if ticks == 0 {
        scheduler::yield_now();
    } else {
        scheduler::block_current(Block::Until(clock::ticks().saturating_add(ticks)));
    }
    Ok(0)
}

/// `random(pointer, length)` (M24, ADR 0028): checks the length, then that
/// a source exists, then the user memory; fills a buffer on the ring-0
/// stack and copies it out only if it filled completely.
fn random(pointer: u64, length: u64) -> Result<u64, AxiomError> {
    if length > syscall::MAX_RANDOM {
        return Err(AxiomError::InvalidArgument);
    }
    if !entropy::present() {
        return Err(AxiomError::Unavailable);
    }
    if length == 0 {
        return Ok(0);
    }
    check_user_range(pointer, length, true)?;
    let mut bytes = [0u8; syscall::MAX_RANDOM as usize];
    let bytes = bytes
        .get_mut(..length as usize)
        .ok_or(AxiomError::InvalidArgument)?;
    entropy::fill(bytes).map_err(|error| match error {
        entropy::EntropyError::Unavailable => AxiomError::Unavailable,
        entropy::EntropyError::Failed => AxiomError::Busy,
    })?;
    // SAFETY: `[pointer, pointer + length)` was checked above to be mapped
    // user-writable in this thread's address space (U6, U7).
    unsafe { ring3::copy_to_user(pointer, bytes) };
    Ok(length)
}
