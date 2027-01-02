//! The reaper: the step of the kernel thread that cleans up after stopped
//! threads and ended processes (O7, ADR 0059, ADR 0063).
//!
//! A process ends in three parts, and each has one place in the code.
//!
//! 1. [`process::end`] stores the reason and marks the live threads. Each stops
//!    before it would return to its program.
//! 2. [`reap_thread`] takes a stopped thread off its process. Without a live
//!    thread, [`process::end`] gives the process to the reaper ([`begin`]).
//! 3. [`tear_down`] gives back what the process has, whether handles to it exist
//!    or not. [`Stage`] has the steps in their order. With the last one the process
//!    is settled for those who wait for it.
//!
//! **Turns.** The processes on the list get one step each in turn, and [`Stage`]
//! says in each of them how far it is. So one with much to close does not hold up
//! another one. Each step ends with at most one release after its hold. The release
//! of a file or directory can wait for the disk turn, and then all others wait too.
//!
//! **References.** Outside a hold of `OBJECTS`, the references to a process are
//! its handles, its live threads, and one of the reaper from [`begin`] to
//! [`leave`]. So a handle is the last one if only the others are left beside it
//! ([`drop_handle`]).
//!
//! **Links.** A process whose last handle was dropped by a call or a teardown is
//! linked to the process that dropped it, and the other one is not gone before it.
//! So a `close` that waits for one process waits for all that went with it. The
//! links form a tree ([`link`]), and marked threads and the reaper wait for nobody,
//! so the waits have no circle. A process with a handle has no link of its own.
//!
//! **Devices.** The first steps of [`tear_down`] stop the devices that the process
//! drives. Nothing here waits for their resets. Each turn ends with one step for
//! every device that is being reset ([`device::run`]). So a long teardown holds
//! up a device only while it waits for the disk turn, and a slow device does not hold
//! up the end of a process.
//!
//! Nothing here allocates or needs a free slot of any table.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::conditions::Conditions;
use abi::{Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::{
    HandleRef, HandleState, Object, ObjectArena, Process, ProcessState, Released, arena_error,
    assert_unwatched, conditions, device, drop_reference, fault_port, release_for, release_object,
    wait_set, with_objects,
};
use crate::ipc::{self, Endpoint};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, StoppedThread, clock};
use crate::synchronization::{Lock, LockName};

/// How far the end of a process is. Each step of a stage does what its text says,
/// and `next` is the first slot of the handle table that the walk has not seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Stage {
    /// It has not ended, or one of its threads is still live.
    #[default]
    Threads,
    /// Stops one of the devices that it drives. Without one left, closes its wait
    /// sets and takes the rights of all its new channel ends away, in one hold.
    /// Whoever looks from then on sees the loss.
    Rights,
    /// Takes some entries of one of its wait sets out of the lists of their objects.
    /// So none is left when the handles go.
    Sets { next: usize },
    /// Tells those who watch one of these ends, and closes the handle.
    Signals { next: usize },
    /// Closes one of the other handles.
    Handles { next: usize },
    /// Returns one empty handle slab.
    Backing,
    /// Releases the address space, which gives back its mappings and page tables.
    Memory,
    /// Settles the process.
    Settling,
    /// Settled. The reaper keeps its reference until every process that this one
    /// dropped is gone.
    Settled,
    /// Settled, and only handles keep it.
    Left,
}

/// What the reaper keeps in a process.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Teardown {
    stage: Stage,
    /// The process whose call or teardown dropped the last handle.
    dropped_by: Option<ObjectId>,
    /// Processes that this one dropped and that are not gone yet.
    drops: u32,
    /// The serving process of a foreign process. Not a reference: while this
    /// process is unsettled, `foreign_children` keeps the server from settling.
    served_by: Option<ObjectId>,
    /// Unsettled foreign processes created on this process's fault ports.
    foreign_children: u32,
    /// The next process on the list.
    next: Option<ObjectId>,
}

impl Teardown {
    /// Whether the process has given everything back.
    pub(crate) const fn is_settled(&self) -> bool {
        matches!(self.stage, Stage::Settled | Stage::Left)
    }

    /// Whether one of the references to the process is the reaper's.
    const fn has_reference(&self) -> bool {
        !matches!(self.stage, Stage::Threads | Stage::Left)
    }
}

/// The processes with a step to do, linked through [`Teardown::next`]. The lock is
/// taken only in a hold of `OBJECTS`, and nothing is taken after it.
struct Work {
    first: Option<ObjectId>,
    last: Option<ObjectId>,
}

static WORK: Lock<Work> = Lock::new(
    LockName::Reaper,
    Work {
        first: None,
        last: None,
    },
);

// Each queue publishes its own bit under its writer lock. The last removal
// clears it before releasing that lock, so it cannot erase a later enqueue.
// Producers then use the idle-mask fence and nudge in work_for_kernel_thread.
pub(super) struct Hint(AtomicBool);

impl Hint {
    pub(super) const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    pub(super) fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn clear(&self) {
        self.0.store(false, Ordering::Release);
    }

    pub(super) fn pending(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

static PENDING: Hint = Hint::new();

/// Whether the reaper or a device has a step to do.
pub(crate) fn has_work() -> bool {
    has_reap_work() || device::has_work()
}

fn has_reap_work() -> bool {
    PENDING.pending()
        || fault_port::has_work()
        || wait_set::has_work()
        || scheduler::has_stopped_thread()
        || process::usermode::has_pending_reclaim()
}

// Only the boot kernel thread runs these loops. A step can wait for the disk
// or a peer, so each loop stays owned by its outer call until it returns.
static REAPING: AtomicBool = AtomicBool::new(false);
static DEVICES: AtomicBool = AtomicBool::new(false);

struct Running<'a>(&'a AtomicBool);

impl<'a> Running<'a> {
    fn start(active: &'a AtomicBool) -> Option<Self> {
        if active.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(Self(active))
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Disk {
    Allowed,
    Forbidden,
}

/// Runs steps through the current tick, then gives devices a round.
pub(crate) fn run() {
    if has_reap_work()
        && let Some(_active) = Running::start(&REAPING)
    {
        let start = clock::ticks();
        while step(Disk::Allowed) && clock::ticks() == start {}
    }

    run_devices();
}

/// Runs a process step only if it can finish without the disk, and polls
/// withdrawals and resets without waiting for them.
pub(crate) fn run_while_waiting() {
    if !DEVICES.load(Ordering::Relaxed)
        && has_reap_work()
        && let Some(_active) = Running::start(&REAPING)
    {
        step(Disk::Forbidden);
    }
    run_devices();
}

fn run_devices() {
    if let Some(_active) = Running::start(&DEVICES) {
        device::run();
    }
}

/// Runs one step, as [`run`] does if the tick count changes during the first one.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-exceptions",
    feature = "test-limits",
    feature = "test-smp-ipc",
    feature = "test-stop",
    feature = "test-tickets",
    feature = "test-tickets-negative",
    feature = "test-timers",
    feature = "test-udev-stop",
    feature = "test-waitset"
))]
pub(crate) fn run_one_step() {
    step(Disk::Allowed);
}

/// Runs one step and reports whether any reaper queue had work.
#[cfg(any(feature = "test-tickets", feature = "test-tickets-stop"))]
pub(crate) fn try_run_one_step() -> bool {
    step(Disk::Allowed)
}

/// Process held out of the reaper queue before its first teardown step
/// (`test-tickets` only).
#[cfg(feature = "test-tickets")]
static HELD: Lock<Option<ObjectId>> = Lock::new(LockName::Test, None);

#[cfg(feature = "test-tickets")]
pub(crate) fn hold_process(id: Option<ObjectId>) {
    *HELD.lock() = id;
}

#[cfg(feature = "test-tickets")]
pub(crate) fn release_held(id: ObjectId) {
    *HELD.lock() = None;
    with_objects(|arena, _| enqueue(arena, id));
}

/// Records that the new foreign process `foreign` is served by `server`.
/// Called in the publication hold after confirming that the port is open.
pub(crate) fn link_foreign_server(arena: &mut ObjectArena, foreign: ObjectId, server: ObjectId) {
    assert!(
        process(arena, foreign).teardown.served_by.is_none(),
        "a foreign process was linked to a server twice"
    );
    process(arena, foreign).teardown.served_by = Some(server);
    process(arena, server).teardown.foreign_children += 1;
}

/// Runs the reaper and the user threads until the process `id`, which has lost
/// its last handle, is gone. The marked threads need their turn to stop.
pub(crate) fn drive_until_gone(id: ObjectId) {
    // A test hook closes handles of the kernel on the stack of a user thread.
    // The kernel thread does the rest when its turn comes.
    if !scheduler::is_kernel_thread() {
        return;
    }

    // Only the reaper drops the last reference, so nothing changes between this look and
    // the next wait.
    while with_objects(|arena, _| arena.get(id).is_ok()) {
        scheduler::kernel_wait(|| false);
    }
}

/// Gives each nonempty queue a turn, even when a single step takes a full tick.
fn step(disk: Disk) -> bool {
    // Only the boot CPU's kernel thread advances the cursor.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    const QUEUES: usize = 4;

    if disk == Disk::Allowed && process::usermode::pending_reclaim_ready() {
        return process::usermode::reclaim_pending_stacks() != 0;
    }

    let first = NEXT.load(Ordering::Relaxed);
    for offset in 0..QUEUES {
        let index = (first + offset) % QUEUES;
        let advanced = match index {
            0 => closed_set(),
            1 => closed_port(),
            2 => stopped_thread(),
            _ => ended_process(disk),
        };
        if advanced {
            NEXT.store((index + 1) % QUEUES, Ordering::Relaxed);
            return true;
        }
    }
    disk == Disk::Allowed && process::usermode::reclaim_pending_stacks() != 0
}

fn closed_set() -> bool {
    if !wait_set::has_work() {
        return false;
    }

    let Some(remains) = with_objects(|arena, _| wait_set::step(arena)) else {
        return false;
    };
    wait_set::free_remains(remains);
    true
}

fn closed_port() -> bool {
    if !fault_port::has_work() {
        return false;
    }

    let Some((released, diagnostic)) = with_objects(|arena, _| fault_port::step(arena)) else {
        return false;
    };
    let _ = released.finish();
    if let Some(diagnostic) = diagnostic {
        diagnostic.write();
    }
    true
}

fn stopped_thread() -> bool {
    scheduler::has_stopped_thread() && with_objects(|arena, _| reap_thread(arena))
}

fn ended_process(disk: Disk) -> bool {
    if !PENDING.pending() {
        return false;
    }

    let Some((id, part)) = with_objects(|arena, _| tear_down(arena, disk)) else {
        return false;
    };
    // If this was the last handle to a process, that one is linked already.
    part.finish_for(id);
    true
}

/// Takes one stopped thread off its process, and ends the process with its last
/// live thread.
fn reap_thread(arena: &mut ObjectArena) -> bool {
    let Some(StoppedThread {
        thread,
        process: id,
        end,
    }) = scheduler::take_stopped()
    else {
        return false;
    };
    process::forget_thread(arena, id, (thread, end));

    if process::live_threads(arena, id).is_empty() {
        // The reason counts only if this thread left alone.
        process::end(arena, id, ProcessState::Finished(UserReturn::Exited(0)));
    }
    // Another live thread or the reaper has a reference too.
    drop_reference(arena, id);
    true
}

/// Gives the ended process `id` to the reaper, in the hold that ended it or took
/// off its last live thread. Does nothing if the reaper has it, or had it.
pub(crate) fn begin(arena: &mut ObjectArena, id: ObjectId) {
    let teardown = &mut process(arena, id).teardown;
    if teardown.stage != Stage::Threads {
        return;
    }

    teardown.stage = Stage::Rights;
    close_fault_ports(arena, id);
    if arena.retain(id).is_err() {
        panic!("a process has more references than handles and threads can hold (O7)");
    }
    #[cfg(feature = "test-tickets")]
    if *HELD.lock() == Some(id) {
        return;
    }
    enqueue(arena, id);
}

/// Does one step for the first process on the list, and puts it at the end.
/// `None` if the list is empty.
fn tear_down(arena: &mut ObjectArena, disk: Disk) -> Option<(ObjectId, Released)> {
    let id = dequeue(arena)?;
    #[cfg(feature = "thread-hooks")]
    if crate::tests::hooks::skips_turn(id) {
        enqueue(arena, id);
        return Some((id, Released::NOTHING));
    }

    let stage = process(arena, id).teardown.stage;
    if disk == Disk::Forbidden && step_may_close_file(arena, id, stage) {
        #[cfg(feature = "test-smp-files")]
        crate::tests::smp_files::deferred_disk_release();
        enqueue(arena, id);
        return None;
    }

    let (part, next) = match stage {
        Stage::Threads | Stage::Left => panic!("a process on the list is not the reaper's (O7)"),
        Stage::Rights if device::stop_one_of(arena, id) => (Released::NOTHING, Stage::Rights),
        Stage::Rights => {
            withdraw(arena, id);
            (Released::NOTHING, Stage::Sets { next: 0 })
        }
        Stage::Sets { next } => empty_set(arena, id, next),
        Stage::Signals { next } => release_channel(arena, id, next),
        Stage::Handles { next } => release_handle(arena, id, next),
        Stage::Backing => release_backing(arena, id),
        Stage::Memory => {
            let space = process(arena, id).address_space.take().map(|space| {
                let Ok(Object::AddressSpace(address_space)) = arena.get(space) else {
                    panic!("the reaper lost the process's address space");
                };
                let memory = address_space.lock().detach();
                drop_reference(arena, space);
                memory
            });
            let ending = process(arena, id);
            ending.teardown.stage = Stage::Settling;
            if ending.teardown.foreign_children == 0 {
                enqueue(arena, id);
            }
            return Some((
                id,
                Released {
                    space,
                    ..Released::NOTHING
                },
            ));
        }
        // A set closed in teardown may still be on its own queue.
        Stage::Settling if process(arena, id).set_entries != 0 => {
            (Released::NOTHING, Stage::Settling)
        }
        Stage::Settling => {
            settle(arena, id);
            return Some((id, Released::NOTHING));
        }
        Stage::Settled => {
            leave(arena, id);
            return Some((id, Released::NOTHING));
        }
    };

    process(arena, id).teardown.stage = next;
    enqueue(arena, id);
    Some((id, part))
}

/// A channel queue can own files directly or through another endpoint.
fn step_may_close_file(arena: &mut ObjectArena, id: ObjectId, stage: Stage) -> bool {
    let may_release_queue = |arena: &ObjectArena, end, rights: Rights| {
        rights.contains(Rights::READ)
            && ipc::endpoint(arena, end).is_some_and(|endpoint| endpoint.has_queued_handles())
    };
    match stage {
        Stage::Sets { next } => {
            // The step after the last set can proceed directly to the first channel.
            matches!(next_handle(arena, (id, next), is_wait_set), Walk::End)
                && process(arena, id).closing_sets == 0
                && matches!(next_handle(arena, (id, 0), is_new_end),
                    Walk::Found(_, access, end) if may_release_queue(arena, end, access.rights))
        }
        Stage::Signals { next } => matches!(next_handle(arena, (id, next), is_new_end),
            Walk::Found(_, access, end) if may_release_queue(arena, end, access.rights)),
        Stage::Handles { next } => {
            let Walk::Found(_, access, object) = next_handle(arena, (id, next), |_, _, _| true)
            else {
                return false;
            };
            arena.references(object) == Ok(1)
                && (matches!(access.kind, ObjectKind::File | ObjectKind::Directory)
                    || ipc::endpoint(arena, object)
                        .is_some_and(|endpoint| endpoint.has_queued_handles()))
        }
        Stage::Threads
        | Stage::Rights
        | Stage::Backing
        | Stage::Memory
        | Stage::Settling
        | Stage::Settled
        | Stage::Left => false,
    }
}

/// Whether an object is an end of a new channel.
fn is_new_end(arena: &ObjectArena, access: Access, id: ObjectId) -> bool {
    access.kind == ObjectKind::Channel && ipc::endpoint(arena, id).is_some_and(Endpoint::is_native)
}

fn is_wait_set(arena: &ObjectArena, access: Access, id: ObjectId) -> bool {
    access.kind == ObjectKind::WaitSet && matches!(arena.get(id), Ok(Object::WaitSet(_)))
}

enum Walk {
    Found(Handle, Access, ObjectId),
    More(usize),
    End,
}

/// Looks at no more than one slab's worth of handle slots per step, including
/// holes, reserved slots, and retired slots.
fn next_handle(
    arena: &mut ObjectArena,
    (id, start): (ObjectId, usize),
    is_wanted: impl Fn(&ObjectArena, Access, ObjectId) -> bool,
) -> Walk {
    let owner =
        process::process_ref(arena, id).unwrap_or_else(|_| panic!("the reaper lost the process"));
    let handles = &owner.lock_handles().handles;
    let capacity = handles.capacity();
    let end = (start + handle_table::SLAB_SLOTS).min(capacity);
    for index in start..end {
        let entry = handles.live_at(index);
        if let Some((handle, access, object)) = entry
            && is_wanted(arena, access, object)
        {
            return Walk::Found(handle, access, object);
        }
    }

    if end < capacity {
        Walk::More(end)
    } else {
        Walk::End
    }
}

/// Marks the receivers before this process starts giving its devices and
/// handles back. Closing does not move any reports in this hold.
fn close_fault_ports(arena: &mut ObjectArena, id: ObjectId) {
    let control = alloc::sync::Arc::clone(&process(arena, id).control);
    let handles = &control.lock().handles;
    for index in 0..handles.withdrawal_limit() {
        if let Some(entry) = handles.withdrawal_at(index)
            && entry.kind == ObjectKind::FaultPort
        {
            fault_port::withdraw_receiver(arena, entry.object, Rights::READ);
        }
    }
}

/// Withdraws the channel rights and closes wait sets in one hold. Above one
/// slab, this walks the table's distinct tracked objects and applies each
/// endpoint's counts together.
fn withdraw(arena: &mut ObjectArena, id: ObjectId) {
    let control = alloc::sync::Arc::clone(&process(arena, id).control);
    let handles = &mut control.lock().handles;
    handles.discard_prepared(arena);
    let entries = |kind| {
        (0..handles.withdrawal_limit())
            .filter_map(|index| handles.withdrawal_at(index))
            .filter(move |entry| entry.kind == kind)
    };
    for entry in entries(ObjectKind::Channel) {
        ipc::withdraw_at_end(arena, entry.object, (entry.readers, entry.writers));
    }
    #[cfg(debug_assertions)]
    let mut checked_held = false;
    for entry in entries(ObjectKind::WaitSet) {
        #[cfg(debug_assertions)]
        if !checked_held {
            for channel in entries(ObjectKind::Channel) {
                ipc::assert_withdrawal_held(arena, channel.object);
            }
            checked_held = true;
        }
        wait_set::close(arena, entry.object);
    }
    #[cfg(debug_assertions)]
    if !checked_held {
        for channel in entries(ObjectKind::Channel) {
            ipc::assert_withdrawal_held(arena, channel.object);
        }
    }
    for entry in entries(ObjectKind::Channel) {
        ipc::finish_withdrawal(arena, entry.object);
    }
    #[cfg(debug_assertions)]
    for entry in entries(ObjectKind::Channel) {
        ipc::assert_withdrawal_free(arena, entry.object);
    }
}

/// Takes entries out of the next wait set. If none is left, this step is already the
/// first one of the next stage, unless a set closed by an interrupted syscall is still
/// on the wait-set queue.
fn empty_set(arena: &mut ObjectArena, id: ObjectId, next: usize) -> (Released, Stage) {
    match next_handle(arena, (id, next), is_wait_set) {
        Walk::Found(handle, _, set) => {
            let is_empty = wait_set::take_apart(arena, set);
            let next = usize::from(handle.index()) + usize::from(is_empty);
            return (Released::NOTHING, Stage::Sets { next });
        }
        Walk::More(next) => return (Released::NOTHING, Stage::Sets { next }),
        Walk::End => {}
    }

    if process(arena, id).closing_sets != 0 {
        return (
            Released::NOTHING,
            Stage::Sets {
                next: process(arena, id).lock_handles().handles.capacity(),
            },
        );
    }
    release_channel(arena, id, 0)
}

/// Tells the watchers of the next channel end that it has lost the rights of this
/// process, and closes the handle, with the messages that nobody can receive any
/// more. The rights are gone already, so nothing here may withdraw them again.
fn release_channel(arena: &mut ObjectArena, id: ObjectId, next: usize) -> (Released, Stage) {
    let (handle, access, end) = match next_handle(arena, (id, next), is_new_end) {
        Walk::Found(handle, access, end) => (handle, access, end),
        Walk::More(next) => return (Released::NOTHING, Stage::Signals { next }),
        Walk::End => return (Released::NOTHING, Stage::Handles { next: 0 }),
    };

    let queue = ipc::finish_loss(arena, (end, access.rights), Some(id));
    close_entry(arena, id, (handle, end));
    let part = release_object(arena, end, queue);
    let next = usize::from(handle.index()) + 1;
    (part, Stage::Signals { next })
}

/// Closes the next handle of the process `id`. The claim to the console input goes
/// with the last handle that can read it.
fn release_handle(arena: &mut ObjectArena, id: ObjectId, next: usize) -> (Released, Stage) {
    let (handle, access, object) = match next_handle(arena, (id, next), |_, _, _| true) {
        Walk::Found(handle, access, object) => (handle, access, object),
        Walk::More(next) => return (Released::NOTHING, Stage::Handles { next }),
        Walk::End => return release_backing(arena, id),
    };

    close_entry(arena, id, (handle, object));
    if access.kind == ObjectKind::Console {
        let HandleState { handles, local, .. } = &mut *process(arena, id).lock_handles();
        local.update_input_claim(handles);
    }
    let reference = HandleRef::new(object, access.rights);
    let part = release_for(arena, reference, id);
    let next = usize::from(handle.index()) + 1;
    (part, Stage::Handles { next })
}

fn close_entry(arena: &mut ObjectArena, id: ObjectId, (handle, object): (Handle, ObjectId)) {
    // Stopping the last thread already took back its call (S8).
    let control = alloc::sync::Arc::clone(&process(arena, id).control);
    let result = control.lock().handles.close(arena, handle);
    assert_eq!(result, Ok(object), "a handle that the walk just found");
}

fn release_backing(arena: &mut ObjectArena, id: ObjectId) -> (Released, Stage) {
    let control = alloc::sync::Arc::clone(&process(arena, id).control);
    let handles = &mut control.lock().handles;
    handles.release_slab(arena);
    let next = if handles.capacity() == 0 {
        Stage::Memory
    } else {
        Stage::Backing
    };
    (Released::NOTHING, next)
}

/// Settles the process `id`, which has given everything back, and tells those who
/// wait for that.
fn settle(arena: &mut ObjectArena, id: ObjectId) {
    let ending = process(arena, id);
    assert_eq!(
        ending.teardown.foreign_children, 0,
        "a serving process settled before its foreign processes (ADR 0050)"
    );
    ending.teardown.stage = Stage::Settled;
    let server = ending.teardown.served_by;
    let has_drops = ending.teardown.drops != 0;
    process::settled();
    #[cfg(feature = "test-smp-unmap")]
    crate::tests::smp_unmap::confirmation::settled_process();
    conditions::changed(arena, id, Conditions::SETTLED);

    if let Some(server) = server {
        let waiting = &mut process(arena, server).teardown;
        assert!(
            waiting.foreign_children != 0,
            "settled an uncounted foreign process (ADR 0050)"
        );
        waiting.foreign_children -= 1;
        if waiting.foreign_children == 0 && waiting.stage == Stage::Settling {
            enqueue(arena, server);
        }
    }

    // Otherwise the last of the dropped processes puts this one on the list again.
    if !has_drops {
        leave(arena, id);
    }
}

/// Drops the reference of the reaper to the settled process `id`. If no handle is
/// left, the process is gone.
fn leave(arena: &mut ObjectArena, id: ObjectId) {
    process(arena, id).teardown.stage = Stage::Left;
    release_settled(arena, id);
}

/// Drops one reference to the process `id`, which has left the reaper. If it was the
/// last one, this frees the object, settles its link, and wakes the `close` that
/// waits for it.
fn release_settled(arena: &mut ObjectArena, id: ObjectId) {
    let mut gone = match arena.release(id) {
        Ok(Some(Object::Process(gone))) => gone,
        Ok(None) => return,
        Ok(Some(_)) | Err(_) => panic!("a settled process is not in its place (O7)"),
    };
    let [record] = gone.as_mut();
    assert_eq!(alloc::sync::Arc::strong_count(&record.control), 1);
    assert_unwatched(&record.watchers);
    record.waiters.wake_all();

    if let Some(dropper) = record.teardown.dropped_by {
        let waiting = &mut process(arena, dropper).teardown;
        waiting.drops -= 1;
        if waiting.drops == 0 && waiting.stage == Stage::Settled {
            enqueue(arena, dropper);
        }
    }
    gone.free_in(arena);
}

/// Drops a reference of a handle to the process `id`, in the hold that closes
/// the handle. If it was the last handle, the process ends, unless it has ended
/// before, and is linked to `dropper`. Returns whether it is still going away.
pub(super) fn drop_handle(
    arena: &mut ObjectArena,
    id: ObjectId,
    dropper: Option<ObjectId>,
) -> bool {
    let of_reaper = u32::from(process(arena, id).teardown.has_reference());
    let others = process::live_threads(arena, id).len() + of_reaper;
    if arena.references(id) != Ok(others + 1) {
        drop_reference(arena, id);
        return false;
    }
    if process(arena, id).teardown.stage == Stage::Left {
        release_settled(arena, id);
        return false;
    }

    let process = process(arena, id);
    if process.outlives_handles && process.state == ProcessState::Running {
        drop_reference(arena, id);
        return false;
    }

    let is_foreign = process.is_foreign;
    let end_state = if is_foreign && !fault_port::has_live_binding(arena, id) {
        ProcessState::Finished(UserReturn::FaultPortClosed)
    } else {
        ProcessState::Killed
    };

    // From here on a live thread or the reaper has a reference.
    process::end(arena, id, end_state);
    if let Some(dropper) = dropper {
        link(arena, id, dropper);
    }
    drop_reference(arena, id);
    true
}

/// Records that `dropper` is not gone before `id`.
///
/// If the walk along the links from `dropper` meets `id`, there is no link, because
/// it would close a circle. A process that still has a handle has no link of its
/// own. Every process on a circle would have lost its last handle, so none of
/// its threads would return from the `close` that waits.
/// Settled processes can stay in the chain, so the arena capacity bounds the walk.
fn link(arena: &mut ObjectArena, id: ObjectId, dropper: ObjectId) {
    let mut next = Some(dropper);
    while let Some(at) = next {
        if at == id {
            return;
        }
        next = process(arena, at).teardown.dropped_by;
    }

    process(arena, id).teardown.dropped_by = Some(dropper);
    process(arena, dropper).teardown.drops += 1;
}

/// Puts the process `id` at the end of the list.
fn enqueue(arena: &mut ObjectArena, id: ObjectId) {
    let last = {
        let mut work = WORK.lock();
        if work.first.is_none() {
            work.first = Some(id);
            PENDING.set();
        }
        work.last.replace(id)
    };
    if let Some(last) = last {
        process(arena, last).teardown.next = Some(id);
    }
    scheduler::work_for_kernel_thread();
}

/// Takes the first process off the list.
fn dequeue(arena: &mut ObjectArena) -> Option<ObjectId> {
    let mut work = WORK.lock();
    let first = work.first?;
    work.first = process(arena, first).teardown.next.take();
    if work.first.is_none() {
        work.last = None;
        PENDING.clear();
    }
    Some(first)
}

/// A process that a thread, a link, or the list still names.
fn process(arena: &mut ObjectArena, id: ObjectId) -> &mut Process {
    let Ok(process) = arena
        .get_mut(id)
        .map_err(arena_error)
        .and_then(Object::as_process_mut)
    else {
        panic!("a process that is still in use is gone (O7)");
    };
    process
}
