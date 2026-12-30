//! The reaper: the step of the kernel thread that cleans up after stopped
//! threads and ended processes (O7, ADR 0059).
//!
//! A process ends in three stages, and each has one place in the code.
//!
//! 1. [`process::end`] stores the reason and marks the live threads. Each stops
//!    before it would return to its program.
//! 2. [`reap_thread`] takes a stopped thread off its process. With the last one
//!    the process has ended for those who wait for it.
//! 3. [`tear_down`] destroys a process without threads and handles, one
//!    reference in each step. Then the process is gone.
//!
//! **The last handle.** Outside a hold of `OBJECTS`, the references to a process
//! are its handles and its live threads. So a handle is the last one if only the
//! references of live threads are left beside it ([`drop_handle`]). The last
//! reference is not dropped. It moves to the reaper.
//!
//! **Links.** A process that a call or a teardown dropped is linked to the
//! process that dropped it, and the other one is not gone before it. So a
//! `close` that waits for one process waits for all that went with it. The links
//! form a tree ([`link`]), and marked threads and the reaper wait for nobody, so
//! the waits have no circle.
//!
//! **Devices.** Each turn ends with one step for every device that is being
//! reset ([`device::run`]). So a long teardown does not hold up a device, and a
//! slow device does not hold up the end of a process.
//!
//! Nothing here allocates or needs a free slot of any table.

use abi::{Handle, Rights};
use object_arena::ObjectId;

use super::{
    HandleRef, Object, ObjectArena, Process, ProcessState, Released, arena_error, device,
    drop_reference, release_in, release_object, with_objects,
};
use crate::ipc::{self, Endpoint};
use crate::process::usermode;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, StoppedThread, clock};
use crate::synchronization::{Lock, LockName};

/// What the reaper keeps in a process.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Teardown {
    /// The process whose call or teardown dropped the last handle.
    dropped_by: Option<ObjectId>,
    /// Processes that this one dropped and that are not gone yet.
    drops: u32,
    /// The next process with a teardown to do.
    next: Option<ObjectId>,
}

/// What is left to do. The lock is taken only in a hold of `OBJECTS`, and
/// nothing is taken after it.
struct Work {
    /// The first and the last process with a teardown to do. Each has lost its
    /// last handle and its threads, and its last reference is the reaper's.
    first: Option<ObjectId>,
    last: Option<ObjectId>,
    /// The process that ended last, if it still has new channel ends.
    withdrawn: Option<Withdrawn>,
}

/// An ended process whose new channel ends have lost their rights already, and
/// still have their handles in its table. The table is the list of what is left,
/// however long it is. The process cannot go away before that: if its last handle
/// closes, its last reference is the reaper's, and [`tear_down`] comes later.
#[derive(Clone, Copy)]
struct Withdrawn {
    process: ObjectId,
    /// The first slot of the table to look at. No channel end is before it.
    next: usize,
}

static WORK: Lock<Work> = Lock::new(
    LockName::Reaper,
    Work {
        first: None,
        last: None,
        withdrawn: None,
    },
);

/// Whether the reaper or a device has a step to do.
pub(crate) fn has_work() -> bool {
    let has_teardown = {
        let work = WORK.lock();
        work.first.is_some() || work.withdrawn.is_some()
    };
    has_teardown || scheduler::has_stopped_thread() || device::has_work()
}

/// Runs steps until none is left, or until the tick count has changed between
/// two of them, so that a long teardown lets the user threads run. One step can
/// take longer than a tick: the last release of a changed file writes it to the
/// disk, and an address space frees its page tables and all its mappings. Then
/// every device gets one step. For the kernel thread, with no lock held.
pub(crate) fn run() {
    let start = clock::ticks();
    while step() && clock::ticks() == start {}

    device::run();
}

/// Runs one step, as [`run`] does if the tick count changes during the first one.
#[cfg(feature = "test-limits")]
pub(crate) fn run_one_step() {
    step();
}

/// Runs the reaper and the user threads until the process `id`, which has lost
/// its last handle, is gone. The marked threads need their turn to stop.
pub(crate) fn drive_until_gone(id: ObjectId) {
    // A test hook closes handles of the kernel on the stack of a user thread.
    // The kernel thread does the rest when its turn comes.
    if !scheduler::is_kernel_thread() {
        return;
    }

    while with_objects(|arena, _| arena.get(id).is_ok()) {
        scheduler::kernel_yield();
    }
}

/// One step: at most one reference to release after its hold. Returns whether
/// there was something to do.
fn step() -> bool {
    if let Some(end) = with_objects(|arena, _| release_channel(arena)) {
        end.finish();
        return true;
    }
    if with_objects(|arena, _| reap_thread(arena)) {
        return true;
    }

    let Some(part) = with_objects(|arena, _| tear_down(arena)) else {
        return false;
    };
    // If this was the last handle to a process, that one is linked already.
    part.finish();
    true
}

/// Closes one handle to a new channel end that an ended process had, and drops
/// the reference, with the messages that nobody can receive any more. The rights
/// of the handle are gone already, so nothing here may withdraw them again.
fn release_channel(arena: &mut ObjectArena) -> Option<Released> {
    let Withdrawn { process: id, next } = WORK.lock().withdrawn?;
    let Some((handle, _, end)) = next_channel(arena, id, next) else {
        WORK.lock().withdrawn = None;
        return None;
    };

    WORK.lock().withdrawn = Some(Withdrawn {
        process: id,
        next: usize::from(handle.index()) + 1,
    });
    let closed = process(arena, id).handles.close(handle);
    assert_eq!(closed, Ok(end), "a handle that the walk just found");
    let queue = ipc::take_unread(arena, end);
    Some(release_object(arena, end, queue))
}

/// The first handle to a new channel end in the table of the process `id`, from
/// the slot `start` on.
fn next_channel(
    arena: &mut ObjectArena,
    id: ObjectId,
    start: usize,
) -> Option<(Handle, Rights, ObjectId)> {
    let mut start = start;
    loop {
        let (handle, access, object) = process(arena, id).handles.next_from(start)?;
        if ipc::endpoint(arena, object).is_some_and(Endpoint::is_native) {
            return Some((handle, access.rights, object));
        }
        start = usize::from(handle.index()) + 1;
    }
}

/// Takes one stopped thread off its process, and ends the process with its last
/// thread. One hold, so that every other one finds only handles and live threads
/// behind the references of a process.
fn reap_thread(arena: &mut ObjectArena) -> bool {
    let Some(StoppedThread {
        slot,
        thread,
        process: id,
        end,
    }) = scheduler::take_stopped()
    else {
        return false;
    };
    usermode::free_kernel_stack(slot);
    process::forget_thread(arena, id, (thread, end));

    if process::live_threads(arena, id).is_empty() {
        // It had not ended if this thread left alone.
        process::end(arena, id, ProcessState::Finished(UserReturn::Exited(0)));
        withdraw_channels(arena, id);
        scheduler::wake(core::mem::take(&mut process(arena, id).waiters));
    }
    if arena.references(id) == Ok(1) {
        // Only the reference of this thread is left, so there is no handle.
        enqueue(arena, id);
    } else {
        drop_reference(arena, id);
    }
    true
}

/// Withdraws the rights of all new channel ends in the table of the ended process
/// `id`. Their peers see the loss at once (ADR 0046). The handles and references go
/// in the next steps, before another thread is taken, so one process at a time is
/// in that state.
fn withdraw_channels(arena: &mut ObjectArena, id: ObjectId) {
    let mut first = None;
    let mut start = 0;
    while let Some((handle, rights, end)) = next_channel(arena, id, start) {
        ipc::withdraw_rights(arena, end, rights);
        let slot = usize::from(handle.index());
        first.get_or_insert(slot);
        start = slot + 1;
    }
    let Some(next) = first else {
        return;
    };

    let before = WORK
        .lock()
        .withdrawn
        .replace(Withdrawn { process: id, next });
    assert!(
        before.is_none(),
        "the channel ends of another process are still to be dropped"
    );
}

/// Releases one reference of the first process on the list. `None` if the list
/// is empty.
fn tear_down(arena: &mut ObjectArena) -> Option<Released> {
    let id = WORK.lock().first?;

    if let Some((access, object)) = process(arena, id).handles.close_first() {
        let reference = HandleRef::new(object, access.rights);
        return Some(release_in(arena, reference, Some(id)));
    }
    if let Some(space) = process(arena, id).address_space.take() {
        return Some(release_object(arena, space, None));
    }

    dequeue(arena);
    if process(arena, id).teardown.drops == 0 {
        remove(arena, id);
    }
    Some(Released::NOTHING)
}

/// Frees the object of the process `id`, whose teardown is complete, and
/// settles its link. Now the process is gone.
fn remove(arena: &mut ObjectArena, id: ObjectId) {
    let Ok(Some(Object::Process(gone))) = arena.release(id) else {
        panic!("the reaper does not have the last reference to a process (O7)");
    };
    let [gone] = gone.as_ref();
    scheduler::wake(gone.waiters);

    if let Some(dropper) = gone.teardown.dropped_by {
        let waiting = process(arena, dropper);
        waiting.teardown.drops -= 1;
        // Its own teardown stopped for this process and has only `remove` left.
        if waiting.teardown.drops == 0 && waiting.address_space.is_none() {
            enqueue(arena, dropper);
        }
    }
}

/// Drops a reference of a handle to the process `id`, in the hold that closes
/// the handle. If it was the last handle, the process is killed, and linked to
/// `dropper`. Returns whether it was.
pub(super) fn drop_handle(
    arena: &mut ObjectArena,
    id: ObjectId,
    dropper: Option<ObjectId>,
) -> bool {
    let live = process::live_threads(arena, id).len();
    if arena.references(id) != Ok(live + 1) {
        drop_reference(arena, id);
        return false;
    }

    process::end(arena, id, ProcessState::Killed);
    if let Some(dropper) = dropper {
        link(arena, id, dropper);
    }
    if live == 0 {
        enqueue(arena, id);
    } else {
        drop_reference(arena, id);
    }
    true
}

/// Records that `dropper` is not gone before `id`.
///
/// If the walk along the links from `dropper` meets `id`, there is no link,
/// because it would close a circle. Every process on that walk has lost its last
/// handle, so none of its threads returns from the `close` that would wait.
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

/// Puts the process `id` at the end of the list, with its last reference.
fn enqueue(arena: &mut ObjectArena, id: ObjectId) {
    let last = {
        let mut work = WORK.lock();
        if work.first.is_none() {
            work.first = Some(id);
        }
        work.last.replace(id)
    };
    if let Some(last) = last {
        process(arena, last).teardown.next = Some(id);
    }
}

fn dequeue(arena: &mut ObjectArena) {
    let mut work = WORK.lock();
    if let Some(first) = work.first {
        work.first = process(arena, first).teardown.next.take();
    }
    if work.first.is_none() {
        work.last = None;
    }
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
