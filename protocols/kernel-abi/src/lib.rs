//! Stable, wire-safe types shared across Axiom's kernel boundary: handles,
//! rights, object kinds, errors, syscall numbers, file-system records, and
//! the process entry and spawn contract.
//!
//! Deliberately boring: plain values with fixed layouts, no dependencies, and
//! no kernel imports. Nothing here is a pointer or carries authority by
//! itself; the kernel validates every handle against its own table.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;
use core::ops::BitOr;

pub mod arch;
pub mod atomic;
pub mod clock;
pub mod conditions;
pub mod device;
pub mod fault;
pub mod job;
pub mod memory;
mod messages;
mod process_control;
mod record;
pub mod start;
pub mod thread;
pub mod version;
pub mod wait_set;

/// An opaque handle: bits 0–15 hold a slot index, bits 16–31 the slot's
/// generation. Generation 0 is never issued, so the raw value 0 is never a
/// valid handle. A handle is a token, never a pointer; holding one grants
/// nothing until the owning table validates it.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Handle(u32);

impl Handle {
    pub const fn new(index: u16, generation: u16) -> Self {
        Self(((generation as u32) << 16) | index as u32)
    }

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }

    pub const fn index(self) -> u16 {
        let [low, high, ..] = self.0.to_le_bytes();

        u16::from_le_bytes([low, high])
    }

    pub const fn generation(self) -> u16 {
        let [_, _, low, high] = self.0.to_le_bytes();

        u16::from_le_bytes([low, high])
    }
}

/// What a handle permits. Unknown bits are rejected by [`Rights::from_bits`].
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rights(u16);

impl Rights {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);
    pub const ADMIN: Self = Self(1 << 2);
    /// Permits duplicating the handle (with equal or fewer rights).
    pub const DUPLICATE: Self = Self(1 << 3);
    /// Permits an executable mapping of a memory object. Provisional.
    pub const EXECUTE: Self = Self(1 << 4);
    /// Permits granting the handle to another process. Provisional.
    pub const TRANSFER: Self = Self(1 << 5);
    pub const ALL: Self = Self(0b11_1111);
    /// The rights of ABI version 1.0. A program built for it can name no
    /// other.
    pub const VERSION_1: Self = Self(0b1111);

    const NAMES: [(Self, &'static str); 6] = [
        (Self::READ, "READ"),
        (Self::WRITE, "WRITE"),
        (Self::ADMIN, "ADMIN"),
        (Self::DUPLICATE, "DUPLICATE"),
        (Self::EXECUTE, "EXECUTE"),
        (Self::TRANSFER, "TRANSFER"),
    ];

    /// Rights from raw bits, or `None` if any unknown bit is set.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Whether every right in `other` is also in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl BitOr for Rights {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        self.union(other)
    }
}

impl fmt::Debug for Rights {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Rights(")?;

        let mut first = true;
        for (right, name) in Self::NAMES {
            if !self.contains(right) {
                continue;
            }

            if !first {
                f.write_str(" | ")?;
            }
            f.write_str(name)?;
            first = false;
        }
        if first {
            f.write_str("NONE")?;
        }

        f.write_str(")")
    }
}

/// The type of object a handle refers to.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ObjectKind {
    Task = 1,
    Channel = 2,
    /// A memory object ([`crate::memory`]), or the kernel's own heap.
    MemoryRegion = 3,
    Console = 4,
    /// A user process: address space, thread, and its own handle table.
    Process = 5,
    Thread = 6,
    AddressSpace = 7,
    /// An open-file description: a file node plus a shared offset.
    File = 8,
    /// An open directory node, the base for path operations beneath it.
    Directory = 9,
    /// The network device: raw Ethernet frames in and out.
    NetDevice = 10,
    /// A resource-accounting and policy job ([`crate::job`]).
    Job = 20,
    /// A receiver for stopped threads ([`crate::fault`]).
    FaultPort = 22,
    /// A set of objects to wait for together ([`crate::wait_set`]).
    WaitSet = 24,
    /// The list of all devices, from which they are assigned
    /// ([`crate::device`]).
    DevicesRoot = 30,
    /// One assigned device, for one use ([`crate::device`]).
    Device = 31,
    /// One interrupt of a device, for its driver ([`crate::device`]).
    Interrupt = 32,
    /// A fixed set of operations on shared ports ([`crate::device`]).
    MediatedPorts = 33,
}

impl ObjectKind {
    pub const ALL: [Self; 17] = [
        Self::Task,
        Self::Channel,
        Self::MemoryRegion,
        Self::Console,
        Self::Process,
        Self::Thread,
        Self::AddressSpace,
        Self::File,
        Self::Directory,
        Self::NetDevice,
        Self::Job,
        Self::FaultPort,
        Self::WaitSet,
        Self::DevicesRoot,
        Self::Device,
        Self::Interrupt,
        Self::MediatedPorts,
    ];

    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Task),
            2 => Some(Self::Channel),
            3 => Some(Self::MemoryRegion),
            4 => Some(Self::Console),
            5 => Some(Self::Process),
            6 => Some(Self::Thread),
            7 => Some(Self::AddressSpace),
            8 => Some(Self::File),
            9 => Some(Self::Directory),
            10 => Some(Self::NetDevice),
            20 => Some(Self::Job),
            22 => Some(Self::FaultPort),
            24 => Some(Self::WaitSet),
            30 => Some(Self::DevicesRoot),
            31 => Some(Self::Device),
            32 => Some(Self::Interrupt),
            33 => Some(Self::MediatedPorts),
            _ => None,
        }
    }

    /// Dense index into [`ObjectKind::ALL`].
    pub const fn index(self) -> usize {
        match self {
            Self::Task => 0,
            Self::Channel => 1,
            Self::MemoryRegion => 2,
            Self::Console => 3,
            Self::Process => 4,
            Self::Thread => 5,
            Self::AddressSpace => 6,
            Self::File => 7,
            Self::Directory => 8,
            Self::NetDevice => 9,
            Self::Job => 10,
            Self::FaultPort => 11,
            Self::WaitSet => 12,
            Self::DevicesRoot => 13,
            Self::Device => 14,
            Self::Interrupt => 15,
            Self::MediatedPorts => 16,
        }
    }
}

/// Errors reported across the kernel boundary. Codes are stable.
#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum AxiomError {
    /// No live object behind this handle (bad slot or stale generation).
    InvalidHandle = 1,
    /// The handle lacks a required right, or a request would add rights.
    AccessDenied = 2,
    /// A fixed-capacity resource (memory, frames, handle slots) is exhausted.
    OutOfMemory = 3,
    /// The resource is in a state that does not allow the operation now.
    Busy = 4,
    /// An argument is malformed or out of range.
    InvalidArgument = 5,
    /// The handle is valid but refers to a different kind of object.
    WrongKind = 6,
    /// No entry with that name exists.
    NotFound = 7,
    /// An entry with that name already exists.
    AlreadyExists = 8,
    /// A directory was required, but the node is a file.
    NotDirectory = 9,
    /// A file was required, but the node is a directory.
    IsDirectory = 10,
    /// The directory still has entries.
    NotEmpty = 11,
    /// A file-system limit (nodes, data, file size, directory entries) is
    /// reached.
    NoSpace = 12,
    /// The path is not valid UTF-8, contains NUL or control characters, is
    /// too long or too deep, has a too-long name, or escapes its base
    /// directory with `..`.
    InvalidPath = 13,
    /// The file system does not implement this operation.
    Unsupported = 14,
    /// The file is not a program this kernel can load (it fails ELF
    /// validation or is too large).
    InvalidImage = 15,
    /// The storage device failed or timed out.
    Io = 16,
    /// On-disk metadata failed validation: the file system refuses to
    /// interpret it.
    Corrupted = 17,
    /// The peer can no longer receive this send or supply another message.
    PeerClosed = 18,
    /// A wait's deadline passed before anything it waited for happened.
    TimedOut = 19,
    /// This machine has no such facility: no valid wall-clock reading, or
    /// no entropy source.
    Unavailable = 20,
    /// The program was built for a version of this ABI that the kernel does
    /// not serve (see [`version`]).
    AbiMismatch = 21,
    /// A page of the caller's memory that the call needs could not be
    /// supplied. The call had no effect.
    PageUnavailable = 22,
    /// The first queued message needs larger receive buffers.
    BufferTooSmall = 23,
    /// An endpoint cannot travel until a conflicting queued endpoint is received.
    TransferBlocked = 24,
    /// All 16 call entries on the endpoint are in use.
    TooManyCalls = 25,
    /// The request was queued and the caller cannot know its outcome.
    OutcomeUnknown = 128,
}

impl AxiomError {
    pub const fn code(self) -> u32 {
        self as u32
    }

    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::InvalidHandle),
            2 => Some(Self::AccessDenied),
            3 => Some(Self::OutOfMemory),
            4 => Some(Self::Busy),
            5 => Some(Self::InvalidArgument),
            6 => Some(Self::WrongKind),
            7 => Some(Self::NotFound),
            8 => Some(Self::AlreadyExists),
            9 => Some(Self::NotDirectory),
            10 => Some(Self::IsDirectory),
            11 => Some(Self::NotEmpty),
            12 => Some(Self::NoSpace),
            13 => Some(Self::InvalidPath),
            14 => Some(Self::Unsupported),
            15 => Some(Self::InvalidImage),
            16 => Some(Self::Io),
            17 => Some(Self::Corrupted),
            18 => Some(Self::PeerClosed),
            19 => Some(Self::TimedOut),
            20 => Some(Self::Unavailable),
            21 => Some(Self::AbiMismatch),
            22 => Some(Self::PageUnavailable),
            23 => Some(Self::BufferTooSmall),
            24 => Some(Self::TransferBlocked),
            25 => Some(Self::TooManyCalls),
            128 => Some(Self::OutcomeUnknown),
            _ => None,
        }
    }
}

impl fmt::Display for AxiomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self {
            Self::InvalidHandle => "invalid handle",
            Self::AccessDenied => "access denied",
            Self::OutOfMemory => "out of memory",
            Self::Busy => "busy",
            Self::InvalidArgument => "invalid argument",
            Self::WrongKind => "wrong kind of object",
            Self::NotFound => "not found",
            Self::AlreadyExists => "already exists",
            Self::NotDirectory => "not a directory",
            Self::IsDirectory => "is a directory",
            Self::NotEmpty => "directory not empty",
            Self::NoSpace => "no space left",
            Self::InvalidPath => "invalid path",
            Self::Unsupported => "unsupported operation",
            Self::InvalidImage => "invalid program image",
            Self::Io => "input/output error",
            Self::Corrupted => "corrupted metadata",
            Self::PeerClosed => "peer closed",
            Self::TimedOut => "timed out",
            Self::Unavailable => "unavailable",
            Self::AbiMismatch => "built for another kernel interface version",
            Self::PageUnavailable => "memory page unavailable",
            Self::BufferTooSmall => "message does not fit the receive buffers",
            Self::TransferBlocked => "endpoint transfer blocked",
            Self::TooManyCalls => "too many calls",
            Self::OutcomeUnknown => "call outcome unknown",
        };

        f.write_str(description)
    }
}

impl core::error::Error for AxiomError {}

/// System-call interface: `int 0x80` with a register convention.
///
/// - `rax` holds the syscall number.
/// - Arguments go in `rdi`, `rsi`, `rdx`, then `r10`, `r8`, `r9`.
/// - On return, `rax` holds the status ([`syscall::STATUS_OK`], or an
///   [`AxiomError`] code) and `rdx` holds the value.
///
/// A call with a buffer whose page is not in memory waits for the page.
/// It returns `PageUnavailable`, with no effect, if the page cannot be
/// supplied.
pub mod syscall {
    /// Software-interrupt vector of the syscall gate.
    pub const VECTOR: u8 = 0x80;
    /// `write(handle, pointer, length)`: writes bytes to a console or file
    /// handle (which needs `WRITE`) and returns the byte count in `rdx`. A
    /// file write is all or nothing, at the description's offset (or its end,
    /// in append mode), and advances the offset.
    pub const WRITE: u64 = 1;
    /// `exit(code)`: ends the calling user context; never returns.
    pub const EXIT: u64 = 2;
    /// `close(handle)`: closes a handle in the caller's table.
    pub const CLOSE: u64 = 3;
    /// `duplicate(handle, rights)`: a new handle to the same object with
    /// `rights`, a subset of the source's (which must hold `DUPLICATE`).
    /// A 1.0 caller naming `DUPLICATE` also preserves the source's
    /// `TRANSFER`, if present. Returns the new handle in `rdx`.
    pub const DUPLICATE: u64 = 4;
    /// `yield()`: gives up the CPU to the next runnable thread; returns when
    /// the caller is scheduled again.
    pub const YIELD: u64 = 5;
    /// `read(handle, pointer, length)`: reads into user memory from a console
    /// or file handle (which needs `READ`; the buffer must be user-writable),
    /// and returns the byte count in `rdx`. Console reads block until at
    /// least one byte is available, then return the bytes already available,
    /// up to `length`. File reads never block: they return up to `length`
    /// bytes from the offset, which they advance, and 0 at end of file.
    pub const READ: u64 = 6;
    /// `sleep(ticks)`: blocks for at least `ticks` timer ticks; `sleep(0)`
    /// yields.
    pub const SLEEP: u64 = 7;
    /// `open(directory, path, path_length, flags)`: opens `path` beneath a
    /// directory handle (which needs `READ`, and `WRITE` to create) with the
    /// rights and options in `flags` (see [`crate::fs`]). Returns a new
    /// `File` or `Directory` handle in `rdx`.
    /// A 1.0 caller naming `DUPLICATE` also preserves the base directory's
    /// `TRANSFER`, if present.
    pub const OPEN: u64 = 8;
    /// `seek(file, offset, whence)`: sets the file description's offset from
    /// the start, current offset, or end (`offset` is an `i64`). Returns the
    /// new offset in `rdx`.
    pub const SEEK: u64 = 9;
    /// `truncate(file, length)`: sets the file's size (needs `WRITE`);
    /// extended bytes read as zero.
    pub const TRUNCATE: u64 = 10;
    /// `stat(handle, pointer)`: writes a [`crate::fs::Stat`] record for a
    /// file or directory handle (which needs `READ`) to user memory.
    pub const STAT: u64 = 11;
    /// `readdir(directory, index, pointer, length)`: writes the entry at
    /// `index` (in name order) as a [`crate::fs::DirEntry`] record and returns
    /// its length in `rdx`, or 0 past the last entry. Needs `READ`.
    pub const READDIR: u64 = 12;
    /// `mkdir(directory, path, path_length)`: creates a directory (needs
    /// `READ` and `WRITE` on the base).
    pub const MKDIR: u64 = 13;
    /// `unlink(directory, path, path_length)`: removes a file's name (needs
    /// `READ` and `WRITE`); on the RAM file system the file lives on while
    /// it is open, and on `/disk` an open file is `Busy`.
    pub const UNLINK: u64 = 14;
    /// `rmdir(directory, path, path_length)`: removes an empty directory
    /// (needs `READ` and `WRITE`).
    pub const RMDIR: u64 = 15;
    /// `rename(directory, from, from_length, to, to_length)`: moves an entry
    /// beneath the same base (needs `READ` and `WRITE`). A file replaces an
    /// existing file atomically.
    pub const RENAME: u64 = 16;
    /// `spawn(file, grants, grant_count, args, args_length)`: loads the
    /// program in a file handle (which needs `READ`) as a new process and
    /// starts it. `grants` points to `grant_count` (at most
    /// [`crate::process::MAX_GRANTS`]) [`crate::process::Grant`] records;
    /// each delegates one of the caller's handles (which needs `DUPLICATE`,
    /// `TRANSFER`, and every requested right) into the child. A 1.0 caller
    /// naming `DUPLICATE` also grants the source's `TRANSFER`. `args` is at most
    /// [`crate::process::MAX_ARGS`] bytes, copied to the child. Returns a
    /// `Process` handle with `READ` in `rdx`; closing its last handle kills
    /// the child. `AbiMismatch` if the program was built for a version of
    /// this ABI that the kernel does not serve (see [`crate::version`]).
    pub const SPAWN: u64 = 17;
    /// `wait(process, pointer)`: blocks until the process has exited or
    /// faulted and its handles and memory are gone (the handle needs `READ`),
    /// then writes a [`crate::process::ExitStatus`] record to user memory.
    /// Waiting again returns the same status.
    pub const WAIT: u64 = 18;
    /// `sync(handle)`: makes every completed change on every mounted
    /// volume durable and marks it cleanly unmounted until its next change.
    /// The handle, a file or directory handle with `WRITE`, is
    /// the caller's authority. `Io` if the device failed, now or since the
    /// last sync.
    pub const SYNC: u64 = 19;
    /// `channel()`: creates a connected pair of channel endpoints and
    /// returns their handles in `rdx` (the first in the low 32 bits, the
    /// second in the high 32), each with [`crate::channel::ENDPOINT_RIGHTS`].
    pub const CHANNEL: u64 = 20;
    /// `send(endpoint, pointer, length, grants, grant_count)`: queues a
    /// message for the other endpoint (the handle needs `WRITE`): `length`
    /// bytes (at most [`crate::channel::MAX_BYTES`]) and up to
    /// [`crate::channel::MAX_HANDLES`] handles, given as
    /// [`crate::process::Grant`] records like `spawn`'s (each source needs
    /// `DUPLICATE`, `TRANSFER`, and every right it passes on). A 1.0 caller
    /// naming `DUPLICATE` also grants the source's `TRANSFER`. A channel endpoint can be
    /// sent unless it is the destination itself
    /// (`InvalidArgument`), its own queue holds endpoints, or the
    /// destination sits in a queue (`Busy`). Never blocks: a full queue is
    /// `Busy`, a closed peer `PeerClosed`. Nothing is queued unless
    /// everything is valid.
    pub const SEND: u64 = 21;
    /// `receive(endpoint, pointer, length, handles, handle_count)`: takes the
    /// oldest message (the handle needs `READ`), blocking until there is
    /// one. Writes its bytes to `pointer` and its new handles (u32 each) to
    /// `handles`, and returns the byte count in the low 32 bits of `rdx` and
    /// the handle count in the high 32. A message larger than `length` or
    /// with more than `handle_count` handles is `InvalidArgument` and stays
    /// queued. `PeerClosed` once the queue is empty and the other endpoint
    /// is gone.
    pub const RECEIVE: u64 = 22;
    /// `wait_any(handles, count, timeout)`: blocks until one of `count`
    /// (1 to [`crate::channel::MAX_WAIT`]) handles, each holding `READ`, is
    /// ready, and returns the first such index in `rdx`: a channel endpoint
    /// with a message or without its peer, or the network device with a
    /// received frame. Takes nothing from any queue. `timeout` is in timer
    /// ticks ([`crate::channel::FOREVER`] for none, 0 to poll); once it
    /// passes, `TimedOut`.
    pub const WAIT_ANY: u64 = 23;
    /// `net_send(device, pointer, length)`: hands one Ethernet frame of
    /// [`crate::net::MIN_FRAME`] to [`crate::net::MAX_FRAME`] bytes
    /// (destination, source, type, payload; no FCS) to the network device
    /// (the handle needs `WRITE`). Never blocks: `Busy` while every
    /// transmit buffer is in flight.
    pub const NET_SEND: u64 = 24;
    /// `net_receive(device, pointer, length)`: copies the oldest received
    /// frame to user memory (the handle needs `READ`) and returns its length
    /// in `rdx`, or 0 if none has arrived. Never blocks: wait with
    /// `wait_any`. A frame longer than `length` is `InvalidArgument` and
    /// stays.
    pub const NET_RECEIVE: u64 = 25;
    /// `net_info(device, pointer)`: writes a [`crate::net::Info`] record
    /// (the handle needs `READ`).
    pub const NET_INFO: u64 = 26;
    /// `ticks()`: returns in `rdx` the timer ticks since boot (100 per
    /// second), for a program's own deadlines. The times that `sleep` and
    /// `wait_any` take stay relative. It is the clock
    /// [`crate::clock::MONOTONIC`] in another unit.
    pub const TICKS: u64 = 27;
    /// `time()`: returns in `rdx` the UTC time in whole seconds since the
    /// Unix epoch (see [`crate::time`]): the CMOS clock as read at boot,
    /// plus the timer ticks since. `Unavailable` if the clock's reading at
    /// boot was not a valid date and time up to April 2262. It is the clock
    /// [`crate::clock::UTC`] in whole seconds.
    pub const TIME: u64 = 28;
    /// `random(pointer, length)`: fills `length` bytes of user memory (at
    /// most [`MAX_RANDOM`]; the buffer must be user-writable) from the
    /// kernel's entropy source, and returns `length` in `rdx`. All or
    /// nothing: `Unavailable` if the machine has no source, `Busy` if the
    /// source failed every bounded retry (try again later). There is no
    /// fallback.
    pub const RANDOM: u64 = 29;
    /// Provisional calls have numbers from here up. Only a program built for
    /// a provisional version of the ABI (1.n with n above 0) reaches them;
    /// any other gets `InvalidArgument`, as for every unknown number.
    pub const PROVISIONAL: u64 = 64;
    /// `memory_create(size, rights, flags)`: creates a memory object of
    /// `size` bytes that read as zero, and returns a handle to it with
    /// `rights`, any subset of [`crate::memory::OBJECT_RIGHTS`]. `flags` is
    /// 0. The object lives while a handle or a mapping refers to it. Every
    /// page is committed, or the call is `OutOfMemory`.
    pub const MEMORY_CREATE: u64 = PROVISIONAL;
    /// `memory_info(object, pointer)`: writes a
    /// [`crate::memory::MemoryInfo`] record (the handle needs `READ`).
    pub const MEMORY_INFO: u64 = PROVISIONAL + 1;
    /// `address_space_self()`: returns a handle to the caller's own address
    /// space with [`crate::memory::SPACE_RIGHTS`].
    pub const ADDRESS_SPACE_SELF: u64 = PROVISIONAL + 2;
    /// `address_space_info(space, pointer)`: writes a
    /// [`crate::memory::AddressSpaceInfo`] record (the handle needs `READ`).
    pub const ADDRESS_SPACE_INFO: u64 = PROVISIONAL + 3;
    /// `address_space_map(space, pointer)`: maps part of a memory object as
    /// the [`crate::memory::MapRequest`] at `pointer` says, and returns the
    /// address. `space` needs `WRITE`, and the object's handle the right for
    /// each permission in the maximum. `AlreadyExists` if a fixed address
    /// touches a mapping or a reservation, `NotFound` if a range that should
    /// be reserved is not.
    pub const ADDRESS_SPACE_MAP: u64 = PROVISIONAL + 4;
    /// `address_space_reserve(space, address, length)`: reserves a range
    /// without memory, at `address` or, for 0, where the kernel chooses, and
    /// returns its address (the handle needs `WRITE`).
    pub const ADDRESS_SPACE_RESERVE: u64 = PROVISIONAL + 5;
    /// `address_space_unmap(space, address, length, flags)`: takes the pages
    /// of any mix of mapped and reserved ranges away (the handle needs
    /// `WRITE`). The range is free afterward, or, with
    /// [`crate::memory::UNMAP_TO_RESERVED`], one reservation. `NotFound` if a
    /// page of it is free.
    pub const ADDRESS_SPACE_UNMAP: u64 = PROVISIONAL + 6;
    /// `address_space_query(space, address, pointer)`: writes a
    /// [`crate::memory::RegionInfo`] record for the whole range around any
    /// address (the handle needs `READ`).
    pub const ADDRESS_SPACE_QUERY: u64 = PROVISIONAL + 7;
    /// `address_space_protect(space, address, length, permissions)`: gives
    /// every page of the range the [`crate::memory::Permissions`] (the handle
    /// needs `WRITE`). The range can be part of a mapping, or cover several.
    /// `NotFound` if a page of it is not mapped, and `AccessDenied` for
    /// permissions above the maximum of a mapping. When the call returns, no
    /// thread can use the old permissions, and code in the range can run.
    pub const ADDRESS_SPACE_PROTECT: u64 = PROVISIONAL + 8;

    // `PROVISIONAL + 9` had `channel_wait`. No call gets this number again.
    /// `channel_create(max_bytes, max_handles, pair)`.
    pub const CHANNEL_CREATE: u64 = PROVISIONAL + 10;
    /// `channel_send(endpoint, bytes, length, transfers, count)`.
    pub const CHANNEL_SEND: u64 = PROVISIONAL + 11;
    /// `channel_receive(endpoint, bytes, capacity, handles, count, info)`.
    pub const CHANNEL_RECEIVE: u64 = PROVISIONAL + 12;
    /// `handle_info(handle, info)`.
    pub const HANDLE_INFO: u64 = PROVISIONAL + 13;
    /// `channel_call(endpoint, request, deadline)`: sends a request and waits
    /// for its reply (see [`crate::clock`] for the deadline). If the deadline
    /// has passed before the request is queued, the call returns `TimedOut`
    /// without an effect.
    pub const CHANNEL_CALL: u64 = PROVISIONAL + 14;
    /// `thread_self()`: returns a handle to the calling thread with
    /// [`crate::thread::RIGHTS`].
    pub const THREAD_SELF: u64 = PROVISIONAL + 15;
    /// `thread_create(process, flags, name)`: creates a stopped thread and
    /// returns a handle to it. Process 0 means the caller's own process.
    /// A process handle needs `WRITE` and limits the thread handle's rights.
    /// Flags are 0. A name pointer of 0 supplies an empty name.
    pub const THREAD_CREATE: u64 = PROVISIONAL + 16;
    /// `thread_start(thread, pointer)`: starts a created thread as the
    /// `ThreadStart` of the architecture at `pointer` says (the handle needs
    /// `ADMIN`). `AlreadyExists` if it was started, and `NotFound` if it has
    /// stopped.
    pub const THREAD_START: u64 = PROVISIONAL + 17;
    /// `thread_exit(code)`: ends the calling thread. With the last one, the
    /// process ends with code 0. Does not return.
    pub const THREAD_EXIT: u64 = PROVISIONAL + 18;
    /// `thread_wait(thread, deadline, pointer)`: blocks until the thread has
    /// stopped and writes a [`crate::thread::ThreadExit`] record (the handle
    /// needs `READ`). See [`crate::clock`] for the deadline.
    /// `InvalidArgument` for the calling thread itself.
    pub const THREAD_WAIT: u64 = PROVISIONAL + 19;
    // `PROVISIONAL + 20` belongs to the architecture, see `crate::arch`.
    /// `device_info(root or device, index, pointer)`: writes a
    /// [`crate::device::DeviceInfo`] record (the handle needs `READ`). On the
    /// root the index counts all functions of the machine, on a device those
    /// of the device. `NotFound` for an index past the last one.
    pub const DEVICE_INFO: u64 = PROVISIONAL + 21;
    /// `device_assign(root, number)`: gives the device with this number to
    /// the caller and returns a handle to it with
    /// [`crate::device::RIGHTS`] (the root needs `ADMIN`). The kernel resets
    /// the device meanwhile, see `device_wait`. `NotFound` if there is no such
    /// function, `Busy` if it has an owner, and `Unsupported` if the kernel
    /// cannot give it out, for example because one of its memory BARs has no
    /// address of its own. A stuck device can be assigned again.
    pub const DEVICE_ASSIGN: u64 = PROVISIONAL + 22;
    /// `device_start(device)`: makes the caller's process the driver of a device
    /// that is ready (the handle needs `WRITE`). Only the driver can use the
    /// device. From now on it answers to its memory addresses, can use memory, and
    /// can send the interrupts of `interrupt_create`. It answers to its ports too, if
    /// no other device can have one of them. `Busy` while the device is preparing,
    /// `AlreadyExists` if it has a driver, `NotFound` once it is stopping, ended, or
    /// stuck, and `Unavailable` if the device does not take what the kernel writes.
    pub const DEVICE_START: u64 = PROVISIONAL + 23;
    /// `device_stop(device)`: ends the use of the device, for any process with
    /// the handle (it needs `ADMIN`). The kernel resets the device, see
    /// `device_wait`. If the use is over or the device is stuck, nothing
    /// changes. A device also stops when its driver ends, or when its last
    /// handle closes.
    pub const DEVICE_STOP: u64 = PROVISIONAL + 24;
    /// `device_wait(device, deadline)`: blocks while the device is preparing or
    /// stopping and returns its [`crate::device::DeviceState`] (the handle
    /// needs `READ`). See [`crate::clock`] for the deadline.
    pub const DEVICE_WAIT: u64 = PROVISIONAL + 25;
    /// `device_config_read(device, function, offset, width)`: returns 1, 2, or 4
    /// bytes from the first [`crate::device::CONFIG_SIZE`] of the configuration
    /// space of one function (the handle needs `READ`, and the caller's process
    /// must be the driver). `InvalidArgument` for another width or an offset
    /// that is not a multiple of it, `NotFound` if the device is not running
    /// or has no such function, and `AccessDenied` for another process.
    pub const DEVICE_CONFIG_READ: u64 = PROVISIONAL + 26;
    /// `device_memory(device, bar, offset, length, rights)`: returns a handle to
    /// a memory object that shows whole pages of a memory BAR (the handle needs
    /// `WRITE`, and the caller's process must be the driver). `bar` is the
    /// function times 256 plus the number of the BAR, and `rights` is `READ`,
    /// `WRITE`, or both. The object has the kind
    /// [`crate::memory::KIND_DEVICE`]. Only the driver can map it, uncached and
    /// never executable, and its handle can be neither copied nor sent.
    /// `NotFound` if the device is not running or has no such BAR,
    /// `AccessDenied` for another process and for pages with the interrupt
    /// table of the device, and `Unsupported` for pages that the kernel cannot
    /// give out.
    pub const DEVICE_MEMORY: u64 = PROVISIONAL + 27;
    /// `device_ports(device, bar)`: opens an I/O BAR for the caller's process
    /// and returns its first port. The handle needs `WRITE`, and the caller's
    /// process must be the driver. The device's teardown closes the range.
    /// `NotFound` for a device that is not running or has no such I/O BAR,
    /// `AccessDenied` for a process other than the driver, `Unsupported` for
    /// a BAR the kernel cannot give out, `AlreadyExists` for an open range,
    /// and `OutOfMemory` at the process's limit of eight ranges.
    pub const DEVICE_PORTS: u64 = PROVISIONAL + 28;
    /// `device_pin(device, request)`: lets the device use whole pages of a memory
    /// object, as the [`crate::device::PinRequest`] at `request` says, and writes one
    /// device address for each page (the handle needs `WRITE`, and the caller's process
    /// must be the driver). The pages stay out of any other use until the device is
    /// reset, also if the program unmaps them, closes the object, or ends. `NotFound` if
    /// the device is not running, `AccessDenied` for another process, `Unsupported` for
    /// an object that is not [`crate::memory::KIND_ANONYMOUS`], `InvalidArgument` for a
    /// range that leaves the object, and `OutOfMemory` at a limit of the device.
    pub const DEVICE_PIN: u64 = PROVISIONAL + 29;
    /// `interrupt_create(device_or_ports, index)`: returns a handle to one interrupt of the
    /// device (the handle needs `WRITE`, and the caller's process must be the
    /// driver). `index` is the function times 65,536 plus the entry of its MSI-X
    /// table. With the serial input grant (`READ`), index zero takes ownership
    /// of the receiver until the interrupt handle is closed. The new handle
    /// has only `READ`, so it can be neither copied nor sent.
    /// `NotFound` if the device is not running or has no such entry,
    /// `AccessDenied` for another process, `AlreadyExists` if the entry has an
    /// interrupt, `OutOfMemory` also over
    /// [`crate::device::MAX_INTERRUPTS`], and `Unavailable` if the device does
    /// not take what the kernel writes.
    pub const INTERRUPT_CREATE: u64 = PROVISIONAL + 30;
    /// `interrupt_wait(interrupt, seen, deadline)`: acknowledges the first `seen`
    /// deliveries, blocks until there are more, and returns their number (the
    /// handle needs `READ`). The count starts at 0 and only grows. The kernel
    /// masks an MSI-X interrupt at the second delivery that is not acknowledged, and a
    /// wait with the whole count lets it go on. `NotFound` once the device is not
    /// running, `InvalidArgument` if `seen` is above the count, and `Busy` if
    /// another thread waits. A higher count is returned also after the deadline
    /// (see [`crate::clock`]), and a call that ends with `TimedOut` has
    /// acknowledged `seen`.
    pub const INTERRUPT_WAIT: u64 = PROVISIONAL + 31;
    /// `port_read(ports, row)`: performs one row of a mediated port set. The
    /// handle needs `READ`. For serial input, row zero returns a byte and
    /// status flags from [`crate::device`], or zero for an empty receiver.
    /// `AccessDenied` unless the caller owns the interrupt and `NotFound`
    /// for an unknown row.
    pub const PORT_READ: u64 = PROVISIONAL + 32;
    /// `clock_read(clock)`: returns the value of [`crate::clock::MONOTONIC`]
    /// or [`crate::clock::UTC`] in nanoseconds. `Unavailable` if the wall clock
    /// has no date, and `InvalidArgument` for any other clock.
    pub const CLOCK_READ: u64 = PROVISIONAL + 33;
    /// `clock_info(clock, pointer)`: writes a [`crate::clock::ClockInfo`]
    /// record, also for a wall clock without a date.
    pub const CLOCK_INFO: u64 = PROVISIONAL + 34;
    /// `atomic_wait(address, expected, flags, deadline)`: blocks while the
    /// 32-bit word at `address` holds `expected`, until `atomic_wake` chooses the
    /// thread. Returns [`crate::atomic::WOKEN`] then, and
    /// [`crate::atomic::CHANGED`] if the word holds something else. The page
    /// needs read access. `InvalidArgument` if it is unmapped or loses that
    /// access, also during the wait. See [`crate::clock`] for the deadline and
    /// [`crate::atomic`] for the flags.
    pub const ATOMIC_WAIT: u64 = PROVISIONAL + 35;
    /// `atomic_wake(address, count, flags)`: wakes at most `count` threads that
    /// wait for the word, 1 or more, and returns their number. Without
    /// [`crate::atomic::PRIVATE`] the word needs write access.
    pub const ATOMIC_WAKE: u64 = PROVISIONAL + 36;
    /// `object_wait(handle, conditions, deadline)`: blocks until one of the
    /// [`crate::conditions::Conditions`] of the object holds, and returns all of
    /// them that hold. Each one needs its own right. A condition that holds is
    /// returned also after the deadline (see [`crate::clock`]). `WrongKind` for
    /// an object without conditions, `Unsupported` for a condition that the
    /// object does not have, and `InvalidArgument` for the calling thread itself.
    pub const OBJECT_WAIT: u64 = PROVISIONAL + 37;
    /// `wait_set_create(capacity, flags)`: returns a handle to a new wait set
    /// with room for `capacity` entries, from 1 to
    /// [`crate::wait_set::MAX_CAPACITY`], and with [`crate::wait_set::RIGHTS`].
    /// `flags` is 0. The memory for all entries is taken here, so `OutOfMemory`
    /// also for more than [`crate::wait_set::PROCESS_ENTRIES`] in one process.
    pub const WAIT_SET_CREATE: u64 = PROVISIONAL + 38;
    /// `wait_set_add(set, pointer)`: adds the object in the
    /// [`crate::wait_set::SetEntry`] record and returns the number of the entry,
    /// which the set never gives out again (the set needs `WRITE`). Each
    /// condition needs the right that it needs for `object_wait`. The network
    /// device has [`crate::conditions::Conditions::READABLE`] here. The entry goes
    /// with its handle, without a report. `OutOfMemory` if the set is full or has
    /// [`crate::wait_set::OBJECT_ENTRIES`] for the object.
    pub const WAIT_SET_ADD: u64 = PROVISIONAL + 39;
    /// `wait_set_change(set, entry, pointer)`: replaces everything in an entry
    /// except its handle, which has to be the same, and arms it (the set needs
    /// `WRITE`). `NotFound` if there is no such entry.
    pub const WAIT_SET_CHANGE: u64 = PROVISIONAL + 40;
    /// `wait_set_remove(set, entry)`: removes an entry (the set needs `WRITE`).
    /// `NotFound` if there is no such entry.
    pub const WAIT_SET_REMOVE: u64 = PROVISIONAL + 41;
    /// `wait_set_wait(set, pointer, count, deadline)`: blocks until an entry has a
    /// condition that holds, writes a [`crate::wait_set::SetEvent`] for at most
    /// `count` of them, from 1 to [`crate::wait_set::MAX_EVENTS`], and returns
    /// their number (the set needs `READ`). They are returned also after the
    /// deadline (see [`crate::clock`]).
    pub const WAIT_SET_WAIT: u64 = PROVISIONAL + 42;
    /// `process_create(request, result)`: creates a stopped process with an
    /// empty address space. See [`crate::process::ProcessRequest`] and
    /// [`crate::process::ProcessCreated`].
    pub const PROCESS_CREATE: u64 = PROVISIONAL + 44;
    /// `process_install(process, transfers, count, handles)`: installs 1 to 8
    /// [`crate::channel::HandleTransfer`] entries in a stopped process with
    /// `WRITE`. Returns their target-local values as an array of `u64`.
    pub const PROCESS_INSTALL: u64 = PROVISIONAL + 45;
    /// `process_end(process)`: ends the process with `ADMIN` and returns
    /// without waiting. A process that ends itself does not return.
    pub const PROCESS_END: u64 = PROVISIONAL + 46;
    /// `process_exit_info(process, result)`: writes [`crate::process::ExitInfo`]
    /// with `READ`, or returns `Busy` until the process is settled.
    pub const PROCESS_EXIT_INFO: u64 = PROVISIONAL + 47;
    /// Creates a fault port and returns its receiver.
    pub const FAULT_PORT_CREATE: u64 = PROVISIONAL + 48;
    /// Binds a fault port to a thread or process, or clears the binding with port 0.
    pub const FAULT_BIND: u64 = PROVISIONAL + 49;
    /// Receives the first pending fault report and optionally its registers.
    pub const FAULT_RECEIVE: u64 = PROVISIONAL + 50;
    /// Answers a report with a ticket and an action.
    pub const FAULT_ANSWER: u64 = PROVISIONAL + 51;
    /// Copies bytes from a stopped foreign process through its ticket.
    pub const FAULT_MEMORY_READ: u64 = PROVISIONAL + 52;
    /// Copies bytes into a stopped foreign process through its ticket.
    pub const FAULT_MEMORY_WRITE: u64 = PROVISIONAL + 53;
    /// Requests a new report from a foreign thread by its label.
    pub const FAULT_STOP: u64 = PROVISIONAL + 54;
    /// Largest `length` accepted by `random`.
    pub const MAX_RANDOM: u64 = 256;
    /// Largest `length` accepted by `write` and `read`.
    pub const MAX_WRITE_LEN: u64 = 1024;
    /// Status for success; any other status is an `AxiomError` code.
    pub const STATUS_OK: u64 = 0;
}

/// Channels: message limits and endpoint rights.
pub mod channel {
    use crate::Rights;
    pub use crate::messages::*;

    /// Most payload bytes in one message.
    pub const MAX_BYTES: usize = 256;
    /// Most handles in one message.
    pub const MAX_HANDLES: usize = 4;
    /// Messages an endpoint holds before `send` to it is `Busy`.
    pub const QUEUE_MESSAGES: usize = 4;
    /// Rights on each endpoint `channel` returns: `READ` to receive,
    /// `WRITE` to send, and `DUPLICATE` and `TRANSFER` to copy it out.
    pub const ENDPOINT_RIGHTS: Rights = Rights::READ
        .union(Rights::WRITE)
        .union(Rights::DUPLICATE)
        .union(Rights::TRANSFER);

    /// Most endpoints one `wait_any` watches.
    pub const MAX_WAIT: usize = 8;
    /// A timeout of `wait_any`, or a deadline, that never passes.
    pub const FOREVER: u64 = u64::MAX;

    /// Splits a two-handle or two-count return value (low 32 bits first).
    pub const fn split(value: u64) -> (u32, u32) {
        let [a, b, c, d, e, f, g, h] = value.to_le_bytes();

        (
            u32::from_le_bytes([a, b, c, d]),
            u32::from_le_bytes([e, f, g, h]),
        )
    }
}

/// The network device: frame limits and the `net_info` record.
pub mod net {
    /// An Ethernet II header: the shortest frame.
    pub const MIN_FRAME: usize = 14;
    /// A 1,500-byte payload and the header (no FCS, no VLAN tag).
    pub const MAX_FRAME: usize = 1514;

    /// What `net_info` writes.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Info {
        pub mac: [u8; 6],
    }

    impl Info {
        /// Encoded size: the MAC address, then 2 reserved (zero) bytes.
        pub const SIZE: usize = 8;

        pub fn encode(&self) -> [u8; Self::SIZE] {
            let mut bytes = [0; Self::SIZE];
            bytes[..6].copy_from_slice(&self.mac);

            bytes
        }

        /// `None` if a reserved byte is set.
        pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
            let [a, b, c, d, e, f, r0, r1] = *bytes;

            (r0 == 0 && r1 == 0).then_some(Self {
                mac: [a, b, c, d, e, f],
            })
        }
    }
}

/// Wall-clock time: what `time` returns, and the calendar
/// it stands for. Seconds count from 1970-01-01 00:00:00 UTC in the
/// proleptic Gregorian calendar with no leap seconds, as Unix time does.
pub mod time {
    use core::fmt;

    /// The last year a [`Civil`] may hold.
    pub const MAX_YEAR: u16 = 9999;
    const SECONDS_PER_DAY: u64 = 86_400;

    /// The low 16 bits of `value`, for a calendar field the caller has
    /// already bounded.
    const fn low_u16(value: u64) -> u16 {
        let [low, high, ..] = value.to_le_bytes();

        u16::from_le_bytes([low, high])
    }

    /// The low 8 bits of `value`, for a calendar field the caller has
    /// already bounded.
    const fn low_u8(value: u64) -> u8 {
        let [low, ..] = value.to_le_bytes();

        low
    }

    /// A UTC date and time of day.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Civil {
        pub year: u16,
        /// 1–12.
        pub month: u8,
        /// 1 to the month's length.
        pub day: u8,
        /// 0–23.
        pub hour: u8,
        /// 0–59.
        pub minute: u8,
        /// 0–59 (no leap seconds).
        pub second: u8,
    }

    /// Whether `year` has a February 29.
    pub const fn is_leap_year(year: u16) -> bool {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    }

    /// The number of days in `month` (1–12) of `year`; 0 for another month.
    pub const fn days_in_month(year: u16, month: u8) -> u8 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if is_leap_year(year) => 29,
            2 => 28,
            _ => 0,
        }
    }

    impl Civil {
        /// Seconds since the epoch, or `None` if a field is out of range
        /// or the time is before 1970 or after [`MAX_YEAR`].
        pub const fn to_unix(&self) -> Option<u64> {
            let valid = self.year >= 1970
                && self.year <= MAX_YEAR
                && self.month >= 1
                && self.day >= 1
                && self.day <= days_in_month(self.year, self.month)
                && self.hour < 24
                && self.minute < 60
                && self.second < 60;
            if !valid {
                return None;
            }

            // Days from 0000-03-01, counting years from March, so the
            // leap day ends each year (H. Hinnant's `days_from_civil`).
            let march_year = (self.year - (self.month <= 2) as u16) as u64;
            let era = march_year / 400;
            let year_of_era = march_year - era * 400;
            let month_from_march = (self.month as u64 + 9) % 12;
            let day_of_year = (153 * month_from_march + 2) / 5 + self.day as u64 - 1;
            let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
            let days = era * 146_097 + day_of_era - 719_468;

            Some(
                days * SECONDS_PER_DAY
                    + self.hour as u64 * 3600
                    + self.minute as u64 * 60
                    + self.second as u64,
            )
        }

        /// The date and time `seconds` after the epoch, or `None` past
        /// [`MAX_YEAR`].
        pub const fn from_unix(seconds: u64) -> Option<Self> {
            let days = seconds / SECONDS_PER_DAY;
            let in_day = seconds % SECONDS_PER_DAY;

            // The inverse of `to_unix` (H. Hinnant's `civil_from_days`).
            let shifted = days + 719_468;
            let era = shifted / 146_097;
            let day_of_era = shifted - era * 146_097;
            let year_of_era =
                (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
            let day_of_year =
                day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
            let month_from_march = (5 * day_of_year + 2) / 153;
            let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
            let month = if month_from_march < 10 {
                month_from_march + 3
            } else {
                month_from_march - 9
            };
            let year = year_of_era + era * 400 + (month <= 2) as u64;
            if year > MAX_YEAR as u64 {
                return None;
            }

            Some(Self {
                year: low_u16(year),
                month: low_u8(month),
                day: low_u8(day),
                hour: low_u8(in_day / 3600),
                minute: low_u8(in_day / 60 % 60),
                second: low_u8(in_day % 60),
            })
        }
    }

    /// `YYYY-MM-DD HH:MM:SS`.
    impl fmt::Display for Civil {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        }
    }
}

/// The user address window: the only virtual range that is ever
/// mapped user-accessible.
pub mod user {
    use crate::AxiomError;

    /// First user address (inclusive); lies in level-4 entry 1.
    pub const WINDOW_START: u64 = 0x0000_0080_0000_0000;
    /// End of the user window (exclusive): 1 GiB after the start.
    pub const WINDOW_END: u64 = 0x0000_0080_4000_0000;
    /// The one authoritative page size, in bytes: everything that needs the
    /// size of a page derives it from this constant.
    pub const PAGE_SIZE: u64 = 4096;

    /// Checks that `[start, start + len)` lies entirely inside the user
    /// window, without overflow, and returns its exclusive end. An empty
    /// range must still start inside the window (or exactly at its end).
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the range overflows `u64`, starts below
    /// [`WINDOW_START`], or ends past [`WINDOW_END`].
    pub const fn range(start: u64, len: u64) -> Result<u64, AxiomError> {
        let Some(end) = start.checked_add(len) else {
            return Err(AxiomError::InvalidArgument);
        };
        if start < WINDOW_START || end > WINDOW_END {
            return Err(AxiomError::InvalidArgument);
        }
        Ok(end)
    }

    /// Whether the page-aligned page at `page` lies in the user window.
    pub const fn is_page(page: u64) -> bool {
        page.is_multiple_of(PAGE_SIZE) && range(page, PAGE_SIZE).is_ok()
    }
}

/// File-system contract: open flags, limits, and the records
/// `stat` and `readdir` write to user memory (little-endian).
pub mod fs {
    use crate::Rights;

    /// Rights a file or directory handle can hold; `open` requests a subset
    /// of these in the low 16 bits of its flags.
    pub const OPEN_RIGHTS: Rights = Rights::READ
        .union(Rights::WRITE)
        .union(Rights::DUPLICATE)
        .union(Rights::TRANSFER);
    /// Create the file if the name does not exist.
    pub const CREATE: u64 = 1 << 16;
    /// With `CREATE`: fail with `AlreadyExists` if the name exists.
    pub const EXCLUSIVE: u64 = 1 << 17;
    /// Set the file's size to 0 on open (needs `WRITE`).
    pub const TRUNCATE: u64 = 1 << 18;
    /// Every write goes to the end of the file (needs `WRITE`).
    pub const APPEND: u64 = 1 << 19;
    /// The node must be a directory (`NotDirectory` otherwise).
    pub const DIRECTORY: u64 = 1 << 20;
    /// Every option bit `open` accepts.
    pub const OPTIONS: u64 = CREATE | EXCLUSIVE | TRUNCATE | APPEND | DIRECTORY;

    /// `seek` origins.
    pub const SEEK_SET: u64 = 0;
    pub const SEEK_CURRENT: u64 = 1;
    pub const SEEK_END: u64 = 2;

    /// Longest path, in bytes.
    pub const MAX_PATH: usize = 256;
    /// Longest name (one path component), in bytes.
    pub const MAX_NAME: usize = 64;
    /// Most components in a normalized path.
    pub const MAX_DEPTH: usize = 16;

    /// What a node is.
    #[repr(u32)]
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum NodeKind {
        File = 1,
        Directory = 2,
    }

    impl NodeKind {
        pub const fn from_u32(value: u32) -> Option<Self> {
            match value {
                1 => Some(Self::File),
                2 => Some(Self::Directory),
                _ => None,
            }
        }
    }

    /// `stat` result: the node's kind and size (bytes for a file, entries
    /// for a directory).
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Stat {
        pub kind: NodeKind,
        pub size: u64,
    }

    impl Stat {
        /// Encoded size: kind (u32), reserved (u32, zero), size (u64).
        pub const SIZE: usize = 16;

        pub fn encode(&self) -> [u8; Self::SIZE] {
            let mut bytes = [0; Self::SIZE];
            bytes[..4].copy_from_slice(&(self.kind as u32).to_le_bytes());
            bytes[8..].copy_from_slice(&self.size.to_le_bytes());

            bytes
        }

        pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
            let [k0, k1, k2, k3, r0, r1, r2, r3, s @ ..] = *bytes;
            if u32::from_le_bytes([r0, r1, r2, r3]) != 0 {
                return None;
            }

            Some(Self {
                kind: NodeKind::from_u32(u32::from_le_bytes([k0, k1, k2, k3]))?,
                size: u64::from_le_bytes(s),
            })
        }
    }

    /// `readdir` record header: kind (u32) and name length (u32), followed
    /// by the name's UTF-8 bytes.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct DirEntry {
        pub kind: NodeKind,
        pub name_len: usize,
    }

    impl DirEntry {
        pub const HEADER_SIZE: usize = 8;

        /// Writes the header and `name` to `out`; returns the record length,
        /// or `None` if `out` is too small.
        pub fn encode(kind: NodeKind, name: &[u8], out: &mut [u8]) -> Option<usize> {
            let total = Self::HEADER_SIZE.checked_add(name.len())?;
            let name_len = u32::try_from(name.len()).ok()?;

            let record = out.get_mut(..total)?;
            let (kind_field, rest) = record.split_first_chunk_mut::<4>()?;
            let (name_len_field, name_field) = rest.split_first_chunk_mut::<4>()?;

            *kind_field = (kind as u32).to_le_bytes();
            *name_len_field = name_len.to_le_bytes();
            name_field.copy_from_slice(name);

            Some(total)
        }

        /// Reads a record header, checking that the name fits in `bytes`.
        pub fn decode(bytes: &[u8]) -> Option<Self> {
            let [k0, k1, k2, k3, n0, n1, n2, n3] = *bytes.get(..Self::HEADER_SIZE)? else {
                return None;
            };
            let name_len = usize::try_from(u32::from_le_bytes([n0, n1, n2, n3])).ok()?;
            if bytes.len() < Self::HEADER_SIZE.checked_add(name_len)? {
                return None;
            }

            Some(Self {
                kind: NodeKind::from_u32(u32::from_le_bytes([k0, k1, k2, k3]))?,
                name_len,
            })
        }
    }
}

/// Process contract: the user memory layout, the entry
/// convention, and the records `spawn` and `wait` exchange (little-endian).
///
/// A program starts at its ELF entry point in ring 3 with `rsp` at a multiple of 16
/// and:
/// - `rdi`: the address of the entry library's ELF header, 0 while there is none;
/// - `rsi`: the address of its [start record](crate::start), which has its handles
///   and arguments. The program can read it as long as it runs, and does not write to
///   it. `spawn` puts it at the top of the stack;
/// - every other general register, and the thread pointer, 0.
///
/// This holds from version 1.16 on. A program of version 1.0 has no start record. It
/// starts as below, and so did the programs of 1.1 to 1.15, which no later kernel runs:
/// - `rdi`, `rsi`, `rdx`, `rcx`: the handles its parent granted, in order
///   (0 where none was granted; 0 is never a valid handle);
/// - `r8`, `r9`: the address and length of its argument bytes, copied just
///   below [`STACK_TOP`];
/// - `rsp`: 16-byte aligned, below the arguments;
/// - every other general register 0.
pub mod process {
    pub use crate::process_control::*;
    use crate::{Handle, Rights, user};

    /// Top of the user stack (exclusive).
    pub const STACK_TOP: u64 = user::WINDOW_START + 0x80_0000;
    /// Mapped stack pages below `STACK_TOP` (64 KiB); the page below them
    /// is an unmapped guard. HTTPS through RSA keys and three
    /// intermediates needs 44–48 KiB (44 failed, 48 passed).
    pub const STACK_PAGES: u64 = 16;
    /// The guard page and the stack: no program segment may touch it.
    pub const STACK_REGION: (u64, u64) =
        (STACK_TOP - (STACK_PAGES + 1) * user::PAGE_SIZE, STACK_TOP);
    /// First mapped byte of the stack, immediately above its guard.
    pub const STACK_BOTTOM: u64 = STACK_REGION.0 + user::PAGE_SIZE;

    /// Initial 16-byte-aligned stack pointer with room for a block of
    /// `length` bytes above it and some stack below it.
    pub fn stack_pointer(length: u64) -> Option<u64> {
        length
            .checked_next_multiple_of(16)
            .and_then(|length| STACK_TOP.checked_sub(length))
            .filter(|&pointer| pointer > STACK_BOTTOM)
    }

    /// Most pages a program's segments may use in total: 480 KiB, room for
    /// `fetch` with P-384, RSA, and the public trust anchors (114 pages).
    /// 120, not 128, keeps the largest program file below the RAM file
    /// system's 512 KiB per file.
    pub const MAX_PROGRAM_PAGES: u64 = 120;
    /// Largest program file `spawn` reads.
    pub const MAX_PROGRAM_BYTES: u64 = MAX_PROGRAM_PAGES * user::PAGE_SIZE;
    /// Handles `spawn` can pass (one per argument register of a 1.0 program).
    pub const MAX_GRANTS: usize = 4;
    /// Longest argument string, in bytes.
    pub const MAX_ARGS: usize = 256;
    /// Rights on the `Process` handle `spawn` returns: `READ`, to wait. It
    /// has no `DUPLICATE`, so it cannot be passed on.
    pub const PROCESS_RIGHTS: Rights = Rights::READ;

    /// Conventional grant order for programs started by the shells.
    pub const CONSOLE_SLOT: usize = 0;
    pub const DIRECTORY_SLOT: usize = 1;
    /// The connect endpoint of the services the kernel started at boot,
    /// when there is one: a client sends it a fresh endpoint of
    /// its own, and is served on that channel.
    pub const SERVICES_SLOT: usize = 2;
    /// The network service's connect endpoint, when it runs: the same
    /// connect protocol, with the network service behind it. Grants are
    /// positional, so it is passed only after [`SERVICES_SLOT`].
    pub const NETWORK_SLOT: usize = 3;

    /// One handle to delegate: the caller's handle and the rights the child
    /// receives.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Grant {
        pub handle: Handle,
        pub rights: Rights,
    }

    impl Grant {
        /// Encoded size: handle (u32), rights (u32; the high 16 bits zero).
        pub const SIZE: usize = 8;

        pub fn encode(&self) -> [u8; Self::SIZE] {
            let mut bytes = [0; Self::SIZE];
            bytes[..4].copy_from_slice(&self.handle.to_raw().to_le_bytes());
            bytes[4..].copy_from_slice(&u32::from(self.rights.bits()).to_le_bytes());

            bytes
        }

        /// `None` if the rights field has unknown or high bits set.
        pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
            let [h0, h1, h2, h3, r0, r1, r2, r3] = *bytes;
            let rights = u16::try_from(u32::from_le_bytes([r0, r1, r2, r3])).ok()?;

            Some(Self {
                handle: Handle::from_raw(u32::from_le_bytes([h0, h1, h2, h3])),
                rights: Rights::from_bits(rights)?,
            })
        }
    }

    /// How a process ended.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum ExitStatus {
        /// It called `exit(code)`.
        Exited(u64),
        /// It raised the CPU exception with this vector and was terminated. A breakpoint
        /// has 13 instead of 3. A process ended by authority has 255.
        Faulted(u8),
    }

    impl ExitStatus {
        /// Legacy status for a process ended by a handle or another authority.
        pub const ENDED: Self = Self::Faulted(u8::MAX);

        /// Encoded size: kind (u32: 1 exited, 2 faulted), reserved (u32,
        /// zero), value (u64: the code or the vector).
        pub const SIZE: usize = 16;

        pub fn encode(&self) -> [u8; Self::SIZE] {
            let (kind, value) = match *self {
                Self::Exited(code) => (1u32, code),
                Self::Faulted(vector) => (2, u64::from(vector)),
            };

            let mut bytes = [0; Self::SIZE];
            bytes[..4].copy_from_slice(&kind.to_le_bytes());
            bytes[8..].copy_from_slice(&value.to_le_bytes());

            bytes
        }

        pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
            let [k0, k1, k2, k3, r0, r1, r2, r3, v @ ..] = *bytes;
            if u32::from_le_bytes([r0, r1, r2, r3]) != 0 {
                return None;
            }
            let value = u64::from_le_bytes(v);

            match u32::from_le_bytes([k0, k1, k2, k3]) {
                1 => Some(Self::Exited(value)),
                2 => Some(Self::Faulted(u8::try_from(value).ok()?)),
                _ => None,
            }
        }
    }

    /// A short name for a CPU exception vector, for diagnostics.
    pub const fn vector_name(vector: u8) -> &'static str {
        match vector {
            0 => "divide error",
            1 => "debug",
            4 => "overflow",
            5 => "bound range",
            6 => "invalid opcode",
            7 => "device not available",
            10 => "invalid TSS",
            11 => "segment not present",
            12 => "stack-segment fault",
            13 => "general protection",
            14 => "page fault",
            16 => "x87 floating point",
            17 => "alignment check",
            19 => "SIMD floating point",
            _ => "exception",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syscall_numbers_are_frozen() {
        let numbers = [
            syscall::WRITE,
            syscall::EXIT,
            syscall::CLOSE,
            syscall::DUPLICATE,
            syscall::YIELD,
            syscall::READ,
            syscall::SLEEP,
        ];
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 7]);

        let file_numbers = [
            syscall::OPEN,
            syscall::SEEK,
            syscall::TRUNCATE,
            syscall::STAT,
            syscall::READDIR,
            syscall::MKDIR,
            syscall::UNLINK,
            syscall::RMDIR,
            syscall::RENAME,
        ];
        assert_eq!(file_numbers, [8, 9, 10, 11, 12, 13, 14, 15, 16]);

        assert_eq!([syscall::SPAWN, syscall::WAIT], [17, 18]);
        assert_eq!(syscall::SYNC, 19);
        assert_eq!(
            [
                syscall::CHANNEL,
                syscall::SEND,
                syscall::RECEIVE,
                syscall::WAIT_ANY
            ],
            [20, 21, 22, 23]
        );
        assert_eq!(
            [syscall::NET_SEND, syscall::NET_RECEIVE, syscall::NET_INFO],
            [24, 25, 26]
        );
        assert_eq!(syscall::TICKS, 27);
        assert_eq!([syscall::TIME, syscall::RANDOM], [28, 29]);
        assert_eq!(syscall::PROVISIONAL, 64);
        assert_eq!(
            [
                syscall::MEMORY_CREATE,
                syscall::MEMORY_INFO,
                syscall::ADDRESS_SPACE_SELF,
                syscall::ADDRESS_SPACE_INFO,
                syscall::ADDRESS_SPACE_MAP,
                syscall::ADDRESS_SPACE_RESERVE,
                syscall::ADDRESS_SPACE_UNMAP,
                syscall::ADDRESS_SPACE_QUERY,
                syscall::ADDRESS_SPACE_PROTECT,
            ],
            [64, 65, 66, 67, 68, 69, 70, 71, 72]
        );

        assert_eq!(
            [
                syscall::CHANNEL_CREATE,
                syscall::CHANNEL_SEND,
                syscall::CHANNEL_RECEIVE,
                syscall::HANDLE_INFO,
                syscall::CHANNEL_CALL,
            ],
            [74, 75, 76, 77, 78]
        );
        assert_eq!(
            [
                syscall::THREAD_SELF,
                syscall::THREAD_CREATE,
                syscall::THREAD_START,
                syscall::THREAD_EXIT,
                syscall::THREAD_WAIT,
                arch::x86_64::THREAD_SET_POINTER,
            ],
            [79, 80, 81, 82, 83, 84]
        );
        assert_eq!(
            [
                syscall::DEVICE_INFO,
                syscall::DEVICE_ASSIGN,
                syscall::DEVICE_START,
                syscall::DEVICE_STOP,
                syscall::DEVICE_WAIT,
                syscall::DEVICE_CONFIG_READ,
                syscall::DEVICE_MEMORY,
                syscall::DEVICE_PORTS,
                syscall::DEVICE_PIN,
            ],
            [85, 86, 87, 88, 89, 90, 91, 92, 93]
        );
        assert_eq!(
            [
                syscall::INTERRUPT_CREATE,
                syscall::INTERRUPT_WAIT,
                syscall::PORT_READ
            ],
            [94, 95, 96]
        );
        assert_eq!([syscall::CLOCK_READ, syscall::CLOCK_INFO], [97, 98]);
        assert_eq!([syscall::ATOMIC_WAIT, syscall::ATOMIC_WAKE], [99, 100]);
        assert_eq!(syscall::OBJECT_WAIT, 101);
        assert_eq!(
            [
                syscall::WAIT_SET_CREATE,
                syscall::WAIT_SET_ADD,
                syscall::WAIT_SET_CHANGE,
                syscall::WAIT_SET_REMOVE,
                syscall::WAIT_SET_WAIT,
            ],
            [102, 103, 104, 105, 106]
        );
        assert_eq!(
            [
                syscall::PROCESS_CREATE,
                syscall::PROCESS_INSTALL,
                syscall::PROCESS_END,
                syscall::PROCESS_EXIT_INFO
            ],
            [108, 109, 110, 111]
        );
        assert_eq!(
            [
                syscall::FAULT_PORT_CREATE,
                syscall::FAULT_BIND,
                syscall::FAULT_RECEIVE,
                syscall::FAULT_ANSWER,
                syscall::FAULT_MEMORY_READ,
                syscall::FAULT_MEMORY_WRITE,
                syscall::FAULT_STOP,
            ],
            [112, 113, 114, 115, 116, 117, 118]
        );
        assert_eq!(syscall::MAX_RANDOM, 256);
        assert_eq!(syscall::VECTOR, 0x80);
        assert_eq!(syscall::STATUS_OK, 0);
    }

    /// Reads every constant from the source and fails if it cannot read a value,
    /// so no number is missing here, however it is written.
    #[test]
    fn no_call_gets_the_number_of_another_or_of_a_retired_one() {
        /// `channel_wait`, which `object_wait` has replaced.
        const RETIRED: [u64; 1] = [73];
        /// Constants beside the calls that are not the number of one.
        const OTHERS: [&str; 7] = [
            "PROVISIONAL",
            "MAX_RANDOM",
            "MAX_WRITE_LEN",
            "STATUS_OK",
            "COMPONENT_X87",
            "COMPONENT_SSE",
            "COMPONENTS",
        ];

        // Every line of the module is a constant or a comment.
        let (_, module) = include_str!("lib.rs")
            .split_once("\npub mod syscall {\n")
            .expect("the module");
        let (module, _) = module.split_once("\n}\n").expect("its end");
        // An architecture has its calls beside its records.
        assert_eq!(include_str!("arch.rs").matches("mod ").count(), 1);
        let architecture = include_str!("arch/x86_64.rs").lines().filter(|line| {
            line.contains("const ") && !line.contains("const fn ") && !line.contains("<const ")
        });

        let mut numbers: Vec<u64> = module
            .lines()
            .chain(architecture)
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("//"))
            .filter_map(|line| {
                let read = || {
                    let (_, constant) = line.split_once("const ")?;
                    let (name, constant) = constant.split_once(": ")?;
                    let (kind, value) = constant.split_once(" = ")?;
                    Some((name, kind, value.strip_suffix(';')?))
                };
                let (name, kind, value) = read().unwrap_or_else(|| panic!("no constant: {line}"));
                // The number of a call has 64 bits.
                if matches!(kind, "u8" | "u16" | "u32" | "usize" | "()") || OTHERS.contains(&name) {
                    return None;
                }

                let value = value.trim_start_matches("syscall::");
                let number = match value.strip_prefix("PROVISIONAL") {
                    Some("") => Some(syscall::PROVISIONAL),
                    Some(offset) => offset
                        .strip_prefix(" + ")
                        .and_then(|offset| offset.parse::<u64>().ok())
                        .map(|offset| syscall::PROVISIONAL + offset),
                    None => value.parse().ok(),
                };
                Some(number.unwrap_or_else(|| panic!("no number that this test can read: {line}")))
            })
            .collect();
        numbers.sort_unstable();

        assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
        for retired in RETIRED {
            assert!(!numbers.contains(&retired), "{retired} is used again");
        }
        assert_eq!(numbers.len(), 82);
        assert_eq!(numbers.first(), Some(&syscall::WRITE));
        assert_eq!(numbers.last(), Some(&syscall::FAULT_STOP));
    }

    #[test]
    fn handle_packs_index_and_generation() {
        let handle = Handle::new(0x1234, 0xBEEF);
        assert_eq!(handle.to_raw(), 0xBEEF_1234);
        assert_eq!(handle.index(), 0x1234);
        assert_eq!(handle.generation(), 0xBEEF);

        assert_eq!(Handle::from_raw(handle.to_raw()), handle);
        assert_eq!(Handle::from_raw(0).generation(), 0);
    }

    #[test]
    fn rights_reject_unknown_bits() {
        assert_eq!(Rights::from_bits(0b1111), Some(Rights::VERSION_1));
        assert_eq!(Rights::from_bits(0b11_1111), Some(Rights::ALL));
        assert_eq!(Rights::from_bits(0), Some(Rights::NONE));
        assert_eq!(Rights::from_bits(1 << 6), None);
        assert_eq!(Rights::from_bits(u16::MAX), None);
    }

    #[test]
    fn rights_set_operations() {
        let read_write = Rights::READ | Rights::WRITE;
        assert!(read_write.contains(Rights::READ));
        assert!(read_write.contains(Rights::NONE));
        assert!(!read_write.contains(Rights::ADMIN));
        assert!(!Rights::READ.contains(read_write));
        assert_eq!(
            read_write.intersection(Rights::WRITE | Rights::ADMIN),
            Rights::WRITE
        );

        assert_eq!(format!("{read_write:?}"), "Rights(READ | WRITE)");
        assert_eq!(format!("{:?}", Rights::NONE), "Rights(NONE)");
    }

    #[test]
    fn object_kinds_round_trip() {
        for (position, kind) in ObjectKind::ALL.into_iter().enumerate() {
            assert_eq!(ObjectKind::from_u8(kind as u8), Some(kind));
            assert_eq!(kind.index(), position);
        }

        assert_eq!(ObjectKind::from_u8(0), None);
        assert_eq!(ObjectKind::from_u8(11), None);
        assert_eq!(ObjectKind::from_u8(23), None);
        assert_eq!(ObjectKind::from_u8(25), None);
        assert_eq!(ObjectKind::from_u8(29), None);
        assert_eq!(ObjectKind::from_u8(34), None);
        assert_eq!(
            [
                ObjectKind::Job as u8,
                ObjectKind::FaultPort as u8,
                ObjectKind::WaitSet as u8,
                ObjectKind::DevicesRoot as u8,
                ObjectKind::Device as u8,
                ObjectKind::Interrupt as u8,
                ObjectKind::MediatedPorts as u8,
            ],
            [20, 22, 24, 30, 31, 32, 33]
        );
    }

    #[test]
    fn error_codes_round_trip() {
        for code in (1..=25).chain([128]) {
            assert_eq!(
                AxiomError::from_code(code).map(AxiomError::code),
                Some(code)
            );
        }

        assert_eq!(AxiomError::from_code(0), None);
        assert_eq!(AxiomError::from_code(26), None);
        assert_eq!(AxiomError::PeerClosed.code(), 18);
        assert_eq!(AxiomError::TimedOut.code(), 19);
        assert_eq!(AxiomError::Unavailable.code(), 20);
        assert_eq!(AxiomError::AbiMismatch.code(), 21);
        assert_eq!(AxiomError::PageUnavailable.code(), 22);
        assert_eq!(AxiomError::BufferTooSmall.code(), 23);
        assert_eq!(AxiomError::TransferBlocked.code(), 24);
    }

    #[test]
    fn errors_have_distinct_lowercase_descriptions() {
        fn is_error<E: core::error::Error>(_: &E) {}

        let mut seen = Vec::new();
        for code in (1..=25).chain([128]) {
            let error = AxiomError::from_code(code).unwrap();
            is_error(&error);

            let text = error.to_string();
            assert!(!text.is_empty(), "{error:?}");
            assert_eq!(text, text.to_lowercase(), "{error:?}");
            assert!(!seen.contains(&text), "{text} repeats");
            seen.push(text);
        }

        assert_eq!(AxiomError::InvalidHandle.to_string(), "invalid handle");
        assert_eq!(AxiomError::TimedOut.to_string(), "timed out");
    }

    fn civil(date: (u16, u8, u8), time_of_day: (u8, u8, u8)) -> time::Civil {
        let (year, month, day) = date;
        let (hour, minute, second) = time_of_day;

        time::Civil {
            year,
            month,
            day,
            hour,
            minute,
            second,
        }
    }

    #[test]
    fn civil_time_matches_known_unix_times() {
        let known = [
            (civil((1970, 1, 1), (0, 0, 0)), 0),
            (civil((1970, 1, 1), (0, 0, 1)), 1),
            (civil((1970, 12, 31), (23, 59, 59)), 31_535_999),
            (civil((2000, 2, 29), (0, 0, 0)), 951_782_400),
            (civil((2000, 3, 1), (0, 0, 0)), 951_868_800),
            (civil((2024, 2, 29), (12, 0, 0)), 1_709_208_000),
            (civil((2038, 1, 19), (3, 14, 8)), 2_147_483_648),
            (civil((2100, 3, 1), (0, 0, 0)), 4_107_542_400),
            (civil((9999, 12, 31), (23, 59, 59)), 253_402_300_799),
        ];
        for (date, seconds) in known {
            assert_eq!(date.to_unix(), Some(seconds), "{date}");
            assert_eq!(time::Civil::from_unix(seconds), Some(date), "{seconds}");
        }

        assert_eq!(time::Civil::from_unix(253_402_300_800), None);
        assert_eq!(time::Civil::from_unix(u64::MAX), None);
        assert_eq!(
            civil((2024, 2, 29), (12, 0, 5)).to_string(),
            "2024-02-29 12:00:05"
        );
    }

    #[test]
    fn every_day_from_1970_to_2200_round_trips() {
        let mut expected = 0u64;

        for year in 1970..=2200u16 {
            for month in 1..=12u8 {
                for day in 1..=time::days_in_month(year, month) {
                    for (hour, minute, second) in [(0, 0, 0), (13, 37, 42), (23, 59, 59)] {
                        let date = civil((year, month, day), (hour, minute, second));
                        let seconds = expected
                            + u64::from(hour) * 3600
                            + u64::from(minute) * 60
                            + u64::from(second);
                        assert_eq!(date.to_unix(), Some(seconds), "{date}");
                        assert_eq!(time::Civil::from_unix(seconds), Some(date));
                    }
                    expected += 86_400;
                }
            }
        }
    }

    #[test]
    fn impossible_dates_and_times_are_refused() {
        assert!(time::is_leap_year(2000) && time::is_leap_year(2024));
        assert!(!time::is_leap_year(1900) && !time::is_leap_year(2100));
        for date in [
            civil((1969, 12, 31), (23, 59, 59)),
            civil((10_000, 1, 1), (0, 0, 0)),
            civil((2024, 0, 1), (0, 0, 0)),
            civil((2024, 13, 1), (0, 0, 0)),
            civil((2024, 1, 0), (0, 0, 0)),
            civil((2024, 1, 32), (0, 0, 0)),
            civil((2024, 4, 31), (0, 0, 0)),
            civil((2023, 2, 29), (0, 0, 0)),
            civil((2100, 2, 29), (0, 0, 0)),
            civil((2024, 2, 30), (0, 0, 0)),
            civil((2024, 1, 1), (24, 0, 0)),
            civil((2024, 1, 1), (0, 60, 0)),
            civil((2024, 1, 1), (0, 0, 60)),
        ] {
            assert_eq!(date.to_unix(), None, "{date:?}");
        }
    }

    #[test]
    fn net_info_records_round_trip() {
        let info = net::Info {
            mac: [0x52, 0x54, 0, 0x12, 0x34, 0x56],
        };
        let bytes = info.encode();
        assert_eq!(bytes, [0x52, 0x54, 0, 0x12, 0x34, 0x56, 0, 0]);
        assert_eq!(net::Info::decode(&bytes), Some(info));

        let mut reserved = bytes;
        reserved[7] = 1;
        assert_eq!(net::Info::decode(&reserved), None);

        const { assert!(net::MIN_FRAME < net::MAX_FRAME) };
    }

    #[test]
    fn channel_limits_are_consistent() {
        assert_eq!(channel::split(0x0000_0007_0000_0003), (3, 7));
        assert_eq!(channel::split(u64::MAX), (u32::MAX, u32::MAX));

        const { assert!(channel::MAX_HANDLES <= process::MAX_GRANTS) };
        const { assert!(channel::MAX_BYTES as u64 <= syscall::MAX_WRITE_LEN) };
        const { assert!(channel::MAX_WAIT * 4 <= channel::MAX_BYTES) };
        const { assert!(process::SERVICES_SLOT < process::NETWORK_SLOT) };
        const { assert!(process::NETWORK_SLOT < process::MAX_GRANTS) };

        assert!(channel::ENDPOINT_RIGHTS.contains(Rights::DUPLICATE));
        assert!(!channel::ENDPOINT_RIGHTS.contains(Rights::ADMIN));
    }

    #[test]
    fn grant_records_round_trip() {
        let grant = process::Grant {
            handle: Handle::new(3, 9),
            rights: Rights::READ | Rights::WRITE,
        };
        let bytes = grant.encode();
        assert_eq!(bytes, [3, 0, 9, 0, 3, 0, 0, 0]);
        assert_eq!(process::Grant::decode(&bytes), Some(grant));

        let mut unknown = bytes;
        unknown[4] = 0x40;
        assert_eq!(process::Grant::decode(&unknown), None);

        let mut high = bytes;
        high[6] = 1;
        assert_eq!(process::Grant::decode(&high), None);
    }

    #[test]
    fn exit_status_records_round_trip() {
        for status in [
            process::ExitStatus::Exited(0),
            process::ExitStatus::Exited(u64::MAX),
            process::ExitStatus::Faulted(14),
        ] {
            assert_eq!(process::ExitStatus::decode(&status.encode()), Some(status));
        }

        let mut bytes = process::ExitStatus::Faulted(14).encode();
        assert_eq!(bytes[..4], [2, 0, 0, 0]);
        bytes[8] = 0;
        bytes[9] = 1; // vector 256
        assert_eq!(process::ExitStatus::decode(&bytes), None);

        let mut kind = process::ExitStatus::Exited(1).encode();
        kind[0] = 3;
        assert_eq!(process::ExitStatus::decode(&kind), None);

        let mut reserved = process::ExitStatus::Exited(1).encode();
        reserved[5] = 1;
        assert_eq!(process::ExitStatus::decode(&reserved), None);
    }

    #[test]
    fn process_layout_is_consistent() {
        assert_eq!(process::STACK_TOP % user::PAGE_SIZE, 0);
        assert!(
            user::range(
                process::STACK_REGION.0,
                process::STACK_REGION.1 - process::STACK_REGION.0
            )
            .is_ok()
        );
        assert!(process::MAX_ARGS as u64 <= user::PAGE_SIZE);
        assert!(!process::PROCESS_RIGHTS.contains(Rights::DUPLICATE));
        assert_eq!(process::vector_name(14), "page fault");
    }

    #[test]
    fn stat_records_round_trip() {
        let stat = fs::Stat {
            kind: fs::NodeKind::File,
            size: 0x0102_0304_0506_0708,
        };
        let bytes = stat.encode();
        assert_eq!(bytes[..8], [1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(fs::Stat::decode(&bytes), Some(stat));

        let mut bad_kind = bytes;
        bad_kind[0] = 3;
        assert_eq!(fs::Stat::decode(&bad_kind), None);

        let mut reserved = bytes;
        reserved[4] = 1;
        assert_eq!(fs::Stat::decode(&reserved), None);
    }

    #[test]
    fn dir_entry_records_round_trip() {
        let mut out = [0u8; 16];

        assert_eq!(
            fs::DirEntry::encode(fs::NodeKind::Directory, b"docs", &mut out),
            Some(12)
        );
        assert_eq!(out[..12], [2, 0, 0, 0, 4, 0, 0, 0, b'd', b'o', b'c', b's']);
        assert_eq!(
            fs::DirEntry::decode(&out[..12]),
            Some(fs::DirEntry {
                kind: fs::NodeKind::Directory,
                name_len: 4
            })
        );

        // Too small to hold the record, or a name longer than the bytes.
        assert_eq!(
            fs::DirEntry::encode(fs::NodeKind::File, b"long-name", &mut out),
            None
        );
        assert_eq!(fs::DirEntry::decode(&out[..11]), None);
        assert_eq!(fs::DirEntry::decode(&out[..7]), None);
    }

    #[test]
    fn open_flags_do_not_overlap_rights() {
        assert_eq!(fs::OPTIONS & 0xffff, 0);
        assert_eq!(
            fs::OPEN_RIGHTS,
            Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER
        );
        assert!(!fs::OPEN_RIGHTS.contains(Rights::ADMIN));
    }

    #[test]
    fn initial_stack_pointer_keeps_space_below_the_record() {
        use process::{STACK_BOTTOM, STACK_TOP, stack_pointer};

        let stack = STACK_TOP - STACK_BOTTOM;
        for (bytes, expected) in [
            (0, Some(STACK_TOP)),
            (1, Some(STACK_TOP - 16)),
            (373, Some(STACK_TOP - 384)),
            (stack - 16, Some(STACK_BOTTOM + 16)),
            (stack - 15, None),
            (u64::MAX, None),
        ] {
            assert_eq!(stack_pointer(bytes), expected);
        }
    }

    #[test]
    fn user_range_accepts_the_whole_window_and_its_edges() {
        use user::*;

        let size = WINDOW_END - WINDOW_START;

        assert_eq!(range(WINDOW_START, size), Ok(WINDOW_END));
        assert_eq!(range(WINDOW_START, 1), Ok(WINDOW_START + 1));
        assert_eq!(range(WINDOW_END - 1, 1), Ok(WINDOW_END));
        assert_eq!(range(WINDOW_START, 0), Ok(WINDOW_START));
        assert_eq!(range(WINDOW_END, 0), Ok(WINDOW_END));
    }

    #[test]
    fn user_range_rejects_anything_outside() {
        use user::*;
        let bad = Err(AxiomError::InvalidArgument);

        assert_eq!(range(WINDOW_START - 1, 1), bad, "one byte below");
        assert_eq!(range(WINDOW_START - 1, 2), bad, "straddles the start");
        assert_eq!(range(WINDOW_END, 1), bad, "one byte past the end");
        assert_eq!(range(WINDOW_END - 1, 2), bad, "straddles the end");
        assert_eq!(
            range(WINDOW_START, WINDOW_END - WINDOW_START + 1),
            bad,
            "too long"
        );
        assert_eq!(range(0, 1), bad, "page zero");
        assert_eq!(range(0xffff_ff00_0000_0000, 8), bad, "kernel half");
    }

    #[test]
    fn user_range_rejects_overflow() {
        use user::*;
        let bad = Err(AxiomError::InvalidArgument);

        assert_eq!(range(u64::MAX, 1), bad);
        assert_eq!(range(WINDOW_START, u64::MAX), bad);
        assert_eq!(range(u64::MAX - 10, 100), bad);
    }

    #[test]
    fn user_pages_must_be_aligned_and_inside() {
        use user::*;

        assert!(is_page(WINDOW_START));
        assert!(is_page(WINDOW_END - PAGE_SIZE));
        assert!(!is_page(WINDOW_END));
        assert!(!is_page(WINDOW_START + 8));
        assert!(!is_page(WINDOW_START - PAGE_SIZE));
    }

    #[test]
    fn user_window_is_one_level_4_entry_above_the_identity_mappings() {
        use user::*;

        // Level-4 entry 0 covers [0, 512 GiB), where the bootloader's
        // identity mappings live; the window must not touch it.
        const LEVEL_4_SPAN: u64 = 1 << 39;

        assert_eq!(WINDOW_START / LEVEL_4_SPAN, 1);
        assert_eq!((WINDOW_END - 1) / LEVEL_4_SPAN, 1);
    }
}
