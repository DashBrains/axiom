//! A syscall proxy for QEMU cases: an embedded ring-3 program that
//! makes whatever syscalls the kernel test posts to a mailbox page in its
//! address space. Every operation therefore runs as a real syscall from
//! ring 3, through the process's own handle table and user pointers.
//!
//! The kernel test writes the request and bumps the request sequence, then
//! lets user threads run until the proxy reports the same sequence done.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::version::{LEGACY, Version};
use abi::{AxiomError, Handle, Rights, syscall, user};

use crate::arch::testing::programs::Program;
use crate::memory::{self, Pages};
#[cfg(feature = "user-page-hooks")]
use crate::process::UserReturn;
use crate::process::usermode::UserContext;
use crate::scheduler;

use super::to_usize;

/// The mailbox page.
pub(super) const MAILBOX: u64 = user::WINDOW_START + 0x60_0000;
/// Scratch data: 3 pages, so buffers can cross page boundaries.
pub(super) const DATA: u64 = MAILBOX + user::PAGE_SIZE;
pub(super) const DATA_PAGES: u64 = 3;
/// Two path slots on the page after the data.
pub(super) const PATH_A: u64 = DATA + DATA_PAGES * user::PAGE_SIZE;
pub(super) const PATH_B: u64 = PATH_A + 2048;

/// Mailbox word indexes.
const REQUEST: u64 = 0;
const DONE: u64 = 1;
const NUMBER: u64 = 2;
const ARGS: u64 = 3;
const RAX: u64 = 8;
const RDX: u64 = 9;
#[cfg(feature = "user-page-hooks")]
const READ_BEFORE: u64 = 10;
#[cfg(feature = "user-page-hooks")]
const READ_AFTER: u64 = 11;
#[cfg(feature = "user-page-hooks")]
const FOUND: u64 = 12;
#[cfg(feature = "test-shm")]
const BUSY_SENDS: u64 = 14;

pub(super) struct Proxy {
    context: UserContext,
    root: u64,
    sequence: u64,
}

impl Proxy {
    /// Starts a proxy holding `grants` (kernel handles delegated with the
    /// given rights and `TRANSFER` for kernel grants that name `DUPLICATE`).
    /// Returns the handles in the table of this 1.0 program.
    pub(super) fn new(grants: &[(Handle, Rights)]) -> (Self, alloc::vec::Vec<Handle>) {
        let grants: alloc::vec::Vec<_> = grants
            .iter()
            .map(|&(handle, rights)| {
                let rights = if rights.contains(Rights::DUPLICATE) {
                    rights | Rights::TRANSFER
                } else {
                    rights
                };
                (handle, rights)
            })
            .collect();
        Self::for_version(LEGACY, &grants)
    }

    /// [`new`](Self::new), as a program built for `version`.
    pub(super) fn for_version(
        version: Version,
        grants: &[(Handle, Rights)],
    ) -> (Self, alloc::vec::Vec<Handle>) {
        let mut context = UserContext::new().expect("proxy process");
        let handles = grants
            .iter()
            .map(|&(source, rights)| context.delegate(source, rights).expect("delegate"))
            .collect();
        let root = context.root().expect("proxy address space");

        let pages = Pages::new(DATA_PAGES + 2).expect("proxy pages");
        context.map(MAILBOX, pages).expect("map proxy pages");

        context.set_version(version).expect("set the version");
        context
            .start(Program::Proxy, [MAILBOX, 0, 0, 0])
            .expect("start proxy");

        (
            Self {
                context,
                root,
                sequence: 0,
            },
            handles,
        )
    }

    fn word(&self, index: u64) -> u64 {
        let mut value = [0u8; 8];
        self.read(MAILBOX + index * 8, &mut value);
        u64::from_le_bytes(value)
    }

    fn set_word(&mut self, index: u64, value: u64) {
        self.write(MAILBOX + index * 8, &value.to_le_bytes());
    }

    /// Makes syscall `number` with up to five arguments from ring 3.
    pub(super) fn call(&mut self, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
        self.post(number, args);
        self.finish()
    }

    /// Makes a syscall whose sixth argument is passed in r9.
    #[cfg(any(
        feature = "test-msg",
        feature = "test-msg-negative",
        feature = "test-msg-call"
    ))]
    pub(super) fn call_six(&mut self, number: u64, args: [u64; 6]) -> Result<u64, AxiomError> {
        self.post_six(number, args);
        self.finish()
    }

    /// Posts a syscall whose sixth argument is passed in r9.
    #[cfg(any(
        feature = "test-msg",
        feature = "test-msg-negative",
        feature = "test-msg-call"
    ))]
    pub(super) fn post_six(&mut self, number: u64, args: [u64; 6]) {
        let [a, b, c, d, e, f] = args;
        self.set_word(15, f);
        self.post(number, [a, b, c, d, e]);
    }

    /// Posts syscall `number` without waiting for it (it may block); the
    /// next `finish` waits for its result.
    pub(super) fn post(&mut self, number: u64, args: [u64; 5]) {
        self.sequence += 1;
        self.set_word(NUMBER, number);
        for (index, arg) in (ARGS..).zip(args) {
            self.set_word(index, arg);
        }
        self.set_word(REQUEST, self.sequence);
    }

    /// The proxy process's scheduler slot.
    pub(super) fn slot(&self) -> usize {
        self.context.slot().expect("proxy slot")
    }

    /// The kernel's handle to the proxy process.
    #[cfg(any(
        feature = "test-ipc",
        feature = "test-services",
        feature = "user-page-hooks"
    ))]
    pub(super) fn process(&self) -> Handle {
        self.context.handle()
    }

    /// The proxy's address space.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn space(&self) -> super::hooks::Space {
        super::hooks::Space {
            id: self.context.space().expect("proxy address space"),
            root: self.root,
        }
    }

    /// Makes every later call read 8 bytes at `before` right before it and at
    /// `after` right after it, from ring 3. 0 reads nothing.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn read_around(&mut self, before: u64, after: u64) {
        self.set_word(READ_BEFORE, before);
        self.set_word(READ_AFTER, after);
    }

    /// What the read after the last call found.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn found(&self) -> u64 {
        self.word(FOUND)
    }

    /// How the proxy ended, once it has.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn end(&self) -> UserReturn {
        self.context.wait().expect("the proxy ends")
    }

    /// Whether the posted syscall has returned.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn is_done(&self) -> bool {
        self.word(DONE) == self.sequence
    }

    /// Waits for the posted syscall's result, and looks for it before each turn
    /// of the reaper. So the kernel is as the call has left it.
    #[cfg(feature = "test-last-close")]
    pub(super) fn returned(&mut self) -> Result<u64, AxiomError> {
        loop {
            scheduler::yield_now();
            if self.is_done() {
                return self.finish();
            }
            crate::objects::reaper::run();
        }
    }

    /// Waits for the posted syscall's result.
    pub(super) fn finish(&mut self) -> Result<u64, AxiomError> {
        while self.word(DONE) != self.sequence {
            if let Ok(Some(result)) = self.context.try_wait() {
                panic!("the syscall proxy stopped: {result:?}");
            }
            scheduler::kernel_yield();
        }
        match self.word(RAX) {
            syscall::STATUS_OK => Ok(self.word(RDX)),
            status => Err(u32::try_from(status)
                .ok()
                .and_then(AxiomError::from_code)
                .expect("a known error code")),
        }
    }

    /// Copies `bytes` into the proxy's memory at `virt` (any page span).
    pub(super) fn write(&mut self, mut virt: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let within = page_offset(virt);
            let take = bytes.len().min(to_usize(user::PAGE_SIZE) - within);
            let (now, rest) = bytes.split_at(take);
            memory::with_user_page(self.root, virt, |page| {
                page[within..within + take].copy_from_slice(now);
            })
            .expect("proxy page mapped");
            virt += take as u64;
            bytes = rest;
        }
    }

    /// Copies the proxy's memory at `virt` into `out`.
    pub(super) fn read(&self, mut virt: u64, mut out: &mut [u8]) {
        while !out.is_empty() {
            let within = page_offset(virt);
            let take = out.len().min(to_usize(user::PAGE_SIZE) - within);
            let (now, rest) = out.split_at_mut(take);
            memory::with_user_page(self.root, virt, |page| {
                now.copy_from_slice(&page[within..within + take]);
            })
            .expect("proxy page mapped");
            virt += take as u64;
            out = rest;
        }
    }

    /// Stores `path` in slot `at` and returns its pointer and length.
    pub(super) fn path(&mut self, at: u64, path: &[u8]) -> (u64, u64) {
        self.write(at, path);
        (at, path.len() as u64)
    }

    /// Starts the program in `file` with `grants` and `args`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn spawn(
        &mut self,
        file: Handle,
        grants: &[(Handle, Rights)],
        args: &[u8],
    ) -> Result<Handle, AxiomError> {
        let mut records = alloc::vec::Vec::new();
        for &(handle, rights) in grants {
            records.extend_from_slice(&abi::process::Grant { handle, rights }.encode());
        }
        self.write(PATH_B, &records);
        self.write(PATH_A, args);

        let raw_handle = self.call(
            syscall::SPAWN,
            [
                raw(file),
                PATH_B,
                grants.len() as u64,
                PATH_A,
                args.len() as u64,
            ],
        )?;
        Ok(handle_from(raw_handle))
    }

    /// Blocks in `wait` until the process ends.
    pub(super) fn wait(&mut self, process: Handle) -> Result<abi::process::ExitStatus, AxiomError> {
        self.call(syscall::WAIT, [raw(process), DATA, 0, 0, 0])?;
        let mut record = [0u8; abi::process::ExitStatus::SIZE];
        self.read(DATA, &mut record);
        Ok(abi::process::ExitStatus::decode(&record).expect("a valid exit status"))
    }

    /// The kind and rights of each handle a child of the proxy was started
    /// with, and its handle count.
    #[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
    pub(super) fn child_grants(
        &self,
        child: Handle,
    ) -> Result<(alloc::vec::Vec<(abi::ObjectKind, Rights)>, usize), AxiomError> {
        crate::process::child_grants(self.context.handle(), child)
    }

    // Typed wrappers for the file syscalls.

    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn open(
        &mut self,
        dir: Handle,
        path: &str,
        flags: u64,
    ) -> Result<Handle, AxiomError> {
        self.open_bytes(dir, path.as_bytes(), flags)
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn open_bytes(
        &mut self,
        dir: Handle,
        path: &[u8],
        flags: u64,
    ) -> Result<Handle, AxiomError> {
        let (pointer, length) = self.path(PATH_A, path);
        let opened = self.call(syscall::OPEN, [raw(dir), pointer, length, flags, 0])?;
        Ok(handle_from(opened))
    }

    pub(super) fn close(&mut self, handle: Handle) -> Result<(), AxiomError> {
        self.call(syscall::CLOSE, [raw(handle), 0, 0, 0, 0])
            .map(|_| ())
    }

    pub(super) fn duplicate(
        &mut self,
        handle: Handle,
        rights: Rights,
    ) -> Result<Handle, AxiomError> {
        let raw_handle = self.call(
            syscall::DUPLICATE,
            [raw(handle), u64::from(rights.bits()), 0, 0, 0],
        )?;
        Ok(handle_from(raw_handle))
    }

    /// Writes `bytes` from user memory at `at`.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn write_file(
        &mut self,
        file: Handle,
        at: u64,
        bytes: &[u8],
    ) -> Result<u64, AxiomError> {
        self.write(at, bytes);
        self.call(syscall::WRITE, [raw(file), at, bytes.len() as u64, 0, 0])
    }

    /// Reads up to `length` bytes into user memory at `at`, and returns them.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn read_file(
        &mut self,
        file: Handle,
        at: u64,
        length: usize,
    ) -> Result<alloc::vec::Vec<u8>, AxiomError> {
        let count = to_usize(self.call(syscall::READ, [raw(file), at, length as u64, 0, 0])?);
        let mut bytes = alloc::vec![0; count];
        self.read(at, &mut bytes);
        Ok(bytes)
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn seek(
        &mut self,
        file: Handle,
        offset: i64,
        whence: u64,
    ) -> Result<u64, AxiomError> {
        self.call(
            syscall::SEEK,
            [raw(file), offset.cast_unsigned(), whence, 0, 0],
        )
    }

    pub(super) fn truncate(&mut self, file: Handle, length: u64) -> Result<(), AxiomError> {
        self.call(syscall::TRUNCATE, [raw(file), length, 0, 0, 0])
            .map(|_| ())
    }

    pub(super) fn stat(&mut self, handle: Handle) -> Result<abi::fs::Stat, AxiomError> {
        self.call(syscall::STAT, [raw(handle), DATA, 0, 0, 0])?;
        let mut record = [0u8; abi::fs::Stat::SIZE];
        self.read(DATA, &mut record);
        Ok(abi::fs::Stat::decode(&record).expect("a valid stat record"))
    }

    /// Every entry of a directory, in order.
    pub(super) fn list(
        &mut self,
        dir: Handle,
    ) -> Result<alloc::vec::Vec<(alloc::string::String, abi::fs::NodeKind)>, AxiomError> {
        let mut entries = alloc::vec::Vec::new();
        for index in 0.. {
            let length = to_usize(self.call(syscall::READDIR, [raw(dir), index, DATA, 256, 0])?);
            if length == 0 {
                break;
            }
            let mut record = alloc::vec![0; length];
            self.read(DATA, &mut record);
            let entry = abi::fs::DirEntry::decode(&record).expect("a valid entry");
            let name = &record[abi::fs::DirEntry::HEADER_SIZE..][..entry.name_len];
            entries.push((
                alloc::string::String::from_utf8(name.to_vec()).expect("UTF-8 name"),
                entry.kind,
            ));
        }
        Ok(entries)
    }

    /// The arguments of a syscall on `path` beneath `dir`, with the path
    /// stored in `PATH_A`.
    fn path_args(&mut self, dir: Handle, path: &str) -> [u64; 5] {
        let (pointer, length) = self.path(PATH_A, path.as_bytes());
        [raw(dir), pointer, length, 0, 0]
    }

    pub(super) fn mkdir(&mut self, dir: Handle, path: &str) -> Result<(), AxiomError> {
        let args = self.path_args(dir, path);
        self.call(syscall::MKDIR, args).map(|_| ())
    }

    pub(super) fn unlink(&mut self, dir: Handle, path: &str) -> Result<(), AxiomError> {
        let args = self.path_args(dir, path);
        self.call(syscall::UNLINK, args).map(|_| ())
    }

    pub(super) fn rmdir(&mut self, dir: Handle, path: &str) -> Result<(), AxiomError> {
        let args = self.path_args(dir, path);
        self.call(syscall::RMDIR, args).map(|_| ())
    }

    pub(super) fn sync(&mut self, handle: Handle) -> Result<(), AxiomError> {
        self.call(syscall::SYNC, [raw(handle), 0, 0, 0, 0])
            .map(|_| ())
    }

    /// Creates a channel; returns both endpoints.
    pub(super) fn channel(&mut self) -> Result<(Handle, Handle), AxiomError> {
        let (first, second) = abi::channel::split(self.call(syscall::CHANNEL, [0; 5])?);
        Ok((Handle::from_raw(first), Handle::from_raw(second)))
    }

    /// Sends `bytes` (from `DATA`) and `grants` (records at `PATH_B`).
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn send(
        &mut self,
        endpoint: Handle,
        bytes: &[u8],
        grants: &[(Handle, Rights)],
    ) -> Result<(), AxiomError> {
        let args = self.send_args(endpoint, (bytes, grants));
        self.call(syscall::SEND, args).map(|_| ())
    }

    fn send_args(
        &mut self,
        endpoint: Handle,
        (bytes, grants): (&[u8], &[(Handle, Rights)]),
    ) -> [u64; 5] {
        let mut records = alloc::vec::Vec::new();
        for &(handle, rights) in grants {
            records.extend_from_slice(&abi::process::Grant { handle, rights }.encode());
        }
        self.write(DATA, bytes);
        self.write(PATH_B, &records);
        [
            raw(endpoint),
            DATA,
            bytes.len() as u64,
            PATH_B,
            grants.len() as u64,
        ]
    }

    /// Repeatedly sends one message from ring 3 and drains replies whenever
    /// the queue fills. The proxy stops when its process is closed.
    #[cfg(feature = "test-shm")]
    pub(super) fn flood(&mut self, endpoint: Handle, message: (&[u8], &[(Handle, Rights)])) {
        let args = self.send_args(endpoint, message);
        self.set_word(BUSY_SENDS, 1);
        self.post(syscall::SEND, args);
    }

    /// How often the busy sender filled its request queue.
    #[cfg(feature = "test-shm")]
    pub(super) fn busy_sends(&self) -> u64 {
        self.word(BUSY_SENDS).saturating_sub(1)
    }

    /// Posts a store of one byte to `address` after the next system call.
    #[cfg(any(feature = "test-shm-negative", feature = "test-msg"))]
    pub(super) fn write_after(&mut self, address: u64) {
        self.set_word(13, address);
    }

    /// The arguments of a `receive` into `DATA` (bytes) and `PATH_B`
    /// (handles), for `post`.
    pub(super) fn receive_args(endpoint: Handle, length: usize, handles: usize) -> [u64; 5] {
        [raw(endpoint), DATA, length as u64, PATH_B, handles as u64]
    }

    /// Decodes a `receive` result: the bytes and the new handles.
    pub(super) fn received(&self, value: u64) -> (alloc::vec::Vec<u8>, alloc::vec::Vec<Handle>) {
        let (length, count) = abi::channel::split(value);
        let mut bytes = alloc::vec![0u8; to_usize(u64::from(length))];
        self.read(DATA, &mut bytes);
        let mut raw_handles = alloc::vec![0u8; to_usize(u64::from(count)) * 4];
        self.read(PATH_B, &mut raw_handles);
        let (words, _) = raw_handles.as_chunks::<4>();
        let handles = words
            .iter()
            .map(|&word| Handle::from_raw(u32::from_le_bytes(word)))
            .collect();
        (bytes, handles)
    }

    /// Receives a message of at most `length` bytes and `handles` handles.
    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn receive(
        &mut self,
        endpoint: Handle,
        length: usize,
        handles: usize,
    ) -> Result<(alloc::vec::Vec<u8>, alloc::vec::Vec<Handle>), AxiomError> {
        let value = self.call(
            syscall::RECEIVE,
            Self::receive_args(endpoint, length, handles),
        )?;
        Ok(self.received(value))
    }

    /// The arguments of a `wait_any` on `endpoints` (written to `PATH_A`),
    /// for `post`.
    #[cfg(any(
        feature = "test-services",
        feature = "test-net",
        feature = "test-netd",
        feature = "test-dns",
        feature = "test-tcp",
        feature = "test-http",
        feature = "test-clock",
        feature = "test-https",
        feature = "test-route"
    ))]
    pub(super) fn wait_any_args(&mut self, endpoints: &[Handle], timeout: u64) -> [u64; 5] {
        let mut words = alloc::vec::Vec::new();
        for handle in endpoints {
            words.extend_from_slice(&handle.to_raw().to_le_bytes());
        }
        self.write(PATH_A, &words);
        [PATH_A, endpoints.len() as u64, timeout, 0, 0]
    }

    /// Waits on `endpoints`; returns the ready index.
    #[cfg(any(
        feature = "test-services",
        feature = "test-net",
        feature = "test-netd",
        feature = "test-dns",
        feature = "test-tcp",
        feature = "test-http",
        feature = "test-clock",
        feature = "test-https",
        feature = "test-route"
    ))]
    pub(super) fn wait_any(
        &mut self,
        endpoints: &[Handle],
        timeout: u64,
    ) -> Result<usize, AxiomError> {
        let args = self.wait_any_args(endpoints, timeout);
        self.call(syscall::WAIT_ANY, args).map(to_usize)
    }

    /// Sends `frame` (from `DATA`) to the network device.
    #[cfg(feature = "test-net")]
    pub(super) fn net_send(&mut self, device: Handle, frame: &[u8]) -> Result<(), AxiomError> {
        self.write(DATA, frame);
        self.call(
            syscall::NET_SEND,
            [raw(device), DATA, frame.len() as u64, 0, 0],
        )
        .map(|_| ())
    }

    /// Receives a frame of at most `length` bytes into `DATA`.
    #[cfg(feature = "test-net")]
    pub(super) fn net_receive(
        &mut self,
        device: Handle,
        length: usize,
    ) -> Result<alloc::vec::Vec<u8>, AxiomError> {
        let count = self.call(
            syscall::NET_RECEIVE,
            [raw(device), DATA, length as u64, 0, 0],
        )?;
        let mut frame = alloc::vec![0u8; to_usize(count)];
        self.read(DATA, &mut frame);
        Ok(frame)
    }

    /// The device's `net_info` record.
    #[cfg(feature = "test-net")]
    pub(super) fn net_info(&mut self, device: Handle) -> Result<abi::net::Info, AxiomError> {
        self.call(syscall::NET_INFO, [raw(device), DATA, 0, 0, 0])?;
        let mut record = [0u8; abi::net::Info::SIZE];
        self.read(DATA, &mut record);
        Ok(abi::net::Info::decode(&record).expect("a valid record"))
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors the syscall's arguments")]
    pub(super) fn rename(&mut self, dir: Handle, from: &str, to: &str) -> Result<(), AxiomError> {
        let (from_pointer, from_length) = self.path(PATH_A, from.as_bytes());
        let (to_pointer, to_length) = self.path(PATH_B, to.as_bytes());
        self.call(
            syscall::RENAME,
            [raw(dir), from_pointer, from_length, to_pointer, to_length],
        )
        .map(|_| ())
    }
}

pub(super) fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// The handle a syscall returned in a result register.
fn handle_from(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("32-bit handle"))
}

fn page_offset(virt: u64) -> usize {
    to_usize(virt % user::PAGE_SIZE)
}

/// A deterministic byte pattern.
pub(super) fn pattern(length: usize, seed: u8) -> alloc::vec::Vec<u8> {
    let mut bytes = alloc::vec::Vec::with_capacity(length);
    for index in 0..length {
        let [low, next, ..] = index.to_le_bytes();
        bytes.push(low.wrapping_mul(31).wrapping_add(seed) ^ next);
    }
    bytes
}
