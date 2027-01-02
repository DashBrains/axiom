//! `test-smp-holds`: what another CPU can do between two holds of one call (ADR 0062).
//! Test hooks set the order of the actions.
//!
//! - **Marks and ends:** a thread is marked, or its process ends, directly before a hold
//!   that adds something. The hold adds nothing, and the call undoes what it has done.
//! - **Queued endpoints:** a thread stops between the hold that takes a queue and the
//!   release of what was in it. Meanwhile no endpoint gets into the queue of one of these
//!   endpoints, so the list of the release stays below its bound.
//! - **Console:** the bytes of a `write` are printed with no lock held, and each byte of
//!   the input has one reader.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use abi::channel::{CallRequest, FOREVER, MESSAGE_HANDLES, QUEUE_MESSAGES};
use abi::fs::CREATE;
use abi::{AxiomError, Handle, syscall, user};
use alloc::boxed::Box;
use object_arena::ObjectId;

use super::msg::{ALL, COPY, INFO, READ, WRITE, copying, current, moving, pair, send};
use crate::arch::testing::programs::Program;
use crate::arch::user::UserEntry;
use crate::console;
use crate::console::shell::ShellTask;
use crate::filesystem;
use crate::ipc::calls;
use crate::objects::{self, ThreadLife, with_objects};
use crate::process::{self, UserReturn};
use crate::scheduler::clock;
use crate::scheduler::task::Executor;
use crate::scheduler::{self, Block, ThreadEnd, ThreadState};
use crate::synchronization::{Lock, LockName};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    PATIENCE_TICKS, exit_beside, has_stopped, registrations, resources, settles, turns_until,
    waits_in, warm_up,
};
use crate::tests::proxy::{DATA, PATH_B, Proxy, Sibling, raw, start_of};
use crate::tests::{Counts, counts};

/// Where a hook is. [`Point::Bytes`] and [`Point::Reply`] hold `OBJECTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// Before a hold of a call that has no rounds, or of the creation of a process.
    Hold,
    /// The references of a queue or of a reply are detached, and none is released.
    Release,
    /// The boot thread is about to take a ready reaper job.
    Reap,
    /// A reply is committed and the caller has not seen it.
    Reply,
    /// The bytes of a console `write` go out next. It is where they are printed, so the
    /// checker sees a print in a hold.
    Print,
    /// A console `read` has found input and has not taken it. `OBJECTS` is held.
    Bytes,
    /// The kernel's shell is about to take a byte.
    ShellByte,
}

/// What a check does when one thread is at a point.
struct Plan {
    point: Point,
    /// The scheduler slot of the thread.
    slot: usize,
    /// How often the thread passes the point before.
    skipped: usize,
    action: Box<dyn FnOnce() + Send>,
}

static PLAN: Lock<Option<Plan>> = Lock::new(LockName::Test, None);

/// The most references that waited in one release.
static HANDOFF_COUNT: AtomicUsize = AtomicUsize::new(0);
static MOST_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Called at each point.
pub(crate) fn at(point: Point) {
    let due = {
        let slot = scheduler::current_slot();
        let mut plan = PLAN.lock();
        plan.take_if(|plan| {
            if (plan.point, plan.slot) != (point, slot) {
                return false;
            }
            let is_due = plan.skipped == 0;
            plan.skipped = plan.skipped.saturating_sub(1);
            is_due
        })
    };
    // The lock is released, so the action can take any other one.
    if let Some(plan) = due {
        (plan.action)();
    }
}

/// Called with the number of references that wait in a release.
pub(crate) fn release_waits(count: usize) {
    MOST_WAITING.fetch_max(count, Ordering::Relaxed);
}

static FIRST_AFTER_CHILD: AtomicU32 = AtomicU32::new(0);
static RELEASED_CHILD: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn release_reference(id: ObjectId) {
    let target = FIRST_AFTER_CHILD.load(Ordering::Relaxed);
    if target != 0 {
        if target == id.to_raw() {
            assert_eq!(
                RELEASED_CHILD.load(Ordering::Relaxed),
                QUEUE_MESSAGES * MESSAGE_HANDLES
            );
            FIRST_AFTER_CHILD.store(0, Ordering::Relaxed);
        } else {
            RELEASED_CHILD.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn handed_off(count: usize) {
    HANDOFF_COUNT.store(count, Ordering::Relaxed);
}

/// Does `action` when the thread in `slot` is at `point`, after `skipped` times there.
fn plan((point, slot, skipped): (Point, usize, usize), action: impl FnOnce() + Send + 'static) {
    let plan = Plan {
        point,
        slot,
        skipped,
        action: Box::new(action),
    };
    let old = PLAN.lock().replace(plan);
    assert!(old.is_none(), "the action of the last check is left");
}

static IS_STOPPED: AtomicBool = AtomicBool::new(false);

/// Stops the thread in `slot` at the next release, until [`go_on`].
fn stop_before_release(slot: usize) {
    plan((Point::Release, slot, 0), || {
        IS_STOPPED.store(true, Ordering::Relaxed);
        while IS_STOPPED.load(Ordering::Relaxed) {
            scheduler::yield_now();
        }
    });
}

fn until_stopped() {
    let is_stopped = turns_until(|| IS_STOPPED.load(Ordering::Relaxed));
    assert!(is_stopped, "the thread releases nothing");
}

fn go_on() {
    IS_STOPPED.store(false, Ordering::Relaxed);
}

pub(super) fn run() {
    let mut c = Checks::new("smp-holds");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        (
            "marks and ends leave nothing",
            marks_and_ends as fn(&mut Checks),
        ),
        ("nor do the queued endpoints", queued_endpoints),
        ("nor does the console", console_bytes),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

fn id_of(p: &Proxy) -> ObjectId {
    process::object_id(p.process()).expect("its object")
}

/// The free slots in the handle table of the process `id`.
fn free_slots(id: ObjectId) -> usize {
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a live process");
        let process = process.as_process().expect("a process");
        process.lock_handles().handles.free_slots()
    })
}

fn is_gone(slot: usize) -> bool {
    scheduler::state(slot) == ThreadState::Free
}

fn marks_and_ends(c: &mut Checks) {
    marked_before_a_hold(c);
    created_after_the_end(c);
    started_after_the_end(c);
    spawned_after_the_end(c);
}

/// A call, and how many holds of it a thread passes before it is marked.
type MarkedCall = (&'static str, u64, [u64; 5], usize);

/// The process lives on, so what a marked thread adds would stay in its table. The reaper
/// has no turn between the call and the look.
fn marked_before_a_hold(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.root, READ | WRITE | COPY)]);
    let root = *grants.first().expect("one handle");
    let id = id_of(&p);
    let file = p
        .open(root, "bin/hello", READ.bits().into())
        .expect("open a program");
    // The path of the two `open` calls.
    p.write(PATH_B, b"bin/hello");
    p.write(PATH_B + 64, b"disk/new.txt");
    let changing = CREATE | u64::from(WRITE.bits());
    let read = u64::from(READ.bits());

    let calls: [MarkedCall; 10] = [
        (
            "duplicate",
            syscall::DUPLICATE,
            [raw(root), read, 0, 0, 0],
            0,
        ),
        ("channel", syscall::CHANNEL, [0; 5], 0),
        ("thread_self", syscall::THREAD_SELF, [0; 5], 0),
        ("thread_create", syscall::THREAD_CREATE, [0; 5], 0),
        ("address_space_self", syscall::ADDRESS_SPACE_SELF, [0; 5], 0),
        (
            "wait_set_create",
            syscall::WAIT_SET_CREATE,
            [1, 0, 0, 0, 0],
            0,
        ),
        (
            "memory_create",
            syscall::MEMORY_CREATE,
            [user::PAGE_SIZE, read, 0, 0, 0],
            1,
        ),
        ("open", syscall::OPEN, [raw(root), PATH_B, 9, read, 0], 1),
        (
            "open of a new file",
            syscall::OPEN,
            [raw(root), PATH_B + 64, 12, changing, 0],
            1,
        ),
        ("spawn", syscall::SPAWN, [raw(file), 0, 0, 0, 0], 1),
    ];
    for (name, number, args, skipped) in calls {
        let mut thread = p.sibling();
        let slot = thread.slot;
        let before = (counts(), free_slots(id));
        plan((Point::Hold, slot, skipped), move || {
            scheduler::mark(slot, ThreadEnd::Exited(0));
        });
        thread.post(number, args);
        assert!(turns_until(|| has_stopped(slot)), "{name} goes on");
        assert_eq!((counts(), free_slots(id)), before, "{name}");
        assert!(settles(|| is_gone(slot)), "{name}: the thread stays");
    }
    c.pass("a thread that is marked before a hold adds nothing in it");

    let report = filesystem::disk_check().expect("a disk").expect("a volume");
    let made = p.open(root, "disk/new.txt", read);
    c.check("an open that cannot store its handle still syncs the volume it has changed")
        .equals((report.clean, made.is_ok()), (true, true));
}

/// What a hook found when it did the last step itself.
static FOUND: Lock<Option<AxiomError>> = Lock::new(LockName::Test, None);

/// What the process of a call has, while the thread of that call has stopped and the
/// reaper has not run.
fn at_the_end(slot: usize, id: ObjectId) -> (Counts, usize) {
    assert!(turns_until(|| has_stopped(slot)), "the end marks it");
    (counts(), free_slots(id))
}

/// Another thread ends the process directly before the hold that creates a thread.
fn created_after_the_end(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let id = id_of(&p);
    let mut thread = p.sibling();
    let before = (counts(), free_slots(id));
    plan((Point::Hold, thread.slot, 0), move || {
        exit_beside(id, 0);
        let refused = with_objects(|arena, _| {
            process::create_thread((arena, None), (id, id), abi::process::Name::EMPTY)
        })
        .err();
        *FOUND.lock() = refused;
    });
    thread.post(syscall::THREAD_CREATE, [0; 5]);
    c.check("a thread that is created after the end of its process takes no object and no stack")
        .equals(at_the_end(thread.slot, id), before);
    c.check("because an ended process gets no thread")
        .equals(FOUND.lock().take(), Some(AxiomError::NotFound));
    c.check("and it is gone").equals(p.end(), ENDED);
}

const ENDED: UserReturn = UserReturn::Exited(0);

/// The end stops every created thread. So the hook takes one out of the list of the process
/// meanwhile, which is as if it had been created after the end.
fn started_after_the_end(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let id = id_of(&p);
    let mut thread = p.sibling();
    let new = p.create_thread().expect("thread_create");
    let slot = p.slot_behind(new);
    let start = start_of(Program::Spin, [0; 2]);
    let args = p.start_args(new, &start);

    plan((Point::Hold, thread.slot, 0), move || {
        let (index, new) = take_thread(id, slot);
        exit_beside(id, 0);
        let refused = with_objects(|arena, _| {
            let process = arena.get_mut(id).expect("a live process");
            let process = process.as_process_mut().expect("a process");
            process.lock_handles().local.put_member(index, new);

            let limits = process::thread_limits(arena, new).expect("the thread's limits");
            let entry = UserEntry::from_record(&start.encode(), limits).expect("a valid record");
            process::start_thread(arena, (id, new), (Some(&entry), None)).err()
        });
        *FOUND.lock() = refused;
    });
    thread.post(syscall::THREAD_START, args);
    assert!(turns_until(|| has_stopped(thread.slot)), "the end marks it");
    c.check("a thread that is started after the end of its process never runs")
        .equals(
            (is_gone(slot), FOUND.lock().take()),
            (true, Some(AxiomError::NotFound)),
        );
    c.check("and the process is gone").equals(p.end(), ENDED);
}

/// Takes the created thread in `slot` out of the list of the process `id`.
fn take_thread(id: ObjectId, slot: usize) -> (objects::MemberIndex, ObjectId) {
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a live process");
        let owner = process.as_process().expect("a process").lock_handles();
        let mut found = None;
        for chunk in 0..owner.local.installed_chunks() {
            for thread in owner.local.chunk_threads(chunk).into_iter().flatten() {
                let record = arena
                    .get(thread)
                    .expect("a live thread")
                    .as_thread()
                    .expect("a thread");
                if record.slot == slot && record.state == ThreadLife::Created {
                    found = Some((record.member_index, thread));
                }
            }
        }
        drop(owner);

        let (index, thread) = found.expect("a created thread");
        let process = arena.get_mut(id).expect("a live process");
        let process = process.as_process_mut().expect("a process");
        let taken = process
            .lock_handles()
            .local
            .take_member((index, thread))
            .expect("the thread");
        (index, taken)
    })
}

/// The child exists already, and nobody has a handle to it.
fn spawned_after_the_end(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let before = counts().processes;
    let (mut p, grants) = current(&[(boot.root, READ | COPY)]);
    let root = *grants.first().expect("one handle");
    let file = p
        .open(root, "bin/hello", READ.bits().into())
        .expect("open a program");
    let id = id_of(&p);
    let mut thread = p.sibling();
    let as_before = (started_threads(), free_slots(id));
    plan((Point::Hold, thread.slot, 2), move || exit_beside(id, 0));
    thread.post(syscall::SPAWN, [raw(file), 0, 0, 0, 0]);
    let (_, slots) = at_the_end(thread.slot, id);
    let unstarted = counts().processes - before;
    c.check("a child that is finished after the end of its parent never runs and gets no handle")
        .equals((unstarted, (started_threads(), slots)), (2, as_before));

    let end = p.end();
    drop(p);
    c.check("and goes with its parent")
        .equals((end, counts().processes), (ENDED, before));
}

/// How many threads that have started are there, also the ones that have stopped since. The
/// reaper takes them away.
fn started_threads() -> usize {
    with_objects(|arena, _| {
        let threads = arena
            .iter()
            .filter_map(|(_, object)| object.as_thread().ok());
        threads
            .filter(|thread| thread.state != ThreadLife::Created)
            .count()
    })
}

/// Handles to fill a message with, because one message takes each only once.
type Fillers = [Handle; MESSAGE_HANDLES];

/// An endpoint with a full queue, to put into the queue of another one: `(far, near)`.
fn full_pair(p: &mut Proxy, fillers: &Fillers) -> (Handle, Handle) {
    let (far, near) = pair(p, 16, 8);
    fill(p, far, (QUEUE_MESSAGES, fillers));
    (far, near)
}

/// Sends `messages` with as many handles as they can have.
fn fill(p: &mut Proxy, end: Handle, (messages, fillers): (usize, &Fillers)) {
    for _ in 0..messages {
        send(p, end, b"", &fillers.map(|filler| copying(filler, READ))).expect("fill a queue");
    }
}

fn queued_endpoints(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.root, READ | COPY)]);
    let root = *grants.first().expect("one handle");
    let fillers = [(); MESSAGE_HANDLES].map(|()| p.duplicate(root, READ | COPY).expect("a copy"));

    let (_, child) = full_pair(&mut p, &fillers);
    let (out, reader) = pair(&mut p, 16, 8);
    fill(&mut p, out, (QUEUE_MESSAGES - 1, &fillers));
    let mut transfers = fillers.map(|handle| copying(handle, READ));
    *transfers.last_mut().expect("room for a child") = moving(child, ALL);
    send(&mut p, out, b"", &transfers).expect("fill the parent");
    MOST_WAITING.store(0, Ordering::Relaxed);
    p.close(reader).expect("the unmarked driver returns");
    c.check("an unmarked driver drains the largest pending chain")
        .equals(
            MOST_WAITING.load(Ordering::Relaxed),
            crate::ipc::RELEASE_CHAIN_REFERENCES,
        );

    unread_messages(c, (&mut p, &fillers));
    destroyed_queue(c, (&mut p, &fillers));
    returned_reply(c, (&mut p, &fillers));
}

/// The reader closes its end, and the messages in a full queue have two endpoints that
/// nobody else keeps. The first release adds a full queue to the list, which is the most
/// that a release can have.
fn unread_messages(c: &mut Checks, (p, fillers): (&mut Proxy, &Fillers)) {
    let mut closer = p.sibling();
    let (far, near) = pair(p, 16, 8);
    let (_, last) = full_pair(p, fillers);
    let (into, target) = pair(p, 16, 8);
    fill(p, into, (QUEUE_MESSAGES - 1, fillers));
    let (_, full) = full_pair(p, fillers);
    let (into_kept, kept) = pair(p, 16, 8);
    let (_, spare) = pair(p, 16, 8);

    fill(p, far, (QUEUE_MESSAGES - 1, fillers));
    let mut transfers = fillers.map(|filler| copying(filler, READ));
    let (_, ends) = transfers.split_last_chunk_mut().expect("eight places");
    *ends = [copying(kept, WRITE), moving(target, ALL), moving(last, ALL)];
    send(p, far, b"", &transfers).expect("the last message");

    MOST_WAITING.store(0, Ordering::Relaxed);
    HANDOFF_COUNT.store(0, Ordering::Relaxed);
    stop_before_release(closer.slot);
    closer.post(syscall::CLOSE, [raw(near), 0, 0, 0, 0]);
    until_stopped();
    let meanwhile = [
        send(p, into, b"", &[moving(full, ALL)]),
        send(p, into_kept, b"", &[moving(spare, ALL)]),
    ];
    let (owner, thread, kernel) = (p.process(), closer.thread, scheduler::current_slot());
    let pid = id_of(p);
    let (id, next) = with_objects(|arena, _| {
        process::with_handles(arena, pid, |arena, handles| -> Result<_, AxiomError> {
            let (_, _, driver) = handles.resolve(thread)?;
            let (_, _, peer) = handles.resolve(into)?;
            Ok((
                driver,
                crate::ipc::endpoint(arena, peer).expect("writer").peer(),
            ))
        })
        .expect("driver and target ids")
    });
    plan((Point::Release, closer.slot, 0), move || {
        process::exit_thread(0);
        plan((Point::Reap, kernel, 0), move || {
            assert_eq!(
                HANDOFF_COUNT.load(Ordering::Relaxed),
                crate::ipc::RELEASE_CHAIN_REFERENCES
            );
            let _ = objects::jobs::assert_recount(objects::jobs::PrivateBacking::default());
            RELEASED_CHILD.store(0, Ordering::Relaxed);
            FIRST_AFTER_CHILD.store(next.to_raw(), Ordering::Relaxed);
            process::close_in(owner, thread).expect("close the handed-off driver's last handle");
            assert!(process::is_live(id));
        });
    });
    go_on();
    assert!(settles(|| is_gone(closer.slot) && !process::is_live(id)));
    assert_eq!(FIRST_AFTER_CHILD.load(Ordering::Relaxed), 0);
    c.check("an endpoint in an unread message takes no endpoint until its reference is released")
        .equals(meanwhile, [BLOCKED; 2]);
    c.check("the stopped driver hands off the largest pending chain")
        .equals(
            MOST_WAITING.load(Ordering::Relaxed),
            crate::ipc::RELEASE_CHAIN_REFERENCES,
        );

    let afterward = [
        send(p, into, b"", &[moving(full, ALL)]),
        send(p, into_kept, b"", &[moving(spare, ALL)]),
    ];
    c.check("after that, the one that is kept takes one, and the other is gone")
        .equals(afterward, [Err(AxiomError::PeerClosed), Ok(0)]);
}

const BLOCKED: Result<u64, AxiomError> = Err(AxiomError::TransferBlocked);

/// The last handle to an old endpoint goes, and with it the endpoint. Its message has two
/// endpoints, and nobody else keeps the first one.
fn destroyed_queue(c: &mut Checks, (p, fillers): (&mut Proxy, &Fillers)) {
    let mut closer = p.sibling();
    let [(far, near), (into, target), (into_kept, kept), (_, other)] =
        [(); 4].map(|()| p.channel().expect("channel"));
    p.send(into, b"", &[(fillers[0], READ)]).expect("send");
    p.send(far, b"", &[(target, READ), (kept, READ)])
        .expect("send");
    p.close(target).expect("close");

    stop_before_release(closer.slot);
    closer.post(syscall::CLOSE, [raw(near), 0, 0, 0, 0]);
    until_stopped();
    let meanwhile = [into, into_kept].map(|end| p.send(end, b"", &[(other, READ)]));
    go_on();
    let closed = closer.finish();
    let afterward = [into, into_kept].map(|end| p.send(end, b"", &[(other, READ)]));
    c.check("nor does one in the queue of an old endpoint that is gone")
        .equals((meanwhile, closed), ([Err(AxiomError::Busy); 2], Ok(0)));
    c.check("after that, the one that is kept takes one too, and the other is gone")
        .equals(afterward, [Err(AxiomError::PeerClosed), Ok(())]);
}

/// The caller is marked when the reply has arrived, so it gives the reply back. A later
/// reply finds no call.
fn returned_reply(c: &mut Checks, (p, fillers): (&mut Proxy, &Fillers)) {
    let (near, far) = pair(p, 16, 8);
    let (into, target) = pair(p, 16, 8);
    let (_, full) = full_pair(p, fillers);
    let mut caller = p.sibling();
    let slot = caller.slot;
    post_call(p, (&mut caller, near));
    assert!(
        waits_in(slot, |block| block == Block::Message { deadline: FOREVER }),
        "the call waits for its reply"
    );

    plan((Point::Reply, p.slot(), 0), move || {
        stop_before_release(slot);
        scheduler::mark(slot, ThreadEnd::Exited(0));
    });
    let id = calls::FIRST_ID.to_le_bytes();
    let answered = send(p, far, &id, &[moving(target, ALL)]);
    until_stopped();
    let meanwhile = send(p, into, b"", &[moving(full, ALL)]);
    go_on();
    assert!(settles(|| is_gone(slot)), "the caller stops");
    let afterward = send(p, into, b"", &[moving(full, ALL)]);
    c.check("nor does one in a reply that a marked caller gives back")
        .equals(
            (answered, meanwhile, afterward),
            (Ok(0), BLOCKED, Err(AxiomError::PeerClosed)),
        );

    // No call has this ID, so the send discards its message, which was in no queue.
    let (holder, _) = pair(p, 16, 8);
    let (into, kept) = pair(p, 16, 8);
    send(p, holder, b"", &[copying(kept, WRITE)]).expect("queue a copy");
    let discarded = send(p, far, &[0x7f, 0xff], &[copying(kept, WRITE)]);
    let refused = send(p, into, b"", &[moving(full, ALL)]);
    c.check("a discarded reply leaves the count of an endpoint that is in a queue")
        .equals((discarded, refused), (Ok(0), BLOCKED));
}

/// Posts a call without handles, whose reply can have eight.
fn post_call(p: &mut Proxy, (caller, end): (&mut Sibling, Handle)) {
    let record = DATA + user::PAGE_SIZE;
    let request = CallRequest {
        request_bytes: record + 256,
        request_length: 2,
        reply_bytes: record + 256,
        reply_handles: PATH_B,
        reply_capacity: 2,
        reply_count: 8,
        info: INFO + 256,
        ..CallRequest::default()
    };
    p.write(record, &request.encode());
    caller.post(syscall::CHANNEL_CALL, [raw(end), record, FOREVER, 0, 0]);
}

fn console_bytes(c: &mut Checks) {
    printed_after_the_hold(c);
    one_byte_for_two(c);
    taken_after_the_look(c);
    claimed_between_two_bytes(c);
}

/// The harness looks for the line. The hook takes `OBJECTS`, which panics if this CPU holds it.
fn printed_after_the_hold(c: &mut Checks) {
    let console = objects::boot_handles().expect("boot handles").console;
    let (mut p, grants) = current(&[(console, WRITE)]);
    let console = *grants.first().expect("one handle");
    let id = id_of(&p);
    let line = b"smp-holds: written after the end\n";
    p.write(DATA, line);

    static HAS_ENDED: AtomicBool = AtomicBool::new(false);
    plan((Point::Print, p.slot(), 0), move || {
        exit_beside(id, 0);
        HAS_ENDED.store(true, Ordering::Relaxed);
    });
    let empty = p.call(syscall::WRITE, [raw(console), DATA, 0, 0, 0]);
    c.check("an empty write does not ask for the console")
        .equals((empty, HAS_ENDED.load(Ordering::Relaxed)), (Ok(0), false));

    p.post(
        syscall::WRITE,
        [raw(console), DATA, line.len() as u64, 0, 0],
    );
    let end = p.end();
    c.check("a write prints after its last hold, also if the process ends in between")
        .equals((HAS_ENDED.load(Ordering::Relaxed), end), (true, ENDED));
}

/// A program that can read the console, and its handle.
fn reader() -> (Proxy, Handle) {
    let console = objects::boot_handles().expect("boot handles").console;
    let (p, grants) = current(&[(console, READ)]);
    (p, *grants.first().expect("one handle"))
}

fn read_args(console: Handle) -> [u64; 5] {
    [raw(console), DATA, 8, 0, 0]
}

fn waits_for_input(slot: usize) -> bool {
    waits_in(slot, |block| block == Block::Input)
}

/// The same without a turn.
fn is_in_input(slot: usize) -> bool {
    scheduler::state(slot) == ThreadState::Blocked(Block::Input)
}

/// Gives the kernel's shell and the programs turns until `done` holds.
fn run_shell(shell: &mut ShellTask, mut done: impl FnMut() -> bool) {
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(shell).expect("spawn the kernel's shell");
    let end = clock::ticks() + PATIENCE_TICKS;
    let mut is_done = false;
    executor.run_until(|| {
        is_done = done();
        is_done || clock::ticks() > end
    });
    assert!(is_done, "the turns with the kernel's shell take too long");
    // The shell has echoed what it got.
    console::write_str("\n");
}

fn one_byte_for_two(c: &mut Checks) {
    let (mut p, console) = reader();
    let mut readers = [p.sibling(), p.sibling()];
    for reader in &mut readers {
        reader.post(syscall::READ, read_args(console));
        assert!(waits_for_input(reader.slot), "a read waits");
    }

    console::inject_input(b"a");
    run_shell(&mut ShellTask::new(), || {
        readers.iter().any(Sibling::is_done)
    });
    let is_quiet = turns_until(|| {
        readers
            .iter()
            .all(|reader| reader.is_done() || is_in_input(reader.slot))
    });
    let done = readers.iter().filter(|reader| reader.is_done()).count();
    c.check("one byte ends one of two reads, and the other still waits")
        .equals((is_quiet, done), (true, 1));

    console::inject_input(b"b");
    let read = readers.each_mut().map(Sibling::finish);
    c.check("until the next byte").equals(read, [Ok(1), Ok(1)]);
    drop(p);
    c.check("the end of the process gives the input back")
        .equals(console::is_input_claimed(), false);
}

/// Here the kernel's shell is faster than a program that has not claimed the input yet.
fn taken_after_the_look(c: &mut Checks) {
    static TAKEN: AtomicUsize = AtomicUsize::new(0);

    let (mut p, console) = reader();
    console::inject_input(b"c");
    plan((Point::Bytes, p.slot(), 0), || {
        let byte = console::try_read_byte();
        TAKEN.store(byte.map_or(0, usize::from), Ordering::Relaxed);
    });
    p.post(syscall::READ, read_args(console));
    let has_waited = waits_for_input(p.slot());
    let is_claimed = console::is_input_claimed();
    console::inject_input(b"d");
    let read = p.finish();
    let mut byte = [0];
    p.read(DATA, &mut byte);
    c.check("a read whose byte another reader has taken waits, and does not return 0")
        .equals(
            (TAKEN.load(Ordering::Relaxed), has_waited, is_claimed),
            (usize::from(b'c'), true, true),
        );
    c.check("and gets the next one")
        .equals((read, byte), (Ok(1), *b"d"));
}

fn claimed_between_two_bytes(c: &mut Checks) {
    let (mut p, console) = reader();
    let id = id_of(&p);
    console::inject_input(b"efg");
    let mut shell = ShellTask::new();
    plan(
        (Point::ShellByte, scheduler::current_slot(), 1),
        move || {
            with_objects(|arena, _| {
                process::process_ref(arena, id)
                    .expect("a reader")
                    .lock_handles()
                    .local
                    .claim_input();
            });
        },
    );
    run_shell(&mut shell, console::is_input_claimed);
    // So the read ends, also if the shell has taken all the others.
    console::inject_input(b"h");
    let read = p.call(syscall::READ, read_args(console));
    let mut bytes = [0; 3];
    p.read(DATA, &mut bytes);
    c.check("the kernel's shell takes no byte after the claim of a program")
        .equals((read, bytes), (Ok(3), *b"fgh"));
}
