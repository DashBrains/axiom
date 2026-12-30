//! `test-user-copy`: what a system call does when a page of its buffer is
//! absent, or when a mapping, a record, or a handle changes while it waits
//! (ADR 0045).
//!
//! Every call comes from ring 3 through the syscall proxy. The test takes
//! pages away and brings them back as the memory manager would. A hook runs
//! an action after a chosen round of a call, when the call holds no lock, so
//! it also reaches the time between a round and the sleep, and the time of
//! the device work of a file call.
//!
//! - **Presence:** a call waits for an absent page, shows no effect
//!   meanwhile, and then completes once. A second page can leave during the
//!   wait, and the call waits again.
//! - **Refusals:** a page that cannot be supplied, a deadline, an unmap, a
//!   protect, or a closed handle ends the call with its error and no effect.
//! - **Deadlines:** the first event that ends a wait decides. A late page does
//!   not undo a timeout, and a wake for something else does not extend it.
//! - **Records:** a grant record is read once, so a later change to it has no
//!   effect. A call never waits for a record, or for its data, with a handle
//!   that is closed.
//! - **Device calls:** a file call checks its handle and its output again
//!   after the device work. A write that is done reports its count.
//! - **Copies:** each round runs with the user half of the address space
//!   hidden, so a kernel access to a user address is fatal here. A page the
//!   kernel wrote is marked as modified.
//! - **Leaks:** no registration is left, and every count returns to its
//!   baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{FOREVER, WaitCondition, WaitEntry};
use abi::clock::{self as clock_abi, ClockInfo};
use abi::fs::{CREATE, SEEK_CURRENT, SEEK_SET, Stat};
use abi::memory::Permissions;
use abi::process::{ExitStatus, Grant};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user, version};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use handle_table::Access;

use crate::arch::paging::PageChange;
use crate::memory;
use crate::objects;
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::{Space, arm, is_waiting, page_waits};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, pattern};
use crate::{arch, console};

const READ: u64 = Rights::READ.bits() as u64;
const WRITE: u64 = Rights::WRITE.bits() as u64;
/// The second data page.
const DATA_2: u64 = DATA + user::PAGE_SIZE;
/// The page of both path slots.
const PATHS: u64 = PATH_A;
/// Ticks to give a call before a check fails.
const PATIENCE: u64 = 2_000;
/// Printed by a console `write` that first fails and then waits. The harness
/// expects it once.
const LINE: &[u8] = b"user-copy: this line appears once\n";

/// What a [`Hook`] saw. Each check stores its own value first.
static SEEN: AtomicUsize = AtomicUsize::new(0);

/// A system call: its number and its arguments.
type Call = (u64, [u64; 5]);

/// Hides the user half of the running address space until it is dropped, by
/// activating the kernel's own table.
pub(crate) struct HiddenUserHalf {
    root: u64,
}

impl HiddenUserHalf {
    /// `root` is the address space of the running thread.
    pub(crate) fn new(root: u64) -> Self {
        let kernel = memory::kernel_root().expect("kernel root");
        // SAFETY: the kernel's own table maps the running code, stack, and
        // data (P6).
        unsafe { arch::switch_address_space(kernel) };
        Self { root }
    }
}

impl Drop for HiddenUserHalf {
    fn drop(&mut self) {
        // SAFETY: the running thread's address space is live for as long as
        // the thread runs, and shares the kernel half (P6).
        unsafe { arch::switch_address_space(self.root) };
    }
}

/// Lets the other threads run until `done` holds. `false` if that takes too
/// long.
fn yield_until(mut done: impl FnMut() -> bool) -> bool {
    let end = clock::ticks() + PATIENCE;
    while !done() {
        if clock::ticks() > end {
            return false;
        }
        scheduler::kernel_yield();
    }
    true
}

/// Posts `wait_any` or `channel_wait` with one absent record at `DATA`, and
/// returns the deadline of its wait. No preparation reaches it, however slow the
/// host is. The test moves the clock on to it.
fn post_timed(proxy: &mut Proxy, number: u64) -> Option<u64> {
    let time = match number {
        syscall::WAIT_ANY => FAR,
        _ => deadline_in(FAR),
    };
    proxy.post(number, [DATA, 1, time, 0, 0]);
    let mut found = None;
    yield_until(|| {
        found = timed_wait(proxy);
        found.is_some()
    });
    found
}

/// The deadline of the page wait that the call is in.
fn timed_wait(proxy: &Proxy) -> Option<u64> {
    match scheduler::state(proxy.slot()) {
        ThreadState::Blocked(Block::PageUntil(deadline)) => Some(deadline),
        ThreadState::Free
        | ThreadState::Runnable
        | ThreadState::Running
        | ThreadState::Blocked(_)
        | ThreadState::Stopped(_) => None,
    }
}

/// The proxy, its address space, and what the test does to them.
struct Bench {
    checks: Checks,
    proxy: Proxy,
    space: Space,
}

impl Bench {
    /// Whether the proxy's call waits for a page.
    fn waits(&self) -> bool {
        yield_until(|| is_waiting(self.proxy.slot()))
    }

    /// Whether the call runs another round and then waits again. `wake`
    /// starts the round.
    fn waits_again_after(&self, wake: impl FnOnce(&Self)) -> bool {
        let slot = self.proxy.slot();
        let before = scheduler::switch_ins(slot);
        wake(self);
        yield_until(|| scheduler::switch_ins(slot) != before) && self.waits()
    }

    /// Changes the proxy's page at `page`, and starts the next round of a
    /// call that waits, unless the change is one a waiting call can ignore.
    fn change(&self, page: u64, change: PageChange) {
        self.space.change(page, change);
    }

    /// Says that the page a call waits for cannot be supplied.
    fn refuse(&self) {
        self.space.refuse();
    }

    /// Maps a new data page that starts with `bytes`.
    fn map(&self, page: u64, bytes: &[u8]) {
        self.space.map(page, bytes);
    }

    fn unmap(&self, page: u64) {
        self.space.unmap(page);
    }

    /// Replaces the page at `page` with a new, empty one.
    fn replace(&self, page: u64) {
        self.unmap(page);
        self.map(page, b"");
    }

    /// Checks that the call waits for a page after it is posted.
    fn post(&mut self, name: &str, (number, args): Call) {
        self.proxy.post(number, args);
        let waits = self.waits();
        self.checks.check(name).equals(waits, true);
    }

    /// Posts a `wait_any` whose handle array at `DATA` is absent, and returns
    /// its deadline, which has not passed. See [`post_timed`].
    fn post_timed(&mut self, name: &str) -> u64 {
        let deadline = post_timed(&mut self.proxy, syscall::WAIT_ANY);
        self.is(name, (deadline.is_some(), true));
        deadline.expect("a deadline")
    }

    /// Checks the result of the posted call.
    fn finish(&mut self, name: &str, want: Result<u64, AxiomError>) {
        let result = self.proxy.finish();
        self.checks.check(name).equals(result, want);
    }

    fn is<T: core::fmt::Debug + PartialEq>(&mut self, name: &str, (got, want): (T, T)) {
        self.checks.check(name).equals(got, want);
    }

    /// Checks the offset of an open file.
    fn offset_is(&mut self, name: &str, (file, want): (Handle, u64)) {
        let offset = self.proxy.seek(file, 0, SEEK_CURRENT);
        self.checks.check(name).equals(offset, Ok(want));
    }

    /// Takes the page at `page` away and calls until the page is refused.
    fn refused(&mut self, name: &str, (page, (number, args)): (u64, Call)) {
        self.change(page, PageChange::Leave);
        self.proxy.post(number, args);
        assert!(self.waits(), "{name}: waits");
        self.refuse();
        self.finish(name, Err(AxiomError::PageUnavailable));
        self.change(page, PageChange::Arrive);
    }

    fn data(&self, at: u64, length: usize) -> Vec<u8> {
        let mut bytes = alloc::vec![0; length];
        self.proxy.read(at, &mut bytes);
        bytes
    }

    /// Stores grant records for `grants` at `at`.
    fn write_grants(&mut self, at: u64, grants: &[(Handle, Rights)]) {
        let records: Vec<u8> = grants
            .iter()
            .flat_map(|&(handle, rights)| Grant { handle, rights }.encode())
            .collect();
        self.proxy.write(at, &records);
    }

    /// An action that closes `handle` in the proxy's table, as another thread
    /// of its process would.
    fn closer(&self, handle: Handle) -> impl FnOnce() + Send + 'static {
        let process = process::object_id(self.proxy.process()).expect("proxy id");
        move || crate::syscall::close_handle(process, raw(handle)).expect("close")
    }
}

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

/// Messages queued in every channel.
fn queued() -> usize {
    objects::with_objects(|arena, _| {
        arena
            .iter()
            .filter_map(|(_, object)| object.as_channel().ok())
            .filter_map(|endpoint| endpoint.queue().ok().map(message_queue::Queue::len))
            .sum()
    })
}

/// The handles the proxy starts with.
#[derive(Clone, Copy)]
struct Handles {
    root: Handle,
    console: Handle,
    device: Handle,
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let device = objects::net_device().expect("a network device is bound");
    let baseline = counts();

    let (proxy, handles) = Proxy::new(&[
        (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
        (
            boot.console,
            Rights::READ | Rights::WRITE | Rights::DUPLICATE,
        ),
        (device, Rights::READ | Rights::WRITE),
    ]);
    let handles = Handles {
        root: handles[0],
        console: handles[1],
        device: handles[2],
    };
    let space = proxy.space();
    let mut bench = Bench {
        checks: Checks::new("user-copy"),
        proxy,
        space,
    };

    inputs(&mut bench);
    outputs(&mut bench);
    records(&mut bench, handles.root);
    handles_closed(&mut bench);
    argument_closed(&mut bench, handles.root);
    deadlines(&mut bench);
    channel_wait_deadline(&mut bench);
    clock_info(&mut bench);
    late_events(&mut bench);
    checks_first(&mut bench, handles.root);
    refused_beside_a_change(&mut bench);
    empty_buffers(&mut bench, handles);
    console_calls(&mut bench, handles.console);
    random(&mut bench);
    files(&mut bench, handles.root);
    paths(&mut bench, handles.root);
    programs(&mut bench, handles);
    network(&mut bench, handles.device);
    killed(&mut bench);
    killed_after_device_work(&mut bench);

    let Bench {
        mut checks, proxy, ..
    } = bench;
    drop(proxy);
    checks
        .check("no page wait is left registered")
        .equals(page_waits(), 0);
    checks
        .check("every count is back at its baseline")
        .equals(counts(), baseline);
    crate::filesystem::check().expect("consistent RAM tree");
    checks.finish();
}

/// A buffer the kernel reads, through `send`.
fn inputs(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    let queued_before = queued();

    b.proxy.write(DATA, b"early");
    b.change(DATA, PageChange::Leave);
    b.post(
        "a call waits for an absent page",
        (syscall::SEND, [raw(from), DATA, 5, 0, 0]),
    );
    b.is(
        "nothing is visible during the wait",
        (queued(), queued_before),
    );
    let again = b.waits_again_after(|b| b.space.wake());
    b.is("a wake without the page starts another wait", (again, true));
    b.proxy.write(DATA, b"later");
    b.change(DATA, PageChange::Arrive);
    b.finish("the call completes when the page arrives", Ok(0));
    b.is("it takes effect once", (queued(), queued_before + 1));
    let received = b.proxy.receive(to, 64, 0).map(|(bytes, _)| bytes);
    b.is(
        "with the bytes the page arrived with",
        (received, Ok(b"later".to_vec())),
    );

    b.proxy.write(DATA, b"split");
    b.refused(
        "a page that cannot be supplied is PageUnavailable",
        (DATA, (syscall::SEND, [raw(from), DATA, 5, 0, 0])),
    );
    b.is("and nothing is sent", (queued(), queued_before));

    // Two pages: the second leaves as the first arrives.
    let across = DATA_2 - 4;
    b.proxy.write(across, b"two pages");
    b.change(DATA, PageChange::Leave);
    b.post(
        "a buffer across two pages waits for the first",
        (syscall::SEND, [raw(from), across, 9, 0, 0]),
    );
    let again = b.waits_again_after(|b| {
        b.change(DATA_2, PageChange::Leave);
        b.change(DATA, PageChange::Arrive);
    });
    b.is(
        "a second page that left during the wait is waited for",
        (again, true),
    );
    b.is("still with no effect", (queued(), queued_before));
    let again = b.waits_again_after(|b| {
        b.change(DATA, PageChange::Leave);
        b.change(DATA_2, PageChange::Arrive);
    });
    b.is("and the first again when it has left", (again, true));
    b.change(DATA, PageChange::Arrive);
    b.finish("the call completes with both present", Ok(0));
    let received = b.proxy.receive(to, 64, 0).map(|(bytes, _)| bytes);
    b.is(
        "with the bytes of both",
        (received, Ok(b"two pages".to_vec())),
    );

    // Mappings that change during the wait.
    b.change(DATA, PageChange::Leave);
    b.post(
        "a call waits before a page is replaced",
        (syscall::SEND, [raw(from), DATA, 5, 0, 0]),
    );
    b.unmap(DATA);
    b.map(DATA, b"fresh");
    b.finish("a new mapping at the address is used", Ok(0));
    let received = b.proxy.receive(to, 64, 0).map(|(bytes, _)| bytes);
    b.is("with its own bytes", (received, Ok(b"fresh".to_vec())));

    b.change(DATA, PageChange::Leave);
    b.post(
        "a call waits before a page is unmapped",
        (syscall::SEND, [raw(from), across, 9, 0, 0]),
    );
    b.unmap(DATA_2);
    b.finish(
        "an unmap of the other page is InvalidArgument",
        Err(AxiomError::InvalidArgument),
    );
    b.map(DATA_2, b"");
    b.is("and sends nothing", (queued(), queued_before));

    // The page arrives after the round, before the thread sleeps.
    let space = b.space;
    arm(1, move || space.change(DATA, PageChange::Arrive));
    let sent = b.proxy.call(syscall::SEND, [raw(from), DATA, 5, 0, 0]);
    b.is("an arrival before the sleep is not lost", (sent, Ok(0)));
    b.proxy.receive(to, 64, 0).expect("drain");

    b.proxy.close(from).expect("close");
    b.proxy.close(to).expect("close");
}

/// Buffers the kernel writes, through `receive`.
fn outputs(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    let queued_before = queued();
    let two_buffers = [raw(to), DATA, 64, DATA_2, 1];

    b.proxy.send(from, b"kept", &[]).expect("send");
    b.refused(
        "a refused output page is PageUnavailable",
        (DATA, (syscall::RECEIVE, two_buffers)),
    );
    b.is(
        "and the message stays queued",
        (queued(), queued_before + 1),
    );

    b.change(DATA, PageChange::Leave);
    b.post(
        "a receive waits before a protect",
        (syscall::RECEIVE, two_buffers),
    );
    b.change(DATA, PageChange::Protect);
    b.finish(
        "an output that lost WRITE is InvalidArgument",
        Err(AxiomError::InvalidArgument),
    );
    b.replace(DATA);

    b.change(DATA, PageChange::Leave);
    b.post(
        "a receive waits before an unmap",
        (syscall::RECEIVE, two_buffers),
    );
    b.unmap(DATA_2);
    b.finish(
        "an unmap of the buffer it does not wait for counts too",
        Err(AxiomError::InvalidArgument),
    );
    b.map(DATA_2, b"");
    b.is("the message is still queued", (queued(), queued_before + 1));

    b.change(DATA, PageChange::Arrive);
    b.change(DATA_2, PageChange::Leave);
    b.post(
        "an absent handle buffer is waited for",
        (syscall::RECEIVE, two_buffers),
    );
    b.is("before the message is taken", (queued(), queued_before + 1));
    b.change(DATA_2, PageChange::Arrive);
    b.finish("and then it is", Ok(4));
    b.is("once", (queued(), queued_before));

    // The call waits for the message first, and then for the page.
    b.change(DATA, PageChange::Leave);
    b.proxy.post(syscall::RECEIVE, two_buffers);
    let slot = b.proxy.slot();
    yield_until(|| matches!(scheduler::state(slot), ThreadState::Blocked(_)));
    let state = scheduler::state(slot);
    b.is(
        "a receive with no message waits for one",
        (
            state,
            ThreadState::Blocked(Block::Message { deadline: u64::MAX }),
        ),
    );
    b.closer(from)();
    b.finish(
        "a closed peer ends it without the page",
        Err(AxiomError::PeerClosed),
    );
    b.change(DATA, PageChange::Arrive);
    b.proxy.close(to).expect("close");

    // Bytes first, then handles, when both buffers are one.
    let (from, to) = b.proxy.channel().expect("channel");
    let (granted, other) = b.proxy.channel().expect("channel");
    b.proxy
        .send(from, b"ABCDEFGH", &[(granted, Rights::READ)])
        .expect("send");
    b.change(DATA, PageChange::Clean);
    let received = b.proxy.call(syscall::RECEIVE, [raw(to), DATA, 64, DATA, 1]);
    b.is("one buffer for both outputs", (received, Ok(8 | (1 << 32))));
    b.is(
        "holds the handle over the bytes",
        (b.data(DATA + 4, 4), b"EFGH".to_vec()),
    );
    let modified = memory::user_page_modified(b.space.address(DATA));
    b.is(
        "a page the kernel wrote is modified",
        (modified, Some(true)),
    );

    let moved = u32::from_le_bytes(b.data(DATA, 4).try_into().expect("four bytes"));
    b.change(DATA, PageChange::Clean);
    b.proxy
        .call(syscall::SEND, [raw(from), DATA, 8, 0, 0])
        .expect("send");
    let modified = memory::user_page_modified(b.space.address(DATA));
    b.is("a page the kernel read is not", (modified, Some(false)));

    for handle in [from, to, granted, other, Handle::from_raw(moved)] {
        b.proxy.close(handle).expect("close");
    }
}

/// Grant records are read once.
fn records(b: &mut Bench, root: Handle) {
    let (from, to) = b.proxy.channel().expect("channel");
    let file = b
        .proxy
        .open(root, "granted", READ | WRITE | CREATE | dup())
        .expect("create");
    let args = [raw(from), DATA, 4, PATH_B, 1];

    b.write_grants(PATH_B, &[(file, Rights::READ)]);
    b.proxy.write(DATA, b"file");
    b.change(DATA, PageChange::Leave);
    b.post(
        "a send waits after it read its grant record",
        (syscall::SEND, args),
    );
    b.write_grants(PATH_B, &[(file, Rights::READ | Rights::WRITE)]);
    b.change(DATA, PageChange::Arrive);
    b.finish("a changed record does not refuse it", Ok(0));
    let (_, handles) = b.proxy.receive(to, 64, 1).expect("receive");
    let written = b.proxy.write_file(handles[0], DATA, b"no");
    b.is(
        "the grant has the rights that were checked",
        (written, Err(AxiomError::AccessDenied)),
    );
    b.proxy.close(handles[0]).expect("close");

    b.change(PATHS, PageChange::Leave);
    b.post("a send waits for the record's page", (syscall::SEND, args));
    b.write_grants(PATH_B, &[(file, Rights::READ)]);
    b.change(PATHS, PageChange::Arrive);
    b.finish("and uses the record that arrives", Ok(0));
    let (_, handles) = b.proxy.receive(to, 64, 1).expect("receive");
    b.is("with its one handle", (handles.len(), 1));
    b.proxy.close(handles[0]).expect("close");

    // A bad handle argument comes before the wait for the record.
    b.change(PATHS, PageChange::Leave);
    let refused = b.proxy.call(syscall::SEND, [raw(file), DATA, 4, PATH_B, 1]);
    b.is(
        "a bad handle argument is refused before any wait",
        (refused, Err(AxiomError::WrongKind)),
    );
    b.change(PATHS, PageChange::Arrive);

    // A granted handle that is closed during the wait.
    let copy = b.proxy.duplicate(file, Rights::READ | Rights::DUPLICATE);
    let copy = copy.expect("duplicate");
    let queued_before = queued();
    b.write_grants(PATH_B, &[(copy, Rights::READ)]);
    b.change(DATA, PageChange::Leave);
    b.post(
        "a send waits before its granted handle is closed",
        (syscall::SEND, args),
    );
    b.closer(copy)();
    b.finish(
        "a grant closed during the wait is InvalidHandle",
        Err(AxiomError::InvalidHandle),
    );
    b.is("and sends nothing", (queued(), queued_before));
    b.change(DATA, PageChange::Arrive);

    for handle in [from, to, file] {
        b.proxy.close(handle).expect("close");
    }
    b.proxy.unlink(root, "granted").expect("unlink");
}

fn dup() -> u64 {
    u64::from(Rights::DUPLICATE.bits())
}

/// Closing a handle starts the next round of a call that waits.
fn handles_closed(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    let (other, last) = b.proxy.channel().expect("channel");

    b.change(DATA, PageChange::Leave);
    b.post(
        "a send waits before its endpoint is closed",
        (syscall::SEND, [raw(from), DATA, 1, 0, 0]),
    );
    let close = b.closer(other);
    let again = b.waits_again_after(|_| close());
    b.is("a close it does not need lets it wait on", (again, true));
    b.closer(from)();
    b.finish(
        "a closed handle ends it without the page",
        Err(AxiomError::InvalidHandle),
    );
    b.change(DATA, PageChange::Arrive);

    b.proxy.close(to).expect("close");
    b.proxy.close(last).expect("close");
}

/// A handle among the arguments is checked again while a call waits for its
/// grant record.
fn argument_closed(b: &mut Bench, root: Handle) {
    let (from, to) = b.proxy.channel().expect("channel");
    b.write_grants(PATH_B, &[(to, Rights::READ)]);
    b.change(PATHS, PageChange::Leave);
    b.post(
        "a send waits for its grant record",
        (syscall::SEND, [raw(from), DATA, 1, PATH_B, 1]),
    );
    b.closer(from)();
    b.finish(
        "a closed endpoint ends it without the record",
        Err(AxiomError::InvalidHandle),
    );
    b.change(PATHS, PageChange::Arrive);
    b.proxy.close(to).expect("close");

    let hello = b.proxy.open(root, "bin/hello", READ).expect("open");
    b.change(PATHS, PageChange::Leave);
    b.post(
        "a spawn waits for its grant record",
        (syscall::SPAWN, [raw(hello), PATH_B, 1, DATA, 1]),
    );
    b.closer(hello)();
    b.finish(
        "a closed program file ends it without the record",
        Err(AxiomError::InvalidHandle),
    );
    b.change(PATHS, PageChange::Arrive);
}

/// The timeouts of `wait_any` also bound waits for its input page.
fn deadlines(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    b.proxy.send(from, b"m", &[]).expect("send");
    b.proxy.write(DATA, &to.to_raw().to_le_bytes());

    b.change(DATA, PageChange::Leave);
    let result = b.proxy.call(syscall::WAIT_ANY, [DATA, 1, 3, 0, 0]);
    b.is(
        "a deadline ends the wait for a page",
        (result, Err(AxiomError::TimedOut)),
    );
    b.is("and removes the registration", (page_waits(), 0));
    b.post(
        "a call without a deadline waits on",
        (syscall::WAIT_ANY, [DATA, 1, FOREVER, 0, 0]),
    );
    b.change(DATA, PageChange::Arrive);
    b.finish("and finds the endpoint ready", Ok(0));

    let result = b.proxy.call(syscall::WAIT_ANY, [DATA, 1, 0, 0, 0]);
    b.is("a zero timeout succeeds on a present page", (result, Ok(0)));
    b.change(DATA, PageChange::Leave);
    SEEN.store(usize::MAX, Ordering::Relaxed);
    arm(1, || SEEN.store(page_waits(), Ordering::Relaxed));
    let result = b.proxy.call(syscall::WAIT_ANY, [DATA, 1, 0, 0, 0]);
    b.is(
        "a zero timeout on an absent page is TimedOut",
        (result, Err(AxiomError::TimedOut)),
    );
    b.is(
        "and never registers a wait",
        (SEEN.load(Ordering::Relaxed), 0),
    );
    b.change(DATA, PageChange::Arrive);

    b.proxy.close(from).expect("close");
    b.proxy.close(to).expect("close");
}

/// The readiness deadline also covers copying the entry array.
fn channel_wait_deadline(b: &mut Bench) {
    let (mut p, _) = Proxy::for_version(version::CURRENT, &[]);
    let (sender, receiver) = p.channel().expect("channel");
    p.send(sender, b"ready", &[]).expect("queue a message");
    p.write(
        DATA,
        &WaitEntry::new(receiver, WaitCondition::Receive).encode(),
    );
    let space = p.space();
    space.change(DATA, PageChange::Leave);
    let deadline = post_timed(&mut p, syscall::CHANNEL_WAIT);
    clock::advance_to(deadline.expect("channel_wait waits for its absent entries"));
    b.is(
        "channel_wait times out on its absent entry page",
        (p.finish(), Err(AxiomError::TimedOut)),
    );
    let deadline = post_timed(&mut p, syscall::CHANNEL_WAIT);
    clock::advance_to(deadline.expect("channel_wait waits again"));
    space.unmap(DATA);
    b.is(
        "an unmap of its entries at the deadline is InvalidArgument",
        (p.finish(), Err(AxiomError::InvalidArgument)),
    );
    space.map(DATA, b"");
    space.change(DATA, PageChange::Leave);
    p.post(syscall::CHANNEL_WAIT, [DATA, 1, 0, 0, 0]);
    let limit = clock::ticks() + PATIENCE;
    while !p.is_done() {
        assert!(
            !is_waiting(p.slot()) && clock::ticks() < limit,
            "a passed deadline parked on an absent page"
        );
        scheduler::kernel_yield();
    }
    b.is(
        "channel_wait polls an absent entry page without waiting",
        (p.finish(), Err(AxiomError::TimedOut)),
    );
}

/// The record of `clock_info` on a page that is absent.
fn clock_info(b: &mut Bench) {
    let (mut p, _) = Proxy::for_version(version::CURRENT, &[]);
    let space = p.space();
    let args = [u64::from(clock_abi::MONOTONIC), DATA, 0, 0, 0];

    space.change(DATA, PageChange::Leave);
    p.post(syscall::CLOCK_INFO, args);
    assert!(yield_until(|| is_waiting(p.slot())), "it waits");
    space.refuse();
    b.is(
        "clock_info on a page that cannot be supplied",
        (p.finish(), Err(AxiomError::PageUnavailable)),
    );
    p.post(syscall::CLOCK_INFO, args);
    assert!(yield_until(|| is_waiting(p.slot())), "it waits again");
    space.change(DATA, PageChange::Arrive);
    let result = p.finish();
    let mut record = [0; ClockInfo::SIZE];
    p.read(DATA, &mut record);
    b.is(
        "and on one that arrives",
        (
            (result, ClockInfo::decode(&record).resolution),
            (Ok(0), clock_abi::TICK_NANOS),
        ),
    );
}

/// Events around the deadline of a wait. The kernel thread is not preempted,
/// so the waiting thread runs only when the test lets it.
fn late_events(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    b.proxy.send(from, b"m", &[]).expect("send");
    b.proxy.write(DATA, &to.to_raw().to_le_bytes());

    b.change(DATA, PageChange::Leave);
    let deadline = b.post_timed("a call with a deadline waits");
    clock::advance_to(deadline);
    b.change(DATA, PageChange::Arrive);
    b.finish(
        "a page that arrives after the deadline is too late",
        Err(AxiomError::TimedOut),
    );

    b.change(DATA, PageChange::Leave);
    let deadline = b.post_timed("it waits again");
    b.refuse();
    clock::advance_to(deadline);
    b.finish(
        "a refusal before the deadline stays",
        Err(AxiomError::PageUnavailable),
    );
    let deadline = b.post_timed("also this one waits");
    clock::advance_to(deadline);
    b.refuse();
    b.finish(
        "a refusal after the deadline is TimedOut",
        Err(AxiomError::TimedOut),
    );
    let space = b.space;
    arm(1, move || {
        clock::advance_to(clock::ticks() + 4);
        space.refuse();
    });
    let result = b.proxy.call(syscall::WAIT_ANY, [DATA, 1, 3, 0, 0]);
    b.is(
        "also if the thread has not parked yet",
        (result, Err(AxiomError::TimedOut)),
    );

    let deadline = b.post_timed("and once more");
    let again = (0..3).all(|_| b.waits_again_after(|b| b.space.wake()));
    b.is(
        "wakes for other pages do not extend the deadline",
        ((again, timed_wait(&b.proxy)), (true, Some(deadline))),
    );
    clock::advance_to(deadline);
    b.finish("which ends the call", Err(AxiomError::TimedOut));

    // The waiting thread does not run between these events.
    let deadline = b.post_timed("and a last time");
    b.space.wake();
    clock::advance_to(deadline);
    b.change(DATA, PageChange::Arrive);
    b.finish(
        "a wake for another page does not let a late page win",
        Err(AxiomError::TimedOut),
    );
    b.is("no registration is left", (page_waits(), 0));

    b.proxy.close(from).expect("close");
    b.proxy.close(to).expect("close");
}

/// After a wait that ended without its page, a call still reports a handle or a
/// buffer that is no longer good.
fn checks_first(b: &mut Bench, root: Handle) {
    b.change(DATA, PageChange::Leave);
    let deadline = b.post_timed("a call waits for its array");
    clock::advance_to(deadline);
    b.unmap(DATA);
    b.finish(
        "an unmap at the deadline is InvalidArgument",
        Err(AxiomError::InvalidArgument),
    );
    b.map(DATA, b"");

    b.change(DATA, PageChange::Leave);
    let deadline = b.post_timed("it waits for the new page");
    clock::advance_to(deadline);
    let range = (DATA, user::PAGE_SIZE);
    let protect = |b: &Bench, permissions| {
        b.space
            .begin_protect(range, permissions)
            .complete(|| ())
            .expect("protect");
    };
    protect(b, Permissions::NONE);
    b.finish(
        "a loss of READ at the deadline is InvalidArgument",
        Err(AxiomError::InvalidArgument),
    );
    protect(b, Permissions::READ_WRITE);

    let (from, to) = b.proxy.channel().expect("channel");
    let send = (syscall::SEND, [raw(from), DATA, 1, 0, 0]);
    b.change(DATA, PageChange::Leave);
    b.post("a send waits for its bytes", send);
    b.refuse();
    b.unmap(DATA);
    b.finish(
        "an unmap after the refusal is InvalidArgument",
        Err(AxiomError::InvalidArgument),
    );
    b.map(DATA, b"");
    b.change(DATA, PageChange::Leave);
    b.post("and once more", send);
    b.refuse();
    b.closer(from)();
    b.finish(
        "a close after the refusal is InvalidHandle",
        Err(AxiomError::InvalidHandle),
    );
    b.change(DATA, PageChange::Arrive);
    b.proxy.close(to).expect("close");

    // The last round of a read, after the device work.
    let space = b.space;
    let file = b.proxy.open(root, "bin/hello", READ).expect("open");
    let read = (syscall::READ, [raw(file), DATA, 8, 0, 0]);
    arm(1, move || space.change(DATA, PageChange::Leave));
    b.post("a read waits after its device work", read);
    b.refuse();
    b.finish("and can be refused there", Err(AxiomError::PageUnavailable));
    b.change(DATA, PageChange::Arrive);
    arm(1, move || space.change(DATA, PageChange::Leave));
    b.post("it waits there again", read);
    b.refuse();
    b.closer(file)();
    b.finish(
        "a close after that refusal is InvalidHandle too",
        Err(AxiomError::InvalidHandle),
    );
    b.change(DATA, PageChange::Arrive);
    b.is("and no registration is left", (page_waits(), 0));
}

/// A refused page says nothing about a range that is changing.
fn refused_beside_a_change(b: &mut Bench) {
    let (from, to) = b.proxy.channel().expect("channel");
    b.proxy.write(DATA, b"r");
    let range = (DATA, user::PAGE_SIZE);
    let change = b.space.begin_protect(range, Permissions::READ);
    b.post(
        "a call waits for a change of its buffer",
        (syscall::SEND, [raw(from), DATA, 1, 0, 0]),
    );
    let again = b.waits_again_after(Bench::refuse);
    b.is("a refused page does not end it", (again, true));
    change.complete(|| ()).expect("protect");
    b.finish("the end of the change does", Ok(0));

    b.space
        .begin_protect(range, Permissions::READ_WRITE)
        .complete(|| ())
        .expect("protect");
    b.proxy.close(from).expect("close");
    b.proxy.close(to).expect("close");
}

/// An empty buffer names no page, wherever it points in the window.
fn empty_buffers(b: &mut Bench, handles: Handles) {
    let directory = b.proxy.open(handles.root, "", READ).expect("open");
    b.change(DATA, PageChange::Leave);
    for (name, (number, args), want) in [
        (
            "an empty console write needs no page",
            (syscall::WRITE, [raw(handles.console), DATA + 5, 0, 0, 0]),
            Ok(0),
        ),
        (
            "an empty console read needs none",
            (syscall::READ, [raw(handles.console), DATA + 5, 0, 0, 0]),
            Ok(0),
        ),
        (
            "an empty buffer outside the window is InvalidArgument",
            (
                syscall::WRITE,
                [raw(handles.console), user::WINDOW_END + 1, 0, 0, 0],
            ),
            Err(AxiomError::InvalidArgument),
        ),
        (
            "an entry that cannot fit is refused without a wait",
            (syscall::READDIR, [raw(directory), 0, DATA + 5, 0, 0]),
            Err(AxiomError::InvalidArgument),
        ),
    ] {
        let result = b.proxy.call(number, args);
        b.is(name, (result, want));
    }
    b.change(DATA, PageChange::Arrive);

    let space = b.space;
    arm(1, move || space.change(DATA, PageChange::Leave));
    let result = b
        .proxy
        .call(syscall::READDIR, [raw(directory), 0, DATA, 1, 0]);
    b.is(
        "also when its page left during the device work",
        (result, Err(AxiomError::InvalidArgument)),
    );
    b.change(DATA, PageChange::Arrive);

    // Past the last entry there is nothing to copy, but still a last round.
    let end = [raw(directory), 1000, DATA, 256, 0];
    let result = b.proxy.call(syscall::READDIR, end);
    b.is("the end of a directory is 0", (result, Ok(0)));
    arm(1, b.closer(directory));
    let result = b.proxy.call(syscall::READDIR, end);
    b.is(
        "but not through a handle closed during the device work",
        (result, Err(AxiomError::InvalidHandle)),
    );
}

fn console_calls(b: &mut Bench, console: Handle) {
    let write = (
        syscall::WRITE,
        [raw(console), DATA, LINE.len() as u64, 0, 0],
    );
    b.proxy.write(DATA, LINE);
    b.refused("a console write can be refused", (DATA, write));
    b.change(DATA, PageChange::Leave);
    b.post("a console write waits", write);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then prints", Ok(LINE.len() as u64));

    let read = (syscall::READ, [raw(console), DATA, 16, 0, 0]);
    console::inject_input(b"hi\n");
    b.refused("a console read can be refused", (DATA, read));
    b.is("and leaves the input", (console::input_available(), true));
    b.change(DATA, PageChange::Leave);
    b.post("a console read waits", read);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then takes the line", Ok(3));
    b.is("which is whole", (b.data(DATA, 3), b"hi\n".to_vec()));
}

fn random(b: &mut Bench) {
    let call = (syscall::RANDOM, [DATA_2, 32, 0, 0, 0]);
    b.replace(DATA_2);
    b.refused("random can be refused", (DATA_2, call));
    b.is(
        "and writes nothing",
        (b.data(DATA_2, 32), alloc::vec![0; 32]),
    );
    b.change(DATA_2, PageChange::Leave);
    b.post("random waits", call);
    b.change(DATA_2, PageChange::Arrive);
    b.finish("and then fills the buffer", Ok(32));
    let is_filled = b.data(DATA_2, 32) != alloc::vec![0; 32];
    b.is("with random bytes", (is_filled, true));
}

/// File calls work on kernel memory while the device works, and check again
/// at the end.
fn files(b: &mut Bench, root: Handle) {
    let space = b.space;
    let content = pattern(100, 3);
    let file = b
        .proxy
        .open(root, "copied", READ | WRITE | CREATE | dup())
        .expect("create");

    b.proxy.write(DATA, &content);
    b.change(DATA, PageChange::Leave);
    b.post(
        "a file write waits for its input",
        (syscall::WRITE, [raw(file), DATA, 100, 0, 0]),
    );
    b.change(DATA, PageChange::Arrive);
    b.finish("and writes it once", Ok(100));
    b.offset_is("the offset moved once", (file, 100));
    b.proxy.seek(file, 0, SEEK_SET).expect("seek");

    let read = (syscall::READ, [raw(file), DATA, 40, 0, 0]);
    b.change(DATA, PageChange::Leave);
    b.post("a file read waits for its output", read);
    SEEN.store(usize::MAX, Ordering::Relaxed);
    arm(1, || {
        SEEN.store(usize::from(arch::interrupts_enabled()), Ordering::Relaxed);
    });
    b.change(DATA, PageChange::Arrive);
    b.finish("and then reads", Ok(40));
    b.is(
        "with interrupts on after the wait",
        (SEEN.load(Ordering::Relaxed), 1),
    );
    b.proxy.seek(file, 0, SEEK_SET).expect("seek");

    b.refused("a file read can be refused", (DATA, read));
    b.offset_is("and keeps the offset", (file, 0));
    b.replace(DATA);
    arm(1, move || space.change(DATA, PageChange::Leave));
    b.post(
        "a page that leaves during the device work is waited for",
        read,
    );
    b.change(DATA, PageChange::Arrive);
    b.finish("and the read starts again", Ok(40));
    b.is(
        "with the right bytes",
        (b.data(DATA, 40), content[..40].to_vec()),
    );
    b.offset_is("and one move of the offset", (file, 40));

    arm(1, move || space.unmap(DATA));
    let result = b.proxy.call(read.0, read.1);
    b.map(DATA, b"");
    b.is(
        "an unmap during the device work is InvalidArgument",
        (result, Err(AxiomError::InvalidArgument)),
    );
    b.offset_is("and the offset stays", (file, 40));

    // The handle goes away during the device work: a read fails, and a write
    // that is done reports its count.
    let copy = b.proxy.duplicate(file, Rights::READ | Rights::WRITE);
    let copy = copy.expect("duplicate");
    arm(1, b.closer(copy));
    let result = b.proxy.call(syscall::READ, [raw(copy), DATA, 40, 0, 0]);
    b.is(
        "a read whose handle was closed is InvalidHandle",
        (result, Err(AxiomError::InvalidHandle)),
    );
    let copy = b.proxy.duplicate(file, Rights::READ | Rights::WRITE);
    let copy = copy.expect("duplicate");
    arm(1, b.closer(copy));
    let result = b.proxy.write_file(copy, DATA, b"done");
    b.is("a write that is done returns its count", (result, Ok(4)));
    b.offset_is("and moves the shared offset", (file, 44));
    let alone = b.proxy.open(root, "copied", READ | WRITE).expect("open");
    arm(1, b.closer(alone));
    let result = b.proxy.write_file(alone, DATA, b"last");
    b.is("also when its last handle was closed", (result, Ok(4)));
    b.proxy.seek(file, 0, SEEK_SET).expect("seek");
    let mut changed = content.clone();
    changed[..4].copy_from_slice(b"last");
    changed[40..44].copy_from_slice(b"done");
    let bytes = b.proxy.read_file(file, DATA, 100);
    b.is("both writes are in the file", (bytes, Ok(changed)));

    let stat = (syscall::STAT, [raw(file), DATA, 0, 0, 0]);
    arm(1, move || space.change(DATA, PageChange::Leave));
    b.post("stat waits for a page that left", stat);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then answers", Ok(0));
    let record = b.data(DATA, Stat::SIZE).try_into().expect("a stat record");
    let size = Stat::decode(&record).map(|stat| stat.size);
    b.is("with the size", (size, Some(100)));

    let readdir = (syscall::READDIR, [raw(root), 0, DATA, 256, 0]);
    let whole = b.proxy.call(readdir.0, readdir.1);
    b.change(DATA, PageChange::Leave);
    b.post("readdir waits", readdir);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then returns the entry", whole);
    arm(1, move || space.unmap(DATA));
    let result = b.proxy.call(readdir.0, readdir.1);
    b.map(DATA, b"");
    b.is(
        "an unmap during readdir is InvalidArgument",
        (result, Err(AxiomError::InvalidArgument)),
    );

    b.proxy.close(file).expect("close");
    b.proxy.unlink(root, "copied").expect("unlink");
}

/// Path arguments, and what a refused call must not have created.
fn paths(b: &mut Bench, root: Handle) {
    let (pointer, length) = b.proxy.path(PATH_A, b"made");
    let open = (
        syscall::OPEN,
        [raw(root), pointer, length, READ | CREATE, 0],
    );
    b.refused("open can be refused", (PATHS, open));
    let made = b.proxy.open(root, "made", READ).map(|_| ());
    b.is("and creates nothing", (made, Err(AxiomError::NotFound)));
    b.change(PATHS, PageChange::Leave);
    b.post("open waits for its path", open);
    b.change(PATHS, PageChange::Arrive);
    let file = b.proxy.finish().expect("open");
    b.proxy
        .call(syscall::CLOSE, [file, 0, 0, 0, 0])
        .expect("close");

    // Both paths of a rename, in two pages.
    b.proxy.path(PATH_A, b"made");
    b.proxy.path(DATA, b"moved");
    b.change(PATHS, PageChange::Leave);
    b.change(DATA, PageChange::Leave);
    b.post(
        "rename waits for its paths",
        (syscall::RENAME, [raw(root), PATH_A, 4, DATA, 5]),
    );
    let again = b.waits_again_after(|b| b.change(PATHS, PageChange::Arrive));
    b.is("for both of them", (again, true));
    b.change(DATA, PageChange::Arrive);
    b.finish("and then renames", Ok(0));

    b.proxy.path(PATH_A, b"moved");
    b.change(PATHS, PageChange::Leave);
    b.post(
        "unlink waits for its path",
        (syscall::UNLINK, [raw(root), PATH_A, 5, 0, 0]),
    );
    b.change(PATHS, PageChange::Arrive);
    b.finish("and then removes the file", Ok(0));

    b.proxy.path(PATH_A, b"dir");
    for (waits, done, number) in [
        ("mkdir waits for its path", "and creates", syscall::MKDIR),
        ("rmdir waits for its path", "and removes", syscall::RMDIR),
    ] {
        b.change(PATHS, PageChange::Leave);
        b.post(waits, (number, [raw(root), PATH_A, 3, 0, 0]));
        b.change(PATHS, PageChange::Arrive);
        b.finish(done, Ok(0));
    }
}

/// `spawn` and `wait`.
fn programs(b: &mut Bench, handles: Handles) {
    let hello = b.proxy.open(handles.root, "bin/hello", READ).expect("open");
    let running = counts();
    let spawn = (syscall::SPAWN, [raw(hello), PATH_B, 1, DATA, 4]);
    b.write_grants(PATH_B, &[(handles.console, Rights::WRITE)]);
    b.proxy.write(DATA, b"args");

    b.refused("spawn can be refused", (DATA, spawn));
    b.is("and starts nothing", (counts(), running.clone()));

    // A grant the caller cannot give ends the call before it waits.
    b.change(DATA, PageChange::Leave);
    let console = objects::boot_handles().expect("boot handles").console;
    let local = process::grant_in(
        b.proxy.process(),
        Access::new(ObjectKind::Console, Rights::WRITE | Rights::DUPLICATE),
        console,
    )
    .expect("console without transfer authority");
    b.write_grants(PATH_B, &[(local, Rights::WRITE)]);
    b.proxy.post(spawn.0, spawn.1);
    let deadline = clock::ticks() + PATIENCE;
    while !b.proxy.is_done() {
        assert!(
            !is_waiting(b.proxy.slot()) && clock::ticks() < deadline,
            "spawn waited with a non-transferable grant"
        );
        scheduler::kernel_yield();
    }
    b.finish(
        "spawn refuses a grant without TRANSFER before waiting for absent arguments",
        Err(AxiomError::AccessDenied),
    );
    b.proxy.close(local).expect("close the local grant");

    b.write_grants(PATH_B, &[(hello, Rights::READ)]);
    let result = b.proxy.call(spawn.0, spawn.1);
    b.is(
        "spawn does not wait with a grant that lacks DUPLICATE",
        (result, Err(AxiomError::AccessDenied)),
    );
    let copy = Rights::WRITE | Rights::DUPLICATE;
    let copy = b.proxy.duplicate(handles.console, copy).expect("duplicate");
    b.write_grants(PATH_B, &[(copy, Rights::WRITE)]);
    b.post("spawn waits with a good grant", spawn);
    b.closer(copy)();
    b.finish("until the grant is closed", Err(AxiomError::InvalidHandle));
    b.change(DATA, PageChange::Arrive);
    b.write_grants(PATH_B, &[(handles.console, Rights::WRITE)]);
    b.is("and still starts nothing", (counts(), running.clone()));

    b.change(DATA, PageChange::Leave);
    b.post("spawn waits for its arguments", spawn);
    b.proxy.write(PATH_B, &[0xff; Grant::SIZE]);
    b.change(DATA, PageChange::Arrive);
    let child = b
        .proxy
        .finish()
        .map(|raw| Handle::from_raw(u32::try_from(raw).expect("32-bit handle")));
    b.is(
        "a record changed during the wait does not count",
        (child.map(|_| ()), Ok(())),
    );
    let child = child.expect("a child");

    let wait = (syscall::WAIT, [raw(child), DATA, 0, 0, 0]);
    yield_until(|| process::unreported_ends() > 0);
    let ended = process::unreported_ends();
    b.refused("wait can be refused", (DATA, wait));
    b.is(
        "and does not reap the child",
        ((ended, process::unreported_ends()), (1, 1)),
    );
    b.change(DATA, PageChange::Leave);
    b.post("wait waits for its output", wait);
    b.change(DATA, PageChange::Arrive);
    b.finish("and still has the status", Ok(0));
    let record = b.data(DATA, ExitStatus::SIZE).try_into();
    let status = ExitStatus::decode(&record.expect("a status record"));
    b.is("of the child", (status, Some(ExitStatus::Exited(42))));
    b.proxy.close(child).expect("close");

    // The file handle goes away while the program is read.
    b.write_grants(PATH_B, &[(handles.console, Rights::WRITE)]);
    arm(2, b.closer(hello));
    let result = b.proxy.call(spawn.0, spawn.1);
    b.is(
        "a program file closed during the read is InvalidHandle",
        (result, Err(AxiomError::InvalidHandle)),
    );
}

const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

/// A frame to `netpeer` that carries `payload`.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = alloc::vec![0x02, 0, 0, 0, 0, 0x01];
    out.extend(MAC);
    out.extend([0x88, 0xb5]);
    out.extend(payload);
    out
}

/// The network device, whose peer echoes a frame that starts with `E`.
fn network(b: &mut Bench, device: Handle) {
    let info = (syscall::NET_INFO, [raw(device), DATA, 0, 0, 0]);
    b.change(DATA, PageChange::Leave);
    b.post("net_info waits", info);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then answers", Ok(0));
    b.is("with the address", (b.data(DATA, 6), MAC.to_vec()));

    let sent = frame(b"E-user-copy");
    let length = sent.len() as u64;
    b.proxy.write(DATA, &sent);
    let send = (syscall::NET_SEND, [raw(device), DATA, length, 0, 0]);
    b.refused("net_send can be refused", (DATA, send));
    b.change(DATA, PageChange::Leave);
    b.post("net_send waits", send);
    b.change(DATA, PageChange::Arrive);
    b.finish("and then sends", Ok(0));

    b.proxy.write(PATH_A, &device.to_raw().to_le_bytes());
    let ready = b.proxy.call(syscall::WAIT_ANY, [PATH_A, 1, 300, 0, 0]);
    b.is("the echo arrives", (ready, Ok(0)));
    let receive = (syscall::NET_RECEIVE, [raw(device), DATA, 1514, 0, 0]);
    b.refused("net_receive can be refused", (DATA, receive));
    let received = b.proxy.call(receive.0, receive.1);
    b.is("and leaves the frame", (received, Ok(length)));
    b.is("whole", (b.data(DATA + 14, 11), b"e-user-copy".to_vec()));
    let received = b.proxy.call(receive.0, receive.1);
    b.is("which came once", (received, Ok(0)));

    // Tell the peer it is done.
    let quit = frame(b"Q");
    b.proxy.write(DATA, &quit);
    b.proxy
        .call(send.0, [raw(device), DATA, quit.len() as u64, 0, 0])
        .expect("quit");
}

/// A process destroyed while a file call waits for its output, after the
/// device work. Its open files and directories are its own.
fn killed_after_device_work(b: &mut Bench) {
    let root = objects::boot_handles().expect("boot handles").root;
    let file = |doomed: &mut Proxy, root| doomed.open(root, "bin/hello", READ);
    let directory = |doomed: &mut Proxy, root| doomed.open(root, "", READ);
    let cases: [(&str, OpenOwn, Call); 3] = [
        ("read", file, (syscall::READ, [0, DATA, 40, 0, 0])),
        ("stat", file, (syscall::STAT, [0, DATA, 0, 0, 0])),
        (
            "readdir",
            directory,
            (syscall::READDIR, [0, 0, DATA, 256, 0]),
        ),
    ];

    for (name, open, (number, mut args)) in cases {
        let before = counts();
        let (mut doomed, handles) = Proxy::new(&[(root, Rights::READ)]);
        args[0] = raw(open(&mut doomed, handles[0]).expect("open"));
        let space = doomed.space();
        arm(1, move || space.change(DATA, PageChange::Leave));
        doomed.post(number, args);
        yield_until(|| is_waiting(doomed.slot()));

        let waits = page_waits();
        drop(doomed);
        b.is(
            &alloc::format!("a killed {name} that waits keeps no reference"),
            ((waits, counts()), (1, before)),
        );
    }
}

/// Opens something that only the process holds.
type OpenOwn = fn(&mut Proxy, Handle) -> Result<Handle, AxiomError>;

/// A process destroyed while its thread waits for a page.
fn killed(b: &mut Bench) {
    let before = counts();
    let (mut doomed, _) = Proxy::new(&[]);
    doomed.space().change(DATA, PageChange::Leave);
    doomed.post(syscall::WAIT_ANY, [DATA, 1, FOREVER, 0, 0]);
    yield_until(|| is_waiting(doomed.slot()));
    b.is("a second process waits for its page", (page_waits(), 1));
    drop(doomed);
    b.is("killing it removes the registration", (page_waits(), 0));
    b.is("and frees its absent page", (counts(), before));
}
