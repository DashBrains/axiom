//! The runtime every Axiom user program links: the `_start` entry stub,
//! typed syscall wrappers, console output, the heap, and the panic handler.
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
//! The returned value is the exit status. The stack has 64 KiB. Larger data
//! goes on the [`heap`], or in a [`Static`] if it is too large to be built on
//! the stack first.
//!
//! Writing to one's own console cannot report its own failure, so console
//! output is best-effort: [`print!`], [`println!`], [`Out::print`], and
//! [`Out::put`] ignore errors, as does [`close_quietly`] for a handle the
//! program owns.

#![no_std]
#![expect(
    unsafe_code,
    reason = "the syscall gate, the naked entry stub, the exported `main!` symbol, and the \
              single-claim statics are inline assembly or rely on an invariant the compiler \
              cannot see"
)]

pub mod heap;
pub mod memory;
mod messages;
mod threads;
pub use messages::*;
pub use threads::*;

use core::arch::{asm, naked_asm};
use core::cell::UnsafeCell;
use core::fmt;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub use abi;
use abi::fs::{DirEntry, MAX_NAME, NodeKind, Stat};
use abi::process::{ExitStatus, Grant, MAX_ARGS, MAX_GRANTS};
use abi::{AxiomError, Handle, Rights, syscall};

/// The ABI version this program was built for. The program's linker script
/// keeps the section, and the loader and the image packer read it.
#[used]
#[unsafe(link_section = ".note.axiom")]
static ABI_NOTE: abi::version::Note = abi::version::NOTE;

/// Exit status after a panic.
pub const PANIC_STATUS: u64 = 101;

/// Bytes of a panic message that fit the buffer on the panicking stack;
/// the rest is cut.
const PANIC_MESSAGE_BYTES: usize = 192;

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

/// Writes formatted text to an [`Out`] (or a `&mut Out`), ignoring failure.
///
/// Like `write!`, but best-effort: see [`Out::print`].
#[macro_export]
macro_rules! print {
    ($out:expr, $($arg:tt)*) => {
        $out.print(::core::format_args!($($arg)*))
    };
}

/// Writes formatted text and a newline to an [`Out`] (or a `&mut Out`),
/// ignoring failure.
///
/// Like `writeln!`, but best-effort: see [`Out::print`].
#[macro_export]
macro_rules! println {
    ($out:expr) => {
        $out.print(::core::format_args!("\n"))
    };
    ($out:expr, $fmt:literal $($arg:tt)*) => {
        $out.print(::core::format_args!(::core::concat!($fmt, "\n") $($arg)*))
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
/// set by the entry convention (granted handles, then the argument bytes'
/// address and length). It never returns.
#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start() -> ! {
    naked_asm!("and rsp, -16", "call {}", "ud2", sym rust_start)
}

extern "C" fn rust_start(h0: u64, h1: u64, h2: u64, h3: u64, args: u64, len: u64) -> ! {
    let start = Start {
        handles: [granted(h0), granted(h1), granted(h2), granted(h3)],
        args: entry_arguments(args, len),
    };

    if let Some(console) = start.console() {
        CONSOLE.store(console.to_raw(), Ordering::Relaxed);
    }

    exit(axiom_main(&start))
}

/// A handle register of the entry convention; 0 means the slot is empty.
fn granted(raw: u64) -> Option<Handle> {
    let raw = u32::try_from(raw).ok()?;
    if raw == 0 {
        return None;
    }

    Some(Handle::from_raw(raw))
}

/// The argument bytes the kernel copied to `pointer`; empty if there are
/// none or the registers are out of range.
fn entry_arguments(pointer: u64, length: u64) -> &'static [u8] {
    let (Ok(pointer), Ok(length)) = (usize::try_from(pointer), usize::try_from(length)) else {
        return &[];
    };
    if length == 0 || length > MAX_ARGS || pointer == 0 {
        return &[];
    }

    let start: *const u8 = core::ptr::with_exposed_provenance(pointer);

    // SAFETY: by the entry convention, the kernel copied `length` argument
    // bytes to `pointer`, inside this process's stack, which stays mapped for
    // the process's lifetime and is never written again by the kernel.
    // Nothing here writes to it either.
    unsafe { core::slice::from_raw_parts(start, length) }
}

/// Makes a syscall with up to five arguments; returns `rdx` on success.
fn syscall(number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    let [first, second, third, fourth, fifth] = args;
    syscall_six(number, [first, second, third, fourth, fifth, 0])
}

/// Makes a syscall with six arguments; returns `rdx` on success.
fn syscall_six(number: u64, args: [u64; 6]) -> Result<u64, AxiomError> {
    let [first, second, third, fourth, fifth, sixth] = args;
    let status: u64;
    let value: u64;

    // SAFETY: `int 0x80` is the Axiom syscall gate. By the ABI in
    // `abi::syscall`, it reads rax, rdi, rsi, rdx, r10, r8, and r9, writes the
    // status to rax and the value to rdx, and preserves every other register.
    // Any memory it touches was validated by the kernel as this process's.
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => status,
            in("rdi") first,
            in("rsi") second,
            inlateout("rdx") third => value,
            in("r10") fourth,
            in("r8") fifth,
            in("r9") sixth,
            options(nostack),
        );
    }

    if status == syscall::STATUS_OK {
        return Ok(value);
    }

    let error = u32::try_from(status)
        .ok()
        .and_then(AxiomError::from_code)
        .unwrap_or(AxiomError::InvalidArgument);
    Err(error)
}

/// Drops a result whose failure the caller cannot act on.
///
/// The one place this runtime discards a `Result`: console output, closing
/// an owned handle, `yield_now`, `sleep`, and the final `exit` have nothing
/// to do with an error.
#[expect(
    clippy::let_underscore_must_use,
    reason = "the single, deliberate discard of a failure no caller can act on"
)]
fn best_effort<T, E>(result: Result<T, E>) {
    let _ = result;
}

/// A handle as a syscall register value.
fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// A length or address as a syscall register value.
fn word(value: usize) -> u64 {
    const { assert!(size_of::<usize>() <= size_of::<u64>()) };

    value as u64
}

/// A syscall return value as a length or count.
fn count_from(value: u64) -> Result<usize, AxiomError> {
    usize::try_from(value).map_err(|_| AxiomError::InvalidArgument)
}

/// The address of `items`, for the kernel to read.
fn address<T>(items: &[T]) -> u64 {
    word(items.as_ptr().expose_provenance())
}

/// The address of `items`, for the kernel to write.
fn address_mut<T>(items: &mut [T]) -> u64 {
    word(items.as_mut_ptr().expose_provenance())
}

/// A syscall return value as a handle.
fn handle_from(value: u64) -> Result<Handle, AxiomError> {
    u32::try_from(value)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Ends the program with `code`.
pub fn exit(code: u64) -> ! {
    best_effort(syscall(syscall::EXIT, [code, 0, 0, 0, 0]));

    // `exit` never returns; if it somehow did, fault rather than continue.
    // SAFETY: `ud2` raises #UD, which the kernel contains.
    unsafe { asm!("ud2", options(nomem, nostack, noreturn)) }
}

/// Writes up to `MAX_WRITE_LEN` bytes; returns the count written.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live; `AccessDenied` if it lacks
/// `WRITE`; `WrongKind` for an object that cannot be written.
pub fn write(handle: Handle, bytes: &[u8]) -> Result<usize, AxiomError> {
    let length = word(bytes.len()).min(syscall::MAX_WRITE_LEN);
    let count = syscall(syscall::WRITE, [raw(handle), address(bytes), length, 0, 0])?;

    count_from(count)
}

/// Writes all of `bytes`, in chunks.
///
/// # Errors
///
/// The first error from [`write`]; `InvalidArgument` if a write makes no
/// progress.
pub fn write_all(handle: Handle, mut bytes: &[u8]) -> Result<(), AxiomError> {
    while !bytes.is_empty() {
        let count = write(handle, bytes)?;
        if count == 0 {
            return Err(AxiomError::InvalidArgument);
        }

        bytes = bytes.get(count..).ok_or(AxiomError::InvalidArgument)?;
    }

    Ok(())
}

/// Reads up to `buffer.len()` (at most `MAX_WRITE_LEN`) bytes. Console reads
/// block until input arrives; file reads return 0 at end of file.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live; `AccessDenied` if it lacks
/// `READ`; `WrongKind` for an object that cannot be read.
pub fn read(handle: Handle, buffer: &mut [u8]) -> Result<usize, AxiomError> {
    let length = word(buffer.len()).min(syscall::MAX_WRITE_LEN);
    let count = syscall(
        syscall::READ,
        [raw(handle), address_mut(buffer), length, 0, 0],
    )?;

    count_from(count)
}

/// Closes `handle`.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live.
pub fn close(handle: Handle) -> Result<(), AxiomError> {
    syscall(syscall::CLOSE, [raw(handle), 0, 0, 0, 0]).map(|_| ())
}

/// Closes `handle`, ignoring failure.
///
/// Closing a handle the program owns fails only if the handle is not live,
/// which is a program bug that nothing can repair at this point.
pub fn close_quietly(handle: Handle) {
    best_effort(close(handle));
}

/// Makes a second handle to the same object, holding `rights`.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live; `AccessDenied` if it lacks
/// `DUPLICATE` or `rights` is not a subset of its own.
pub fn duplicate(handle: Handle, rights: Rights) -> Result<Handle, AxiomError> {
    let duplicate = syscall(
        syscall::DUPLICATE,
        [raw(handle), u64::from(rights.bits()), 0, 0, 0],
    )?;

    handle_from(duplicate)
}

/// Gives up the rest of the time slice.
pub fn yield_now() {
    best_effort(syscall(syscall::YIELD, [0; 5]));
}

/// Sleeps for `ticks` timer ticks.
pub fn sleep(ticks: u64) {
    best_effort(syscall(syscall::SLEEP, [ticks, 0, 0, 0, 0]));
}

/// Opens `path` beneath `directory` with the rights and options in `flags`
/// (`abi::fs`).
///
/// # Errors
///
/// The file system's error, such as `NotFound` or `AccessDenied`.
pub fn open(directory: Handle, path: &str, flags: u64) -> Result<Handle, AxiomError> {
    let opened = syscall(
        syscall::OPEN,
        [
            raw(directory),
            address(path.as_bytes()),
            word(path.len()),
            flags,
            0,
        ],
    )?;

    handle_from(opened)
}

/// Moves the file's position and returns the new one. `whence` is one of
/// the `abi::fs` seek origins.
///
/// # Errors
///
/// `InvalidArgument` for a position before the start or an unknown
/// `whence`; `InvalidHandle` if `file` is not a live file.
pub fn seek(file: Handle, offset: i64, whence: u64) -> Result<u64, AxiomError> {
    syscall(
        syscall::SEEK,
        [raw(file), offset.cast_unsigned(), whence, 0, 0],
    )
}

/// Sets the file's length to `length`.
///
/// # Errors
///
/// The file system's error, such as `AccessDenied` without `WRITE` or
/// `NoSpace`.
pub fn truncate(file: Handle, length: u64) -> Result<(), AxiomError> {
    syscall(syscall::TRUNCATE, [raw(file), length, 0, 0, 0]).map(|_| ())
}

/// The node's kind and size.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live; `InvalidArgument` if the kernel
/// returns a record that does not decode.
pub fn stat(handle: Handle) -> Result<Stat, AxiomError> {
    let mut record = [0u8; Stat::SIZE];
    syscall(
        syscall::STAT,
        [raw(handle), address_mut(&mut record), 0, 0, 0],
    )?;

    Stat::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// One directory entry: its kind and name.
pub struct Entry {
    /// What the entry is.
    pub kind: NodeKind,
    name: [u8; MAX_NAME],
    len: usize,
}

impl Entry {
    /// The entry's name; `"?"` if it is not UTF-8.
    pub fn name(&self) -> &str {
        self.name
            .get(..self.len)
            .and_then(|name| core::str::from_utf8(name).ok())
            .unwrap_or("?")
    }
}

/// The entry at `index` in `directory`, or `None` past the last.
///
/// # Errors
///
/// `InvalidHandle` if `directory` is not a live directory;
/// `InvalidArgument` if the kernel returns a record that does not decode.
pub fn readdir(directory: Handle, index: u64) -> Result<Option<Entry>, AxiomError> {
    let mut record = [0u8; DirEntry::HEADER_SIZE + MAX_NAME];
    let length = syscall(
        syscall::READDIR,
        [
            raw(directory),
            index,
            address_mut(&mut record),
            word(record.len()),
            0,
        ],
    )?;
    let length = count_from(length)?;
    if length == 0 {
        return Ok(None);
    }

    let record = record.get(..length).ok_or(AxiomError::InvalidArgument)?;
    let header = DirEntry::decode(record).ok_or(AxiomError::InvalidArgument)?;
    let name_end = DirEntry::HEADER_SIZE
        .checked_add(header.name_len)
        .ok_or(AxiomError::InvalidArgument)?;
    let name = record
        .get(DirEntry::HEADER_SIZE..name_end)
        .ok_or(AxiomError::InvalidArgument)?;

    let mut entry = Entry {
        kind: header.kind,
        name: [0; MAX_NAME],
        len: header.name_len,
    };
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
            address(path.as_bytes()),
            word(path.len()),
            0,
            0,
        ],
    )
    .map(|_| ())
}

/// Creates the directory `path` beneath `directory`.
///
/// # Errors
///
/// The file system's error, such as `AlreadyExists`, `NotFound`, or
/// `NoSpace`.
pub fn mkdir(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::MKDIR, directory, path)
}

/// Removes the file `path` beneath `directory`.
///
/// # Errors
///
/// The file system's error, such as `NotFound` or `AccessDenied`.
pub fn unlink(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::UNLINK, directory, path)
}

/// Removes the empty directory `path` beneath `directory`.
///
/// # Errors
///
/// The file system's error, such as `NotFound` or `NotEmpty`.
pub fn rmdir(directory: Handle, path: &str) -> Result<(), AxiomError> {
    path_call(syscall::RMDIR, directory, path)
}

/// Renames `from` to `to`, both beneath `directory`.
///
/// # Errors
///
/// The file system's error, such as `NotFound`, `AlreadyExists`, or
/// `AccessDenied`.
pub fn rename(directory: Handle, from: &str, to: &str) -> Result<(), AxiomError> {
    syscall(
        syscall::RENAME,
        [
            raw(directory),
            address(from.as_bytes()),
            word(from.len()),
            address(to.as_bytes()),
            word(to.len()),
        ],
    )
    .map(|_| ())
}

/// Makes completed changes on the volume holding `handle`'s node durable.
///
/// # Errors
///
/// `InvalidHandle` if `handle` is not live; the volume's error if it cannot
/// write.
pub fn sync(handle: Handle) -> Result<(), AxiomError> {
    syscall(syscall::SYNC, [raw(handle), 0, 0, 0, 0]).map(|_| ())
}

/// Creates a connected pair of channel endpoints.
///
/// # Errors
///
/// `OutOfMemory` when the handle table or kernel objects are exhausted.
pub fn channel() -> Result<(Handle, Handle), AxiomError> {
    let (first, second) = abi::channel::split(syscall(syscall::CHANNEL, [0; 5])?);

    Ok((Handle::from_raw(first), Handle::from_raw(second)))
}

/// Encodes `grants` as the records the kernel reads; `BYTES` is the buffer
/// for the most grants the call accepts.
fn encode_grants<const BYTES: usize>(grants: &[Grant]) -> Result<[u8; BYTES], AxiomError> {
    if grants.len() > BYTES / Grant::SIZE {
        return Err(AxiomError::InvalidArgument);
    }

    let mut records = [0u8; BYTES];
    let (chunks, _) = records.as_chunks_mut::<{ Grant::SIZE }>();
    for (grant, record) in grants.iter().zip(chunks.iter_mut()) {
        record.copy_from_slice(&grant.encode());
    }

    Ok(records)
}

/// Queues `bytes` and the `grants` (handles with the rights the receiver
/// gets) for the other endpoint. Never blocks.
///
/// # Errors
///
/// `Busy` if the other endpoint's queue is full; `InvalidArgument` for more
/// grants than a message carries; `PeerClosed` if the other end is gone; the
/// kernel's error for a grant the sender may not make.
pub fn send(endpoint: Handle, bytes: &[u8], grants: &[Grant]) -> Result<(), AxiomError> {
    let mut records = encode_grants::<{ abi::channel::MAX_HANDLES * Grant::SIZE }>(grants)?;

    syscall(
        syscall::SEND,
        [
            raw(endpoint),
            address(bytes),
            word(bytes.len()),
            address_mut(&mut records),
            word(grants.len()),
        ],
    )
    .map(|_| ())
}

/// Takes the oldest message, blocking until there is one; returns its byte
/// count and fills `handles` with the handles it carried (returning their
/// count).
///
/// # Errors
///
/// `PeerClosed` once nothing is left and the other end is gone;
/// `InvalidArgument` if the message does not fit `bytes`.
pub fn receive(
    endpoint: Handle,
    bytes: &mut [u8],
    handles: &mut [Handle],
) -> Result<(usize, usize), AxiomError> {
    let mut raw_handles = [0u32; abi::channel::MAX_HANDLES];
    let capacity = handles.len().min(abi::channel::MAX_HANDLES);
    let byte_capacity = word(bytes.len()).min(syscall::MAX_WRITE_LEN);

    let value = syscall(
        syscall::RECEIVE,
        [
            raw(endpoint),
            address_mut(bytes),
            byte_capacity,
            address_mut(&mut raw_handles),
            word(capacity),
        ],
    )?;
    let (length, count) = abi::channel::split(value);
    let length = count_from(u64::from(length))?;
    let count = count_from(u64::from(count))?;

    for (slot, &raw_handle) in handles.iter_mut().zip(raw_handles.iter()).take(count) {
        *slot = Handle::from_raw(raw_handle);
    }

    Ok((length, count))
}

/// Blocks until one of `endpoints` (at most `abi::channel::MAX_WAIT`) has
/// a message or has lost its peer, and returns its index.
///
/// `timeout` is in ticks: `abi::channel::FOREVER` for none, 0 to poll.
///
/// # Errors
///
/// `TimedOut` after `timeout` ticks; `InvalidArgument` for no endpoints or
/// more than `MAX_WAIT`.
pub fn wait_any(endpoints: &[Handle], timeout: u64) -> Result<usize, AxiomError> {
    if endpoints.is_empty() || endpoints.len() > abi::channel::MAX_WAIT {
        return Err(AxiomError::InvalidArgument);
    }

    let mut raw_handles = [0u32; abi::channel::MAX_WAIT];
    for (slot, handle) in raw_handles.iter_mut().zip(endpoints) {
        *slot = handle.to_raw();
    }

    let index = syscall(
        syscall::WAIT_ANY,
        [address(&raw_handles), word(endpoints.len()), timeout, 0, 0],
    )?;

    count_from(index)
}

/// Returns the index of the first ready channel entry. Receive is ready
/// when a message is queued or the peer is gone. Send is ready when the
/// peer has room or is gone. A second receive entry can signal cancellation.
/// Readiness does not reserve a message or queue slot.
///
/// The timeout is in ticks, with 0 to poll and `abi::channel::FOREVER` to
/// wait without a deadline.
///
/// # Errors
///
/// `TimedOut` if nothing is ready at the deadline, `InvalidArgument` for
/// an empty, oversized, or malformed set, and `Unsupported` for the
/// peer-reader condition on an old channel.
pub fn channel_wait(
    entries: &[abi::channel::WaitEntry],
    timeout: u64,
) -> Result<usize, AxiomError> {
    use abi::channel::{MAX_WAIT, WaitEntry};

    if entries.is_empty() || entries.len() > MAX_WAIT {
        return Err(AxiomError::InvalidArgument);
    }

    let mut records = [[0; WaitEntry::SIZE]; MAX_WAIT];
    for (record, entry) in records.iter_mut().zip(entries) {
        *record = entry.encode();
    }

    let index = syscall(
        syscall::CHANNEL_WAIT,
        [address(&records), word(entries.len()), timeout, 0, 0],
    )?;

    count_from(index)
}

/// Whether `handle` can join a [`wait_any`] set, which refuses the whole
/// set if one member is of the wrong kind or lacks `READ`.
///
/// A service checks a handle a client sent with this before keeping it. A
/// network device also passes; receiving a message from it then fails.
#[must_use]
pub fn is_waitable(handle: Handle) -> bool {
    matches!(wait_any(&[handle], 0), Ok(_) | Err(AxiomError::TimedOut))
}

/// Hands one Ethernet frame to the network device.
///
/// # Errors
///
/// `Busy` while every transmit buffer is in flight; `InvalidArgument` for a
/// frame outside the allowed sizes.
pub fn net_send(device: Handle, frame: &[u8]) -> Result<(), AxiomError> {
    syscall(
        syscall::NET_SEND,
        [raw(device), address(frame), word(frame.len()), 0, 0],
    )
    .map(|_| ())
}

/// Copies the oldest received frame into `buffer`; returns its length, or
/// `None` if none has arrived (wait with [`wait_any`]).
///
/// # Errors
///
/// `InvalidArgument` if the frame does not fit `buffer`; `InvalidHandle` if
/// `device` is not the network device.
pub fn net_receive(device: Handle, buffer: &mut [u8]) -> Result<Option<usize>, AxiomError> {
    let length = word(buffer.len().min(abi::net::MAX_FRAME));
    let count = syscall(
        syscall::NET_RECEIVE,
        [raw(device), address_mut(buffer), length, 0, 0],
    )?;
    if count == 0 {
        return Ok(None);
    }

    count_from(count).map(Some)
}

/// The network device's MAC address.
///
/// # Errors
///
/// `InvalidHandle` if `device` is not the network device; `InvalidArgument`
/// if the kernel returns a record that does not decode.
pub fn net_info(device: Handle) -> Result<abi::net::Info, AxiomError> {
    let mut record = [0u8; abi::net::Info::SIZE];
    syscall(
        syscall::NET_INFO,
        [raw(device), address_mut(&mut record), 0, 0, 0],
    )?;

    abi::net::Info::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// Timer ticks since boot (100 per second), for the program's own
/// deadlines; timeouts passed to the kernel are relative.
pub fn ticks() -> u64 {
    syscall(syscall::TICKS, [0; 5]).unwrap_or(0)
}

/// UTC seconds since the Unix epoch (`abi::time::Civil::from_unix` gives
/// the date).
///
/// # Errors
///
/// `Unavailable` without a valid clock.
pub fn time() -> Result<u64, AxiomError> {
    syscall(syscall::TIME, [0; 5])
}

/// Fills `buffer` from the kernel's entropy source, in pieces of at most
/// `MAX_RANDOM` bytes. On an error the buffer may be partly filled.
///
/// # Errors
///
/// `Unavailable` without a source; `Busy` if the source failed.
pub fn random(buffer: &mut [u8]) -> Result<(), AxiomError> {
    let piece_len = count_from(syscall::MAX_RANDOM)?;

    for piece in buffer.chunks_mut(piece_len) {
        syscall(
            syscall::RANDOM,
            [address_mut(piece), word(piece.len()), 0, 0, 0],
        )?;
    }

    Ok(())
}

/// Starts the program in `file` with `grants` and `args`; returns a
/// `Process` handle (READ only).
///
/// # Errors
///
/// `InvalidArgument` for more than `MAX_GRANTS` grants or a file that is not
/// a valid program; the kernel's error for a grant the caller may not make
/// or a program that cannot be loaded.
pub fn spawn(file: Handle, grants: &[Grant], args: &[u8]) -> Result<Handle, AxiomError> {
    let mut records = encode_grants::<{ MAX_GRANTS * Grant::SIZE }>(grants)?;

    let process = syscall(
        syscall::SPAWN,
        [
            raw(file),
            address_mut(&mut records),
            word(grants.len()),
            address(args),
            word(args.len()),
        ],
    )?;

    handle_from(process)
}

/// Blocks until the process ends; returns how it ended.
///
/// # Errors
///
/// `InvalidHandle` if `process` is not a live `Process` handle;
/// `InvalidArgument` if the kernel returns a record that does not decode.
pub fn wait(process: Handle) -> Result<ExitStatus, AxiomError> {
    let mut record = [0u8; ExitStatus::SIZE];
    syscall(
        syscall::WAIT,
        [raw(process), address_mut(&mut record), 0, 0, 0],
    )?;

    ExitStatus::decode(&record).ok_or(AxiomError::InvalidArgument)
}

/// Opens a channel to `service` by sending it `request` with the new
/// channel's far end; returns the near end.
///
/// The far end goes to the service with `READ` and `WRITE`; this program's
/// copy of it is closed whether or not the send succeeded.
///
/// # Errors
///
/// The errors of [`channel`] and [`send`]; on a failed send the near end is
/// closed too.
pub fn connect(service: Handle, request: &[u8]) -> Result<Handle, AxiomError> {
    let (near, far) = channel()?;
    let grant = Grant {
        handle: far,
        rights: Rights::READ | Rights::WRITE,
    };

    let sent = send(service, request, &[grant]);
    close_quietly(far);
    if let Err(error) = sent {
        close_quietly(near);
        return Err(error);
    }

    Ok(near)
}

/// An unsuccessful synchronous request to a native service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceRequestError {
    /// The kernel refused the send before queuing it.
    Channel(AxiomError),
    /// The send found a closed peer and no reply was queued.
    Gone,
    /// The request may have run, but its reply was lost or timed out.
    OutcomeUnknown,
}

impl fmt::Display for ServiceRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(error) => write!(f, "{error:?}"),
            Self::Gone => f.write_str("the service is gone"),
            Self::OutcomeUnknown => f.write_str("request outcome unknown"),
        }
    }
}

impl core::error::Error for ServiceRequestError {}

/// Receives a service message and releases any handles it carries. These
/// clients keep only the bytes and use the count to reject extra handles.
///
/// # Errors
///
/// Returns the errors of [`receive`].
pub fn receive_service(client: Handle, reply: &mut [u8]) -> Result<(usize, usize), AxiomError> {
    let mut handles = [Handle::from_raw(0); abi::channel::MAX_HANDLES];
    let (length, count) = receive(client, reply, &mut handles)?;
    for &handle in handles.iter().take(count) {
        close_quietly(handle);
    }

    Ok((length, count))
}

/// The payload, transfer grants and wait bound for one service request.
pub struct ServiceCall<'a> {
    pub request: &'a [u8],
    pub grants: &'a [Grant],
    pub timeout: u64,
}

/// Sends a synchronous request and takes its reply. A full or closed peer
/// cannot make the caller mistake a local timeout for a service outcome.
///
/// # Errors
///
/// Returns a service request error when the kernel refuses the send or a
/// reply does not arrive.
pub fn request_service(
    client: Handle,
    call: ServiceCall<'_>,
    reply: &mut [u8],
) -> Result<(usize, usize), ServiceRequestError> {
    let sent = send(client, call.request, call.grants);
    if let Err(error) = sent
        && error != AxiomError::PeerClosed
    {
        return Err(ServiceRequestError::Channel(error));
    }

    wait_any(&[client], call.timeout).map_err(|_| ServiceRequestError::OutcomeUnknown)?;
    receive_service(client, reply).map_err(|error| match (sent, error) {
        (Err(AxiomError::PeerClosed), AxiomError::PeerClosed) => ServiceRequestError::Gone,
        _ => ServiceRequestError::OutcomeUnknown,
    })
}

/// Connection negotiation failed before the client could send a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceConnectError {
    Channel(AxiomError),
    Refused(wire::Outcome),
    Malformed(wire::Error),
}

impl fmt::Display for ServiceConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channel(AxiomError::PeerClosed) => f.write_str("the service is gone"),
            Self::Channel(error) => write!(f, "{error:?}"),
            Self::Refused(outcome) => match wire::HelloStatus::from_code(outcome.0) {
                Some(wire::HelloStatus::Busy) => f.write_str("the service is busy"),
                Some(wire::HelloStatus::Unsupported) => f.write_str("unsupported protocol version"),
                Some(wire::HelloStatus::Accepted) | None => {
                    write!(f, "connection refused (outcome {})", outcome.0)
                }
            },
            Self::Malformed(error) => write!(f, "invalid connection reply ({error})"),
        }
    }
}

impl core::error::Error for ServiceConnectError {}

/// Opens a native service channel and waits for its HELLO reply.
///
/// # Errors
///
/// Returns a channel error, a refusal with the service's outcome, or a wire
/// error for a malformed reply. An unsuccessful connection is closed.
pub fn connect_service(
    service: Handle,
    version: wire::Version,
    timeout: u64,
) -> Result<Handle, ServiceConnectError> {
    let hello = wire::Hello::new(version);
    let client = connect(service, &hello.encode()).map_err(ServiceConnectError::Channel)?;

    let result = wait_any(&[client], timeout)
        .map_err(ServiceConnectError::Channel)
        .and_then(|_| {
            let mut bytes = [0; abi::channel::MAX_BYTES];
            let (length, count) =
                receive_service(client, &mut bytes).map_err(ServiceConnectError::Channel)?;

            let reply = wire::HelloReply::decode(hello, bytes.get(..length).unwrap_or(&[]), count)
                .map_err(ServiceConnectError::Malformed)?;
            if !reply.accepted() {
                return Err(ServiceConnectError::Refused(reply.status));
            }
            Ok(client)
        });
    if result.is_err() {
        close_quietly(client);
    }

    result
}

/// A static value (in `.bss` or `.data`, not on the 64 KiB stack) that a
/// program claims at most once: `take` hands out the only reference there
/// will ever be.
pub struct Static<T> {
    taken: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: the value is reachable only through the one `&mut` that `take`
// returns, guarded by the atomic flag; `T: Send` lets that reference be
// used from whichever thread took it.
unsafe impl<T: Send> Sync for Static<T> {}

impl<T> Static<T> {
    /// A static holding `value`, not yet claimed.
    pub const fn new(value: T) -> Self {
        Self {
            taken: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// The value, the first time; `None` afterwards.
    #[expect(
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

/// A console (or file) as a `fmt::Write` target. Writing is best-effort:
/// write errors are dropped, because there is nowhere to report them.
pub struct Out(pub Handle);

impl Out {
    /// Writes formatted text; the backing of [`print!`] and [`println!`].
    ///
    /// A failure to write to one's own console cannot be reported anywhere
    /// else, so it is ignored.
    pub fn print(&mut self, args: fmt::Arguments<'_>) {
        best_effort(fmt::Write::write_fmt(self, args));
    }

    /// Writes raw bytes, ignoring failure (see [`Out::print`]).
    pub fn put(&mut self, bytes: &[u8]) {
        best_effort(write_all(self.0, bytes));
    }
}

impl fmt::Write for Out {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.put(text.as_bytes());

        Ok(())
    }
}

/// A fixed buffer for formatting a panic message without a heap. Text past
/// its capacity is dropped.
struct PanicBuffer {
    bytes: [u8; PANIC_MESSAGE_BYTES],
    len: usize,
}

impl PanicBuffer {
    fn message(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }
}

impl fmt::Write for PanicBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            let Some(slot) = self.bytes.get_mut(self.len) else {
                break;
            };

            *slot = byte;
            self.len += 1;
        }

        Ok(())
    }
}

/// Whether the program is ending with a panic.
static IS_PANICKING: AtomicBool = AtomicBool::new(false);

/// Prints the message and ends the program. The message can run code of the
/// program, which can panic again. The program then ends without a message.
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    if IS_PANICKING.swap(true, Ordering::Relaxed) {
        exit(PANIC_STATUS);
    }

    let console = CONSOLE.load(Ordering::Relaxed);
    if console != 0 {
        let mut buffer = PanicBuffer {
            bytes: [0; PANIC_MESSAGE_BYTES],
            len: 0,
        };
        best_effort(fmt::Write::write_fmt(
            &mut buffer,
            format_args!("panic: {}\n", info.message()),
        ));
        Out(Handle::from_raw(console)).put(buffer.message());
    }

    exit(PANIC_STATUS)
}
