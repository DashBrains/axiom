//! `test-threads-negative`: what the calls for threads refuse (ADR 0059).
//!
//! - **Versions:** a 1.0 program finds none of the calls.
//! - **Rows:** each failure of each call, and pairs of failures in which the
//!   first row of the table wins.
//! - **Limits:** 16 threads in a process, 32 in the system, the objects, and the
//!   handles of the process, one at a time.
//! - **Authority:** no message and no grant carries a handle to a thread.
//!
//! A refused call has no effect: a thread that was not started can still be
//! started, and the counts are as before.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{FOREVER, HandleTransfer, TransferOperation};
use abi::thread::ThreadExit;
use abi::{AxiomError, Handle, Rights, syscall, user, version};
use alloc::format;
use alloc::vec::Vec;

use crate::arch::paging::PageChange;
use crate::arch::testing::programs::Program;
use crate::arch::user::{THREAD_SET_POINTER, ThreadStart};
use crate::memory;
use crate::objects::{self, PROCESS_THREADS};
use crate::process::usermode::{
    CODE_BASE, KERNEL_STACK_SLOTS, TakenStacks, TestStackPool, kernel_stacks_in_use,
};
use crate::tests::Counts;
use crate::tests::checks::Checks;
use crate::tests::hooks::{Fillers, is_waiting, registrations, resources, turns_until, warm_up};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw, start_of};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const INVALID: AxiomError = AxiomError::InvalidArgument;
const STALE: AxiomError = AxiomError::InvalidHandle;
const KIND: AxiomError = AxiomError::WrongKind;
const DENIED: AxiomError = AxiomError::AccessDenied;
const FULL: AxiomError = AxiomError::OutOfMemory;
const REFUSED: AxiomError = AxiomError::PageUnavailable;
const _: () = assert!(PROCESS_THREADS == 256 && KERNEL_STACK_SLOTS == 32);

/// A page that nothing is mapped at.
const HOLE: u64 = user::WINDOW_START;
/// The page of a record or of an output, alone.
const RECORD: u64 = DATA + user::PAGE_SIZE;
/// A program can read this page and not write it.
const READ_ONLY: u64 = CODE_BASE;

pub(super) fn run() {
    let mut c = Checks::new("threads-negative");
    warm_up();
    let baseline = without_heap_frames();

    for (name, group) in [
        ("version 1.0 leaves nothing", versions as fn(&mut Checks)),
        ("nor do the calls for the caller", own_thread),
        ("nor does thread_create", create),
        ("nor does thread_start", start),
        ("nor does thread_wait", wait),
        ("nor do handles that cannot be sent", authority),
    ] {
        group(&mut c);
        c.check(name).equals(
            (without_heap_frames(), registrations()),
            (baseline.clone(), 0),
        );
    }
    c.finish();
}

/// The resources without the frames of the heap, which keeps what it grew by.
/// The bytes in use in the heap still count.
fn without_heap_frames() -> (Counts, usize) {
    let (mut counts, heap) = resources();
    let stats = memory::stats().expect("memory stats");
    counts.frames_in_use -= stats.heap_size as u64 / user::PAGE_SIZE;
    (counts, heap)
}

fn current() -> Proxy {
    Proxy::for_version(version::CURRENT, &[]).0
}

fn handle(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("a 32-bit handle"))
}

fn versions(c: &mut Checks) {
    let (mut p, _) = Proxy::new(&[]);
    let before = kernel_stacks_in_use();
    let calls = [
        syscall::THREAD_SELF,
        syscall::THREAD_CREATE,
        syscall::THREAD_START,
        syscall::THREAD_EXIT,
        syscall::THREAD_WAIT,
        THREAD_SET_POINTER,
    ];
    let refused = calls.map(|number| p.call(number, [0; 5]));
    c.check("a 1.0 program finds none of the six calls")
        .equals(refused, [Err(INVALID); 6]);
    c.check("and none has an effect")
        .equals(kernel_stacks_in_use(), before);
}

/// Copies `source` until the handle table of the program is full.
fn fill_handles(p: &mut Proxy, source: Handle) -> Vec<Handle> {
    crate::process::refuse_handle_growth(p.process(), true);
    core::iter::from_fn(|| p.duplicate(source, READ).ok()).collect()
}

fn own_thread(c: &mut Checks) {
    let mut p = current();
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let copies = fill_handles(&mut p, own);
    c.check("thread_self without a free handle")
        .equals(p.call(syscall::THREAD_SELF, [0; 5]), Err(FULL));
    for copy in copies {
        p.close(copy).expect("close");
    }

    for (name, value, expected) in [
        ("the end of the range", user::WINDOW_END, Err(INVALID)),
        (
            "an address of the kernel",
            0xffff_8000_0000_0000,
            Err(INVALID),
        ),
        ("no canonical address", 1 << 47, Err(INVALID)),
        ("the highest number", u64::MAX, Err(INVALID)),
        ("the last address of the range", user::WINDOW_END - 1, Ok(0)),
        ("an address below the range", 1, Ok(0)),
        ("no address", 0, Ok(0)),
    ] {
        c.check(&format!("thread_set_pointer with {name}"))
            .equals(p.call(THREAD_SET_POINTER, [value, 0, 0, 0, 0]), expected);
    }
}

fn create(c: &mut Checks) {
    let mut p = current();
    let mut call = |args| p.call(syscall::THREAD_CREATE, args);
    let bad = [[1, 0, 0, 0, 0], [0, 1, 0, 0, 0], [0, 1 << 32, 0, 0, 0]];
    c.check("thread_create with a process, or a flag")
        .equals(bad.map(&mut call), [Err(STALE), Err(INVALID), Err(INVALID)]);

    // With the first thread, 255 created ones are all that a process can have.
    let before = kernel_stacks_in_use();
    let stacks = TestStackPool::new(PROCESS_THREADS);
    let mut created: Vec<_> = (1..PROCESS_THREADS)
        .map(|_| p.create_thread().expect("thread_create"))
        .collect();
    let full = (p.create_thread(), p.call(syscall::THREAD_SELF, [0; 5]));
    c.check("a process has at most 256 threads, also with a free handle")
        .equals((full.0, full.1.is_ok()), (Err(FULL), true));
    p.close(handle(full.1.expect("thread_self")))
        .expect("close");
    let mut call = |args| p.call(syscall::THREAD_CREATE, args);
    c.check("a flag is looked at before the limits")
        .equals(bad.map(&mut call), [Err(STALE), Err(INVALID), Err(INVALID)]);

    // Replace one created thread with a live thread at the 256-thread cap.
    p.close(created.pop().expect("a created thread"))
        .expect("close");
    let mut live = p.sibling();
    let refused = p.create_thread();
    // A stopped thread that a handle names is no longer one of the 256.
    live.post(syscall::THREAD_EXIT, [0; 5]);
    let args = [raw(live.thread), FOREVER, DATA, 0, 0];
    p.call(syscall::THREAD_WAIT, args).expect("thread_wait");
    let again = p.create_thread();
    c.check("live threads count, and one that has stopped does not")
        .equals((refused, again.is_ok()), (Err(FULL), true));
    p.close(again.expect("thread_create")).expect("close");
    for thread in created {
        p.close(thread).expect("close");
    }
    drop((live, p, stacks));
    c.check("their slots are free with the process")
        .equals(kernel_stacks_in_use(), before - 1);

    let mut p = current();
    let taken = TakenStacks::all_but(1);
    let last = p.create_thread();
    let all = kernel_stacks_in_use() as usize;
    let refused = p.create_thread();
    c.check("32 threads exist in the system at once").equals(
        (last.is_ok(), all, refused),
        (true, KERNEL_STACK_SLOTS, Err(FULL)),
    );
    let mut call = |args| p.call(syscall::THREAD_CREATE, args);
    c.check("and a flag comes first there too")
        .equals(bad.map(&mut call), [Err(STALE), Err(INVALID), Err(INVALID)]);
    p.close(last.expect("thread_create")).expect("close");
    drop(taken);

    let before = kernel_stacks_in_use();
    let fillers = Fillers::new();
    let refused = p.create_thread();
    c.check("thread_create without a free object keeps no slot")
        .equals((refused, kernel_stacks_in_use()), (Err(FULL), before));
    drop(fillers);

    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    fill_handles(&mut p, own);
    let objects = objects::stats().live_objects;
    let refused = p.create_thread();
    c.check("without a free handle it keeps no slot and no object")
        .equals(
            (
                refused,
                kernel_stacks_in_use(),
                objects::stats().live_objects,
            ),
            (Err(FULL), before, objects),
        );
}

/// The handles that both calls about another thread refuse.
struct Targets {
    stale: Handle,
    /// An address space.
    other: Handle,
    /// A created thread, with every right.
    created: Handle,
    /// One that sleeps.
    live: Handle,
    /// One that has left.
    stopped: Handle,
}

impl Targets {
    fn new(p: &mut Proxy) -> Self {
        let stale = p.create_thread().expect("thread_create");
        p.close(stale).expect("close");
        let other = p.call(syscall::ADDRESS_SPACE_SELF, [0; 5]);
        let mut leaving = p.sibling();
        leaving.post(syscall::THREAD_EXIT, [3, 0, 0, 0, 0]);
        let args = [raw(leaving.thread), FOREVER, DATA, 0, 0];
        p.call(syscall::THREAD_WAIT, args).expect("thread_wait");
        let mut live = p.sibling();
        live.post(syscall::SLEEP, [1 << 20, 0, 0, 0, 0]);
        Self {
            stale,
            other: handle(other.expect("address_space_self")),
            created: p.create_thread().expect("thread_create"),
            live: live.thread,
            stopped: leaving.thread,
        }
    }
}

/// A call whose page at [`RECORD`] cannot be supplied. `beside` runs while it
/// waits.
fn without_page(
    p: &mut Proxy,
    (number, args): (u64, [u64; 5]),
    beside: impl FnOnce(&Proxy),
) -> Result<u64, AxiomError> {
    let space = p.space();
    space.change(RECORD, PageChange::Leave);
    p.post(number, args);
    let slot = p.slot();
    assert!(turns_until(|| is_waiting(slot) || p.is_done()), "it waits");
    beside(p);
    space.refuse();
    let result = p.finish();
    space.change(RECORD, PageChange::Arrive);
    result
}

fn start(c: &mut Checks) {
    let mut p = current();
    let targets = Targets::new(&mut p);
    let weak = p
        .duplicate(targets.created, READ | WRITE)
        .expect("duplicate");
    let good = start_of(Program::Probe, [syscall::THREAD_EXIT, 5]);
    p.write(RECORD, &good.encode());
    let mut call =
        |thread: Handle, record| p.call(syscall::THREAD_START, [raw(thread), record, 0, 0, 0]);

    c.check("thread_start with a stale handle, another kind, or no ADMIN")
        .equals(
            [targets.stale, targets.other, weak].map(|thread| call(thread, RECORD)),
            [Err(STALE), Err(KIND), Err(DENIED)],
        );
    c.check("each of them comes before a bad record").equals(
        [targets.stale, targets.other, weak].map(|thread| call(thread, u64::MAX)),
        [Err(STALE), Err(KIND), Err(DENIED)],
    );
    let bad = [0, HOLE, user::WINDOW_END, u64::MAX - 7];
    c.check("a record outside the range or not mapped")
        .equals(bad.map(|at| call(targets.created, at)), [Err(INVALID); 4]);
    c.check("that comes before a thread that is live or has stopped")
        .equals(
            [targets.live, targets.stopped].map(|thread| call(thread, HOLE)),
            [Err(INVALID); 2],
        );
    c.check("a thread that has stopped")
        .equals(call(targets.stopped, RECORD), Err(AxiomError::NotFound));
    c.check("a thread that is live")
        .equals(call(targets.live, RECORD), Err(AxiomError::AlreadyExists));

    let bad = |edit: fn(&mut ThreadStart)| {
        let mut start = good;
        edit(&mut start);
        start
    };
    for (name, start) in [
        (
            "an entry below the range",
            bad(|start| start.entry = user::WINDOW_START - 1),
        ),
        (
            "an entry at the end",
            bad(|start| start.entry = user::WINDOW_END),
        ),
        ("a stack that is not aligned", bad(|start| start.stack += 8)),
        (
            "a stack at the lowest address",
            bad(|start| start.stack = user::WINDOW_START),
        ),
        (
            "a stack above the end",
            bad(|start| start.stack = user::WINDOW_END + 16),
        ),
        (
            "a bad thread pointer",
            bad(|start| start.thread_pointer = user::WINDOW_END),
        ),
        ("a flag", bad(|start| start.flags = 1)),
        ("a reserved field", bad(|start| start.reserved = 1)),
    ] {
        p.write(RECORD, &start.encode());
        let results = [targets.created, targets.stopped, targets.live]
            .map(|thread| p.call(syscall::THREAD_START, [raw(thread), RECORD, 0, 0, 0]));
        c.check(&format!("{name}, whatever the state of the thread"))
            .equals(results, [Err(INVALID); 3]);
    }

    p.write(RECORD, &good.encode());
    let on = |thread: Handle| (syscall::THREAD_START, [raw(thread), RECORD, 0, 0, 0]);
    let results = [targets.created, targets.stopped, targets.live]
        .map(|thread| without_page(&mut p, on(thread), |_| ()));
    c.check("a page that cannot be supplied, whatever the state of the thread")
        .equals(results, [Err(REFUSED); 3]);
    let mut sibling = p.sibling();
    let copy = p
        .duplicate(targets.created, Rights::ADMIN)
        .expect("duplicate");
    let result = without_page(&mut p, on(copy), |_| {
        let closed = sibling.call(syscall::CLOSE, [raw(copy), 0, 0, 0, 0]);
        closed.expect("close");
    });
    c.check("a handle that closes during that wait comes first")
        .equals(result, Err(STALE));

    // Nothing above has started it.
    let first = p.call(syscall::THREAD_START, on(targets.created).1);
    let args = [raw(targets.created), FOREVER, DATA, 0, 0];
    let waited = p.call(syscall::THREAD_WAIT, args);
    let mut record = [0; ThreadExit::SIZE];
    p.read(DATA, &mut record);
    c.check("the thread that no call has started still starts")
        .equals(
            (first, waited, ThreadExit::decode(&record)),
            (Ok(0), Ok(0), Some(ThreadExit::Exited(5))),
        );
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let again = p.call(syscall::THREAD_START, on(own).1);
    c.check("a thread cannot start itself again")
        .equals(again, Err(AxiomError::AlreadyExists));
}

fn wait(c: &mut Checks) {
    let mut p = current();
    let targets = Targets::new(&mut p);
    let weak = p
        .duplicate(targets.stopped, WRITE | Rights::ADMIN)
        .expect("duplicate");
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let mut call = |thread: Handle, deadline, output| {
        p.call(syscall::THREAD_WAIT, [raw(thread), deadline, output, 0, 0])
    };

    c.check("thread_wait with a stale handle, another kind, or no READ")
        .equals(
            [targets.stale, targets.other, weak].map(|thread| call(thread, FOREVER, RECORD)),
            [Err(STALE), Err(KIND), Err(DENIED)],
        );
    c.check("each of them comes before a bad output").equals(
        [targets.stale, targets.other, weak].map(|thread| call(thread, FOREVER, HOLE)),
        [Err(STALE), Err(KIND), Err(DENIED)],
    );
    let bad = [0, HOLE, READ_ONLY, user::WINDOW_END, u64::MAX - 7];
    c.check("an output outside the range, not mapped, or not writable")
        .equals(
            bad.map(|at| call(targets.stopped, FOREVER, at)),
            [Err(INVALID); 5],
        );
    c.check("that comes before the deadline")
        .equals(bad.map(|at| call(targets.live, 0, at)), [Err(INVALID); 5]);
    c.check("a thread that waits for itself, before its deadline too")
        .equals(
            [0, FOREVER].map(|deadline| call(own, deadline, RECORD)),
            [Err(INVALID); 2],
        );
    c.check("a live and a created thread at the deadline")
        .equals(
            [targets.live, targets.created].map(|thread| call(thread, 0, RECORD)),
            [Err(AxiomError::TimedOut); 2],
        );

    let on =
        |thread: Handle, deadline| (syscall::THREAD_WAIT, [raw(thread), deadline, RECORD, 0, 0]);
    let refused = without_page(&mut p, on(targets.stopped, FOREVER), |_| ());
    c.check("an output that cannot be supplied")
        .equals(refused, Err(REFUSED));
    // Neither of these gets to the page.
    let results = [
        (own, FOREVER, INVALID),
        (targets.live, 0, AxiomError::TimedOut),
    ]
    .map(|(thread, deadline, expected)| {
        without_page(&mut p, on(thread, deadline), |_| ()) == Err(expected)
    });
    c.check("a wait that has nothing to report does not need it")
        .equals(results, [true; 2]);
    let mut sibling = p.sibling();
    let copy = p.duplicate(targets.stopped, READ).expect("duplicate");
    let result = without_page(&mut p, on(copy, FOREVER), |_| {
        let closed = sibling.call(syscall::CLOSE, [raw(copy), 0, 0, 0, 0]);
        closed.expect("close");
    });
    c.check("a handle that closes during that wait comes first")
        .equals(result, Err(STALE));
    let space = p.space();
    space.change(RECORD, PageChange::Leave);
    let (number, args) = on(targets.stopped, FOREVER);
    p.post(number, args);
    let slot = p.slot();
    assert!(turns_until(|| is_waiting(slot)), "it waits");
    space.unmap(RECORD);
    space.refuse();
    let result = p.finish();
    c.check("so does an output that is unmapped")
        .equals(result, Err(INVALID));
}

fn authority(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let copy = Rights::DUPLICATE | Rights::TRANSFER;
    let (mut p, grants) = Proxy::for_version(version::CURRENT, &[(boot.root, READ | copy)]);
    let root = *grants.first().expect("one handle");
    let file = p
        .open(root, "bin/hello", u64::from(READ.bits()))
        .expect("open");
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let created = p.create_thread().expect("thread_create");
    let limits = [64, 1, PATH_B, 0, 0];
    p.call(syscall::CHANNEL_CREATE, limits)
        .expect("channel_create");
    let mut ends = [0; 8];
    p.read(PATH_B, &mut ends);
    let writer = handle(u64::from_le_bytes(ends));
    let (old, _) = p.channel().expect("channel");

    for thread in [own, created] {
        let more = p.duplicate(thread, READ | Rights::TRANSFER);
        c.check("no copy of a thread handle can be sent")
            .equals(more, Err(DENIED));
        let by_new = [TransferOperation::Copy, TransferOperation::Move].map(|operation| {
            let record = HandleTransfer::new(thread, operation, READ).encode();
            p.write(PATH_A, &record);
            p.call(syscall::CHANNEL_SEND, [raw(writer), DATA, 1, PATH_A, 1])
        });
        c.check("channel_send refuses it")
            .equals(by_new, [Err(DENIED); 2]);
        c.check("so does send")
            .equals(p.send(old, b"x", &[(thread, READ)]), Err(DENIED));
        c.check("and so does spawn")
            .equals(p.spawn(file, &[(thread, READ)], b""), Err(DENIED));
    }
}
