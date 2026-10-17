//! The runtime every Axiom user program links (ADR 0015): the `_start`
//! entry stub, typed syscall wrappers, console output, and the panic
//! handler.
//!
//! A program provides its entry with [`main!`]:
//!
//! ```ignore
//! #![no_std]
//! #![no_main]
//! user_runtime::main!(run);
//! fn run(start: &user_runtime::Start) -> u64 { 0 }
//! ```
//!
//! The returned value is the exit status. Programs are allocation-free:
//! there is no user heap; a program that needs more than its 64 KiB stack
//! claims a static [`Region`] once.

#![no_std]

use core::arch::{asm, naked_asm};
use core::cell::UnsafeCell;
use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub use abi;
use abi::fs::{DirEntry, MAX_NAME, NodeKind, Stat};
use abi::process::{ExitStatus, Grant, MAX_ARGS, MAX_GRANTS};
use abi::{AxiomError, Handle, Rights, syscall};

/// Exit status after a panic.
pub const PANIC_STATUS: u64 = 101;

/// What the program was started with: the granted handles (by slot) and
/// its argument bytes.
pub struct Start {
    handles: [Option<Handle>; MAX_GRANTS],
    args: &'static [u8],
}

impl Start {
    /// The handle granted in `slot`, if any.
    pub fn handle(&self, slot: usize) -> Option<Handle> {
        self.handles.get(slot).copied().flatten()
    }

    /// The console, by the shells' convention (slot 0).
    pub fn console(&self) -> Option<Handle> {
        self.handle(abi::process::CONSOLE_SLOT)
    }

    /// The base directory, by the shells' convention (slot 1).
    pub fn directory(&self) -> Option<Handle> {
        self.handle(abi::process::DIRECTORY_SLOT)
    }

    /// The raw argument bytes.
    pub fn arg_bytes(&self) -> &'static [u8] {
        self.args
    }

    /// The arguments as text, or `None` if they are not UTF-8.
    pub fn args(&self) -> Option<&'static str> {
        core::str::from_utf8(self.args).ok()
    }
}

/// Defines the program's entry: `$run(&Start) -> u64`.
#[macro_export]
macro_rules! main {
    ($run:path) => {
        #[unsafe(no_mangle)]
        fn axiom_main(start: &$crate::Start) -> u64 {
            $run(start)
        }
    };
}

unsafe extern "Rust" {
    /// Provided by the program through [`main!`].
    safe fn axiom_main(start: &Start) -> u64;
}

/// The console granted in slot 0, for the panic handler (0 = none).
static CONSOLE: AtomicU32 = AtomicU32::new(0);

/// Entry point. The kernel enters it with the stack 16-byte aligned; this
/// realigns and `call`s, so `rust_start` sees the SysV entry alignment. The
/// six argument registers pass through untouched.
///
/// # Safety
///
/// Only the kernel may enter it, once, at program start, with the registers
/// set by the entry convention (ADR 0015). It never returns.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    naked_asm!("and rsp, -16", "call {}", "ud2", sym rust_start)
}

extern "C" fn rust_start(h0: u64, h1: u64, h2: u64, h3: u64, args: u64, len: u64) -> ! {
    let handle = |raw: u64| {
        u32::try_from(raw)
            .ok()
            .filter(|&raw| raw != 0)
            .map(Handle::from_raw)
    };
    let args = match usize::try_from(len) {
        Ok(len) if len > 0 && len <= MAX_ARGS && args != 0 => {
            // SAFETY: by the entry convention (ADR 0015), the kernel copied
            // `len` argument bytes to `args`, inside this process's stack,
            // which stays mapped for the process's lifetime and is never
            // written again by the kernel. Nothing here writes to it either.
            unsafe {
                core::slice::from_raw_parts(core::ptr::with_exposed_provenance(args as usize), len)
            }
        }
        _ => &[],
    };
    let start = Start {
        handles: [handle(h0), handle(h1), handle(h2), handle(h3)],
        args,
    };
    if let Some(console) = start.console() {
        CONSOLE.store(console.to_raw(), Ordering::Relaxed);
    }
    exit(axiom_main(&start))
}

/// Makes a syscall with up to five arguments; returns `rdx` on success.
fn syscall(number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    let status: u64;
    let value: u64;
    // SAFETY: `int 0x80` is the Axiom syscall gate. By the ABI in
    // `abi::syscall`, it reads rax, rdi, rsi, rdx, r10, and r8, writes the
    // status to rax and the value to rdx, and preserves every other register.
    // Any memory it touches was validated by the kernel as this process's.
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => status,
            in("rdi") args[0],
            in("rsi") args[1],
            inlateout("rdx") args[2] => value,
            in("r10") args[3],
            in("r8") args[4],
            options(nostack),
        );
    }
    if status == syscall::STATUS_OK {
        Ok(value)
    } else {
        Err(u32::try_from(status)
            .ok()
            .and_then(AxiomError::from_code)
            .unwrap_or(AxiomError::InvalidArgument))
    }
}

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

fn handle_from(value: u64) -> Result<Handle, AxiomError> {
    u32::try_from(value)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Ends the program with `code`.
pub fn exit(code: u64) -> ! {
    let _ = syscall(syscall::EXIT, [code, 0, 0, 0, 0]);
    // `exit` never returns; if it somehow did, fault rather than continue.
    // SAFETY: `ud2` raises #UD, which the kernel contains.
    unsafe { asm!("ud2", options(nomem, nostack, noreturn)) }
}

/// Writes up to `MAX_WRITE_LEN` bytes; returns the count written.
pub fn write(handle: Handle, bytes: &[u8]) -> Result<usize, AxiomError> {
    let length = bytes.len().min(syscall::MAX_WRITE_LEN as usize);
    let count = syscall(
        syscall::WRITE,
        [raw(handle), bytes.as_ptr() as u64, length as u64, 0, 0],
    )?;
    Ok(count as usize)
}

/// Writes all of `bytes`, in chunks.
pub fn write_all(handle: Handle, mut bytes: &[u8]) -> Result<(), AxiomError> {
    while !bytes.is_empty() {
        let count = write(handle, bytes)?;
        bytes = bytes.get(count..).ok_or(AxiomError::InvalidArgument)?;
        if count == 0 {
            return Err(AxiomError::InvalidArgument);
        }
    }
    Ok(())
}

/// Reads up to `buffer.len()` (at most `MAX_WRITE_LEN`) bytes. Console reads
/// block until input arrives; file reads return 0 at end of file.
pub fn read(handle: Handle, buffer: &mut [u8]) -> Result<usize, AxiomError> {
    let length = buffer.len().min(syscall::MAX_WRITE_LEN as usize);
    let count = syscall(
        syscall::READ,
        [raw(handle), buffer.as_mut_ptr() as u64, length as u64, 0, 0],
    )?;
    Ok(count as usize)
}

pub fn close(handle: Handle) -> Result<(), AxiomError> {
    syscall(syscall::CLOSE, [raw(handle), 0, 0, 0, 0]).map(|_| ())
}

pub fn duplicate(handle: Handle, rights: Rights) -> Result<Handle, AxiomError> {
    handle_from(syscall(
        syscall::DUPLICATE,
        [raw(handle), u64::from(rights.bits()), 0, 0, 0],
    )?)
}

pub fn yield_now() {
    let _ = syscall(syscall::YIELD, [0; 5]);
}

pub fn sleep(ticks: u64) {
    let _ = syscall(syscall::SLEEP, [ticks, 0, 0, 0, 0]);
}

/// Opens `path` beneath `directory` with the rights and options in `flags`
/// (`abi::fs`).
pub fn open(directory: Handle, path: &str, flags: u64) -> Result<Handle, AxiomError> {
    handle_from(syscall(
        syscall::OPEN,
        [
            raw(directory),
            path.as_ptr() as u64,
            path.len() as u64,
            flags,
            0,
        ],
    )?)
}

pub fn seek(file: Handle, offset: i64, whence: u64) -> Result<u64, AxiomError> {
    syscall(syscall::SEEK, [raw(file), offset as u64, whence, 0, 0])
}

pub fn truncate(file: Handle, length: u64) -> Result<(), AxiomError> {
    syscall(syscall::TRUNCATE, [raw(file), length, 0, 0, 0]).map(|_| ())
}

pub fn stat(handle: Handle) -> Result<Stat, AxiomError> {
    let mut record = [0u8; Stat::SIZE];
    syscall(
        syscall::STAT,
        [raw(handle), record.as_mut_ptr() as u64, 0, 0, 0],
    )?;
    Stat::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// One directory entry: its kind and name.
pub struct Entry {
    pub kind: NodeKind,
    name: [u8; MAX_NAME],
    len: usize,
}

impl Entry {
    pub fn name(&self) -> &str {
        self.name
            .get(..self.len)
            .and_then(|name| core::str::from_utf8(name).ok())
            .unwrap_or("?")
    }
}

/// The entry at `index` in `directory`, or `None` past the last.
pub fn readdir(directory: Handle, index: u64) -> Result<Option<Entry>, AxiomError> {
    let mut record = [0u8; DirEntry::HEADER_SIZE + MAX_NAME];
    let length = syscall(
        syscall::READDIR,
        [
            raw(directory),
            index,
            record.as_mut_ptr() as u64,
            record.len() as u64,
            0,
        ],
    )? as usize;
    if length == 0 {
        return Ok(None);
    }
    let record = record.get(..length).ok_or(AxiomError::InvalidArgument)?;
    let header = DirEntry::decode(record).ok_or(AxiomError::InvalidArgument)?;
    let mut entry = Entry {
        kind: header.kind,
        name: [0; MAX_NAME],
        len: header.name_len,
    };
    let name = record
        .get(DirEntry::HEADER_SIZE..DirEntry::HEADER_SIZE + header.name_len)
        .ok_or(AxiomError::InvalidArgument)?;
    entry
        .name
        .get_mut(..name.len())
        .ok_or(AxiomError::InvalidArgument)?
        .copy_from_slice(name);
    Ok(Some(entry))
}

fn path_call(number: u64, directory: Handle, path: &str) -> Result<(), AxiomError> {
    syscall(
        number,
        [
            raw(directory),
            path.as_ptr() as u64,
            path.len() as u64,
            0,
            0,
        ],
    )
    .map(|_| ())
}

pub fn mkdir(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::MKDIR, directory, path)
}

pub fn unlink(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::UNLINK, directory, path)
}

pub fn rmdir(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::RMDIR, directory, path)
}

pub fn rename(directory: Handle, from: &str, to: &str) -> Result<(), AxiomError> {
    syscall(
        syscall::RENAME,
        [
            raw(directory),
            from.as_ptr() as u64,
            from.len() as u64,
            to.as_ptr() as u64,
            to.len() as u64,
        ],
    )
    .map(|_| ())
}

/// Makes completed changes on the volume holding `handle`'s node durable.
pub fn sync(handle: Handle) -> Result<(), AxiomError> {
    syscall(syscall::SYNC, [raw(handle), 0, 0, 0, 0]).map(|_| ())
}

/// Creates a connected pair of channel endpoints (ADR 0020).
pub fn channel() -> Result<(Handle, Handle), AxiomError> {
    let (first, second) = abi::channel::split(syscall(syscall::CHANNEL, [0; 5])?);
    Ok((Handle::from_raw(first), Handle::from_raw(second)))
}

/// Queues `bytes` and the `grants` (handles with the rights the receiver
/// gets) for the other endpoint. Never blocks: `Busy` if its queue is full.
pub fn send(endpoint: Handle, bytes: &[u8], grants: &[Grant]) -> Result<(), AxiomError> {
    let mut records = [0u8; abi::channel::MAX_HANDLES * Grant::SIZE];
    if grants.len() > abi::channel::MAX_HANDLES {
        return Err(AxiomError::InvalidArgument);
    }
    let (chunks, _) = records.as_chunks_mut::<{ Grant::SIZE }>();
    for (grant, record) in grants.iter().zip(chunks.iter_mut()) {
        record.copy_from_slice(&grant.encode());
    }
    syscall(
        syscall::SEND,
        [
            raw(endpoint),
            bytes.as_ptr() as u64,
            bytes.len() as u64,
            records.as_ptr() as u64,
            grants.len() as u64,
        ],
    )
    .map(|_| ())
}

/// Takes the oldest message, blocking until there is one; returns its byte
/// count and fills `handles` with the handles it carried (returning their
/// count). `PeerClosed` once nothing is left and the other end is gone.
pub fn receive(
    endpoint: Handle,
    bytes: &mut [u8],
    handles: &mut [Handle],
) -> Result<(usize, usize), AxiomError> {
    let mut raw_handles = [0u32; abi::channel::MAX_HANDLES];
    let capacity = handles.len().min(abi::channel::MAX_HANDLES);
    let value = syscall(
        syscall::RECEIVE,
        [
            raw(endpoint),
            bytes.as_mut_ptr() as u64,
            bytes.len().min(syscall::MAX_WRITE_LEN as usize) as u64,
            raw_handles.as_mut_ptr() as u64,
            capacity as u64,
        ],
    )?;
    let (length, count) = abi::channel::split(value);
    for (slot, &raw_handle) in handles
        .iter_mut()
        .zip(raw_handles.iter())
        .take(count as usize)
    {
        *slot = Handle::from_raw(raw_handle);
    }
    Ok((length as usize, count as usize))
}

/// Blocks until one of `endpoints` (at most `abi::channel::MAX_WAIT`) has
/// a message or has lost its peer, and returns its index; `TimedOut` after
/// `timeout` ticks (`abi::channel::FOREVER` for none, 0 to poll).
pub fn wait_any(endpoints: &[Handle], timeout: u64) -> Result<usize, AxiomError> {
    let mut raw_handles = [0u32; abi::channel::MAX_WAIT];
    if endpoints.is_empty() || endpoints.len() > abi::channel::MAX_WAIT {
        return Err(AxiomError::InvalidArgument);
    }
    for (slot, handle) in raw_handles.iter_mut().zip(endpoints) {
        *slot = handle.to_raw();
    }
    let index = syscall(
        syscall::WAIT_ANY,
        [
            raw_handles.as_ptr() as u64,
            endpoints.len() as u64,
            timeout,
            0,
            0,
        ],
    )?;
    Ok(index as usize)
}

/// Hands one Ethernet frame to the network device (ADR 0022); `Busy` while
/// every transmit buffer is in flight.
pub fn net_send(device: Handle, frame: &[u8]) -> Result<(), AxiomError> {
    syscall(
        syscall::NET_SEND,
        [raw(device), frame.as_ptr() as u64, frame.len() as u64, 0, 0],
    )
    .map(|_| ())
}

/// Copies the oldest received frame into `buffer`; returns its length, or
/// `None` if none has arrived (wait with `wait_any`).
pub fn net_receive(device: Handle, buffer: &mut [u8]) -> Result<Option<usize>, AxiomError> {
    let length = buffer.len().min(abi::net::MAX_FRAME);
    let count = syscall(
        syscall::NET_RECEIVE,
        [raw(device), buffer.as_mut_ptr() as u64, length as u64, 0, 0],
    )?;
    Ok((count != 0).then_some(count as usize))
}

/// The network device's MAC address.
pub fn net_info(device: Handle) -> Result<abi::net::Info, AxiomError> {
    let mut record = [0u8; abi::net::Info::SIZE];
    syscall(
        syscall::NET_INFO,
        [raw(device), record.as_mut_ptr() as u64, 0, 0, 0],
    )?;
    abi::net::Info::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// Timer ticks since boot (100 per second), for the program's own
/// deadlines; timeouts passed to the kernel are relative.
pub fn ticks() -> u64 {
    syscall(syscall::TICKS, [0; 5]).unwrap_or(0)
}

/// UTC seconds since the Unix epoch (`abi::time::Civil::from_unix` gives
/// the date); `Unavailable` without a valid clock (M24).
pub fn time() -> Result<u64, AxiomError> {
    syscall(syscall::TIME, [0; 5])
}

/// Fills `buffer` from the kernel's entropy source, in pieces of at most
/// `MAX_RANDOM` bytes; `Unavailable` without a source, `Busy` if it failed
/// (M24). On an error the buffer may be partly filled.
pub fn random(buffer: &mut [u8]) -> Result<(), AxiomError> {
    for piece in buffer.chunks_mut(syscall::MAX_RANDOM as usize) {
        syscall(
            syscall::RANDOM,
            [piece.as_mut_ptr() as u64, piece.len() as u64, 0, 0, 0],
        )?;
    }
    Ok(())
}

/// Starts the program in `file` with `grants` and `args`; returns a
/// `Process` handle (READ only).
pub fn spawn(file: Handle, grants: &[Grant], args: &[u8]) -> Result<Handle, AxiomError> {
    let mut records = [0u8; MAX_GRANTS * Grant::SIZE];
    if grants.len() > MAX_GRANTS {
        return Err(AxiomError::InvalidArgument);
    }
    let (chunks, _) = records.as_chunks_mut::<{ Grant::SIZE }>();
    for (grant, record) in grants.iter().zip(chunks.iter_mut()) {
        record.copy_from_slice(&grant.encode());
    }
    handle_from(syscall(
        syscall::SPAWN,
        [
            raw(file),
            records.as_ptr() as u64,
            grants.len() as u64,
            args.as_ptr() as u64,
            args.len() as u64,
        ],
    )?)
}

/// Blocks until the process ends; returns how it ended.
pub fn wait(process: Handle) -> Result<ExitStatus, AxiomError> {
    let mut record = [0u8; ExitStatus::SIZE];
    syscall(
        syscall::WAIT,
        [raw(process), record.as_mut_ptr() as u64, 0, 0, 0],
    )?;
    ExitStatus::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// A zeroed static byte region (in `.bss`, so it costs pages but no file
/// bytes) that a program claims at most once. It stands in for a heap
/// allocation: `take` hands out the only reference there will ever be.
pub struct Region<const N: usize> {
    taken: AtomicBool,
    bytes: UnsafeCell<[u8; N]>,
}

// SAFETY: the bytes are reachable only through the one `&mut` that `take`
// returns, guarded by the atomic flag, so sharing the `Region` itself
// across threads gives no shared access to them.
unsafe impl<const N: usize> Sync for Region<N> {}

impl<const N: usize> Region<N> {
    pub const fn new() -> Self {
        Self {
            taken: AtomicBool::new(false),
            bytes: UnsafeCell::new([0; N]),
        }
    }

    /// The region's bytes, the first time; `None` afterwards.
    #[allow(
        clippy::mut_from_ref,
        reason = "the atomic flag makes this the only reference ever handed out"
    )]
    pub fn take(&'static self) -> Option<&'static mut [u8; N]> {
        if self.taken.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the flag was clear, so no reference to the bytes exists,
        // and it is now set, so none will be created again: this `&mut` is
        // unique for the rest of the program.
        Some(unsafe { &mut *self.bytes.get() })
    }
}

impl<const N: usize> Default for Region<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// A static value (in `.bss` or `.data`, not on the 64 KiB stack) that a
/// program claims at most once, like [`Region`] for any type: `take` hands
/// out the only reference there will ever be.
pub struct Static<T> {
    taken: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the value is reachable only through the one `&mut` that `take`
// returns, guarded by the atomic flag; `T: Send` lets that reference be
// used from whichever thread took it.
unsafe impl<T: Send> Sync for Static<T> {}

impl<T> Static<T> {
    pub const fn new(value: T) -> Self {
        Self {
            taken: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, the first time; `None` afterwards.
    #[allow(
        clippy::mut_from_ref,
        reason = "the atomic flag makes this the only reference ever handed out"
    )]
    pub fn take(&'static self) -> Option<&'static mut T> {
        if self.taken.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the flag was clear, so no reference to the value exists,
        // and it is now set, so none will be created again: this `&mut` is
        // unique for the rest of the program.
        Some(unsafe { &mut *self.value.get() })
    }
}

/// A console (or file) as a `fmt::Write` target. Write errors are dropped:
/// there is nowhere to report them.
pub struct Out(pub Handle);

impl fmt::Write for Out {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let _ = write_all(self.0, text.as_bytes());
        Ok(())
    }
}

/// A fixed buffer for formatting a panic message without a heap.
struct PanicBuffer {
    bytes: [u8; 192],
    len: usize,
}

impl fmt::Write for PanicBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if let Some(slot) = self.bytes.get_mut(self.len) {
                *slot = byte;
                self.len += 1;
            }
        }
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let console = CONSOLE.load(Ordering::Relaxed);
    if console != 0 {
        let mut buffer = PanicBuffer {
            bytes: [0; 192],
            len: 0,
        };
        let _ = fmt::Write::write_fmt(&mut buffer, format_args!("panic: {}\n", info.message()));
        let _ = write_all(
            Handle::from_raw(console),
            buffer.bytes.get(..buffer.len).unwrap_or(&[]),
        );
    }
    exit(PANIC_STATUS)
}
