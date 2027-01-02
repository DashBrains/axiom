//! A syscall proxy for QEMU cases: an embedded ring-3 program that
//! makes whatever syscalls the kernel test posts to a mailbox page in its
//! address space. Every operation therefore runs as a real syscall from
//! ring 3, through the process's own handle table and user pointers.
//!
//! The kernel test writes the request and bumps the request sequence, then
//! lets user threads run until the proxy reports the same sequence done.
//!
//! A proxy can start more threads ([`Proxy::sibling`]). Each runs the same
//! program with a mailbox of its own.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::version::{LEGACY, Version};
use abi::{AxiomError, Handle, Rights, syscall, user};

use crate::arch::paging::UserAddress;
#[cfg(feature = "proxy-siblings")]
use crate::arch::testing::programs;
use crate::arch::testing::programs::Program;
#[cfg(feature = "proxy-siblings")]
use crate::arch::user::ThreadStart;
use crate::memory::{self, Pages};
use crate::process;
use crate::process::UserReturn;
#[cfg(feature = "proxy-siblings")]
use crate::process::usermode::CODE_BASE;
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
#[cfg(any(
    feature = "test-ipc",
    feature = "test-shm-negative",
    feature = "test-msg",
    feature = "test-threads",
    feature = "test-udev-negative"
))]
const WRITE_AFTER: u64 = 13;
#[cfg(feature = "test-shm")]
const BUSY_SENDS: u64 = 14;

/// How a thread enters `program`, on a stack that it hardly uses.
#[cfg(feature = "proxy-siblings")]
pub(super) fn start_of(program: Program, args: [u64; 2]) -> ThreadStart {
    ThreadStart {
        entry: CODE_BASE + programs::offset(program),
        stack: DATA,
        args,
        ..ThreadStart::default()
    }
}

/// Threads of a proxy that have a mailbox.
#[cfg(feature = "proxy-siblings")]
const MAILBOXES: u64 = 16;
/// Each mailbox has a part of the mailbox page. The second half of the first one
/// is for the record that starts a thread.
#[cfg(feature = "proxy-siblings")]
const MAILBOX_SIZE: u64 = 256;
#[cfg(feature = "proxy-siblings")]
const START_RECORD: u64 = 128;

/// One thread that makes the calls in its mailbox.
pub(super) struct Caller {
    /// The address space of its process.
    root: u64,
    mailbox: u64,
    sequence: u64,
}

impl Caller {
    #[cfg(any(feature = "test-delegate-end", feature = "test-delegate-smp"))]
    pub(super) const fn in_space(root: u64, mailbox: u64) -> Self {
        Self {
            root,
            mailbox,
            sequence: 0,
        }
    }

    fn word(&self, index: u64) -> u64 {
        let mut value = [0u8; 8];
        read(self.root, (self.mailbox + index * 8, &mut value));
        u64::from_le_bytes(value)
    }

    fn set_word(&self, index: u64, value: u64) {
        write(self.root, (self.mailbox + index * 8, &value.to_le_bytes()));
    }

    pub(super) fn post(&mut self, number: u64, args: [u64; 5]) {
        self.sequence += 1;
        self.set_word(NUMBER, number);
        for (index, arg) in (ARGS..).zip(args) {
            self.set_word(index, arg);
        }
        self.set_word(REQUEST, self.sequence);
    }

    /// The sixth argument goes into r9.
    fn post_six(&mut self, number: u64, args: [u64; 6]) {
        let [a, b, c, d, e, f] = args;
        self.set_word(15, f);
        self.post(number, [a, b, c, d, e]);
    }

    pub(super) fn is_done(&self) -> bool {
        self.word(DONE) == self.sequence
    }

    /// Runs the user threads until the posted call has returned.
    fn finish(&self, process: Handle) -> Result<u64, AxiomError> {
        loop {
            // The mailbox goes with the process, so this look comes first.
            if let Ok(Some(result)) = process::try_wait(process) {
                panic!("the syscall proxy stopped: {result:?}");
            }
            if self.is_done() {
                break;
            }
            scheduler::kernel_yield();
        }
        self.result()
    }

    pub(super) fn result(&self) -> Result<u64, AxiomError> {
        match self.word(RAX) {
            syscall::STATUS_OK => Ok(self.word(RDX)),
            status => Err(u32::try_from(status)
                .ok()
                .and_then(AxiomError::from_code)
                .expect("a known error code")),
        }
    }
}

/// Another thread of a proxy, which makes calls beside the first one.
#[cfg(feature = "proxy-siblings")]
pub(super) struct Sibling {
    caller: Caller,
    process: Handle,
    /// The handle to it in the table of the proxy.
    pub(super) thread: Handle,
    /// Its scheduler slot.
    pub(super) slot: usize,
}

#[cfg(feature = "proxy-siblings")]
impl Sibling {
    #[cfg(feature = "test-udev-negative")]
    pub(super) fn read_ports(&self, first: u16, second: Option<u16>) {
        self.caller
            .set_word(28, u64::from(u32::from(first) | PortRead::Dword as u32));
        self.caller.set_word(31, u64::from(second.unwrap_or(0)));
    }

    #[cfg(feature = "test-udev-negative")]
    pub(super) fn port_value(&self) -> u64 {
        self.caller.word(29)
    }

    /// As [`Proxy::post`].
    pub(super) fn post(&mut self, number: u64, args: [u64; 5]) {
        self.caller.post(number, args);
    }

    /// As [`Proxy::post_six`].
    #[cfg(any(feature = "test-threads", feature = "test-smp-ipc"))]
    pub(super) fn post_six(&mut self, number: u64, args: [u64; 6]) {
        self.caller.post_six(number, args);
    }

    /// As [`Proxy::is_done`].
    pub(super) fn is_done(&self) -> bool {
        self.caller.is_done()
    }

    /// As [`Proxy::finish`].
    pub(super) fn finish(&mut self) -> Result<u64, AxiomError> {
        self.caller.finish(self.process)
    }

    /// As [`Proxy::read_around`].
    #[cfg(feature = "test-threads")]
    pub(super) fn read_around(&mut self, before: u64, after: u64) {
        self.caller.set_word(READ_BEFORE, before);
        self.caller.set_word(READ_AFTER, after);
    }

    /// As [`Proxy::found`].
    #[cfg(feature = "test-threads")]
    pub(super) fn found(&self) -> u64 {
        self.caller.word(FOUND)
    }

    /// As [`Proxy::write_after`].
    #[cfg(feature = "test-threads")]
    pub(super) fn write_after(&mut self, address: u64) {
        self.caller.set_word(WRITE_AFTER, address);
    }

    /// As [`Proxy::call`].
    pub(super) fn call(&mut self, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
        self.post(number, args);
        self.finish()
    }
}

/// Which port instruction the test proxy runs after its next call.
#[cfg(feature = "test-udev-negative")]
#[repr(u32)]
pub(super) enum PortRead {
    Byte = 1 << 16,
    Word = 1 << 17,
    Dword = 1 << 18,
    InputString = 1 << 19,
    OutputString = 1 << 20,
    Loop = 1 << 31,
}

pub(super) struct Proxy {
    context: UserContext,
    first: Caller,
    /// The number of the last sibling.
    #[cfg(feature = "proxy-siblings")]
    siblings: u64,
}

impl Proxy {
    #[cfg(any(
        feature = "test-limits",
        feature = "test-delegate-smp",
        feature = "test-smp-ipc",
        feature = "test-smp-unmap",
        feature = "test-udev-negative",
        feature = "test-linux-stop"
    ))]
    pub(super) fn on_cpu(
        cpu: cpu_state::CpuIndex,
        grants: &[(Handle, Rights)],
    ) -> (
        (Self, alloc::vec::Vec<Handle>),
        super::smp_fixture::Placement,
    ) {
        let context = UserContext::new().expect("proxy process");
        let placement =
            super::smp_fixture::Placement::new(context.slot().expect("proxy slot"), cpu);
        let proxy = Self::from_context(context, abi::version::CURRENT, grants);
        crate::arch::nudge(cpu);
        (proxy, placement)
    }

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
        let context = UserContext::new().expect("proxy process");
        Self::from_context(context, version, grants)
    }

    /// Starts a proxy spawned directly by the kernel with `name` (for
    /// fixed-list permission tests) at the current ABI version.
    #[cfg(any(
        feature = "test-smp-ipc",
        feature = "test-tickets",
        feature = "test-tickets-negative",
        feature = "test-tickets-stop"
    ))]
    pub(super) fn named_current(name: abi::process::Name) -> Self {
        let process = process::spawn_named(process::ProgramImage::Embedded, name, (&[], b""))
            .expect("spawn named proxy");
        let context = UserContext::from_process(process);
        Self::from_context(context, abi::version::CURRENT, &[]).0
    }

    #[cfg(feature = "test-jobs-root")]
    pub(super) fn in_job(
        job: crate::objects::jobs::JobId,
        grants: &[(Handle, Rights)],
    ) -> (Self, alloc::vec::Vec<Handle>) {
        let context = UserContext::in_job(job).expect("proxy in job");
        Self::from_context(context, abi::version::CURRENT, grants)
    }

    fn from_context(
        mut context: UserContext,
        version: Version,
        grants: &[(Handle, Rights)],
    ) -> (Self, alloc::vec::Vec<Handle>) {
        let handles = grants
            .iter()
            .map(|&(source, rights)| context.delegate(source, rights).expect("delegate"))
            .collect();
        let root = context.root().expect("proxy address space");
        let job = process::object_id(context.handle())
            .and_then(|id| crate::objects::with_objects(|arena, _| arena.process_job(id)))
            .expect("proxy job");

        let pages = Pages::new_in(job, DATA_PAGES + 2).expect("proxy pages");
        context.map(MAILBOX, pages).expect("map proxy pages");

        context.set_version(version).expect("set the version");
        context
            .start(Program::Proxy, [MAILBOX, 0, 0, 0])
            .expect("start proxy");

        (
            Self {
                context,
                first: Caller {
                    root,
                    mailbox: MAILBOX,
                    sequence: 0,
                },
                #[cfg(feature = "proxy-siblings")]
                siblings: 0,
            },
            handles,
        )
    }

    /// Creates another thread. The program must be one for this ABI version.
    #[cfg(feature = "proxy-siblings")]
    pub(super) fn create_thread(&mut self) -> Result<Handle, AxiomError> {
        self.call(syscall::THREAD_CREATE, [0; 5]).map(handle_from)
    }

    /// The arguments of a `thread_start` with `start`, which is now in memory.
    #[cfg(feature = "proxy-siblings")]
    pub(super) fn start_args(&mut self, thread: Handle, start: &ThreadStart) -> [u64; 5] {
        let record = MAILBOX + START_RECORD;
        self.write(record, &start.encode());
        [raw(thread), record, 0, 0, 0]
    }

    /// Starts another thread that makes calls. The mailbox is that of the one
    /// 15 threads ago, which must be gone.
    #[cfg(feature = "proxy-siblings")]
    pub(super) fn sibling(&mut self) -> Sibling {
        self.start_sibling(|_| ()).0
    }

    #[cfg(any(
        feature = "test-delegate-smp",
        feature = "test-smp-files",
        feature = "test-smp-ipc",
        feature = "test-tickets-stop",
        feature = "test-udev-negative"
    ))]
    pub(super) fn sibling_on_cpu(
        &mut self,
        cpu: cpu_state::CpuIndex,
    ) -> (Sibling, super::smp_fixture::Placement) {
        let sibling = self.start_sibling(|slot| super::smp_fixture::Placement::new(slot, cpu));
        crate::arch::nudge(cpu);
        sibling
    }

    #[cfg(feature = "proxy-siblings")]
    fn start_sibling<T>(&mut self, prepare: impl FnOnce(usize) -> T) -> (Sibling, T) {
        let thread = self.create_thread().expect("thread_create");
        self.siblings = self.siblings % (MAILBOXES - 1) + 1;
        let caller = Caller {
            root: self.first.root,
            mailbox: MAILBOX + self.siblings * MAILBOX_SIZE,
            sequence: 0,
        };
        self.write(caller.mailbox, &alloc::vec![0; to_usize(MAILBOX_SIZE)]);
        let slot = self.slot_behind(thread);
        let prepared = prepare(slot);

        let start = start_of(Program::Proxy, [caller.mailbox, 0]);
        let args = self.start_args(thread, &start);
        self.call(syscall::THREAD_START, args)
            .expect("thread_start");
        (
            Sibling {
                caller,
                process: self.context.handle(),
                thread,
                slot,
            },
            prepared,
        )
    }

    /// The scheduler slot of the thread behind `thread`.
    #[cfg(feature = "proxy-siblings")]
    pub(super) fn slot_behind(&self, thread: Handle) -> usize {
        process::slot_behind(self.context.handle(), thread).expect("its slot")
    }

    /// Makes syscall `number` with up to five arguments from ring 3.
    pub(super) fn call(&mut self, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
        self.post(number, args);
        self.finish()
    }

    /// Makes a syscall whose sixth argument is passed in r9.
    pub(super) fn call_six(&mut self, number: u64, args: [u64; 6]) -> Result<u64, AxiomError> {
        self.post_six(number, args);
        self.finish()
    }

    /// Posts a syscall whose sixth argument is passed in r9.
    pub(super) fn post_six(&mut self, number: u64, args: [u64; 6]) {
        self.first.post_six(number, args);
    }

    /// Posts syscall `number` without waiting for it (it may block); the
    /// next `finish` waits for its result.
    pub(super) fn post(&mut self, number: u64, args: [u64; 5]) {
        self.first.post(number, args);
    }

    /// The scheduler slot of the first thread.
    pub(super) fn slot(&self) -> usize {
        self.context.slot().expect("proxy slot")
    }

    /// The kernel's handle to the proxy process.
    #[cfg(any(
        feature = "test-fs-negative",
        feature = "test-ipc",
        feature = "test-jobs-root",
        feature = "test-netd",
        feature = "test-services",
        feature = "test-tcp",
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
            root: self.first.root,
        }
    }

    /// Makes every later call read 8 bytes at `before` right before it and at
    /// `after` right after it, from ring 3. 0 reads nothing.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn read_around(&mut self, before: u64, after: u64) {
        self.first.set_word(READ_BEFORE, before);
        self.first.set_word(READ_AFTER, after);
    }

    /// What the read after the last call found.
    #[cfg(feature = "user-page-hooks")]
    pub(super) fn found(&self) -> u64 {
        self.first.word(FOUND)
    }

    /// How the proxy ended, once it has.
    pub(super) fn end(&self) -> UserReturn {
        self.context.wait().expect("the proxy ends")
    }

    /// Executes a port read immediately after the next syscall. The high bit
    /// repeats the read until the process is stopped.
    #[cfg(feature = "test-udev-negative")]
    pub(super) fn read_port_after_call(&mut self, port: u16, op: PortRead) {
        self.first
            .set_word(28, u64::from(u32::from(port) | op as u32));
    }

    /// Requests a second read before the proxy reports the first result.
    #[cfg(feature = "test-udev-negative")]
    pub(super) fn follow_port_read(&mut self, port: u16) {
        self.first.set_word(31, u64::from(port));
    }

    /// What the last direct port read returned.
    #[cfg(feature = "test-udev-negative")]
    pub(super) fn port_value(&self) -> u64 {
        self.first.word(29)
    }

    /// Whether the posted syscall has returned.
    pub(super) fn is_done(&self) -> bool {
        self.first.is_done()
    }

    /// Waits for the posted syscall's result, and looks for it before each turn
    /// of the reaper. So the kernel is as the call has left it.
    #[cfg(any(
        feature = "test-delegate-end",
        feature = "test-last-close",
        feature = "test-timers",
        feature = "test-waitset"
    ))]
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
        self.first.finish(self.context.handle())
    }

    /// Copies `bytes` into the proxy's memory at `virt` (any page span).
    pub(super) fn write(&mut self, virt: u64, bytes: &[u8]) {
        write(self.first.root, (virt, bytes));
    }

    /// Copies the proxy's memory at `virt` into `out`.
    pub(super) fn read(&self, virt: u64, out: &mut [u8]) {
        read(self.first.root, (virt, out));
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
        process::child_grants(self.context.handle(), child)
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

    pub(super) fn send_args(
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

    /// Repeatedly sends one message from ring 3, and drains the replies whenever as
    /// many messages as a queue holds have none. The proxy stops when its process is
    /// closed.
    #[cfg(feature = "test-shm")]
    pub(super) fn flood(
        &mut self,
        endpoint: Handle,
        (bytes, transfers): (&[u8], &[abi::channel::HandleTransfer]),
    ) {
        let args = self.native_send_args(endpoint, (bytes, transfers));
        self.first.set_word(BUSY_SENDS, 1);
        self.post(syscall::CHANNEL_SEND, args);
    }

    /// How often the busy sender had as many messages without a reply as a queue holds.
    #[cfg(feature = "test-shm")]
    pub(super) fn busy_sends(&self) -> u64 {
        self.first.word(BUSY_SENDS).saturating_sub(1)
    }

    /// Posts a store of one byte to `address` after the next system call.
    #[cfg(any(
        feature = "test-ipc",
        feature = "test-shm-negative",
        feature = "test-msg",
        feature = "test-udev-negative"
    ))]
    pub(super) fn write_after(&mut self, address: u64) {
        self.first.set_word(WRITE_AFTER, address);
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
    pub(super) fn wait_any_args(&mut self, endpoints: &[Handle], timeout: u64) -> [u64; 5] {
        let mut words = alloc::vec::Vec::new();
        for handle in endpoints {
            words.extend_from_slice(&handle.to_raw().to_le_bytes());
        }
        self.write(PATH_A, &words);
        [PATH_A, endpoints.len() as u64, timeout, 0, 0]
    }

    /// Waits on `endpoints`; returns the ready index.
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

/// Copies `bytes` to `virt` in the address space `root`.
fn write(root: u64, (mut virt, mut bytes): (u64, &[u8])) {
    while !bytes.is_empty() {
        let take = bytes.len().min(left_in_page(virt));
        let (now, rest) = bytes.split_at(take);
        memory::poke_user(UserAddress { root, virt }, now).expect("proxy page mapped");
        virt += take as u64;
        bytes = rest;
    }
}

/// Copies the memory at `virt` in the address space `root` into `out`.
fn read(root: u64, (mut virt, mut out): (u64, &mut [u8])) {
    while !out.is_empty() {
        let take = out.len().min(left_in_page(virt));
        let (now, rest) = out.split_at_mut(take);
        memory::peek_user(UserAddress { root, virt }, now).expect("proxy page mapped");
        virt += take as u64;
        out = rest;
    }
}

pub(super) fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// The handle a syscall returned in a result register.
fn handle_from(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("32-bit handle"))
}

/// Bytes from `virt` to the end of its page.
fn left_in_page(virt: u64) -> usize {
    to_usize(user::PAGE_SIZE - virt % user::PAGE_SIZE)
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
