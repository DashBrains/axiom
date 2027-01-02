//! Wait set objects (ADR 0061, W2 to W4). The crate `wait-set` has the entries and
//! their lists. Here are the object, its limits, and its end.
//!
//! - **Owner:** a set belongs to the process that made it, because its entries
//!   name handles of that process. No message can carry one.
//! - **References:** an entry has none. It goes in the hold that takes its handle
//!   out of the table ([`super::take_handle`]), so the object outlives it. A timer
//!   names no object, and goes with the set at the latest.
//! - **The end:** the hold that drops the last handle closes the set and puts it at the
//!   end of the list here. The `close` then takes entries out of the lists of their
//!   objects, [`STEP`] in each hold and the first set first, until its own set is gone.
//!   Each later set has a `close` of its own. If the thread of one has to stop, the
//!   reaper goes on with the list, and the process waits before closing its handles
//!   and before settling while any closed set of its own remains on the list.

use core::sync::atomic::{AtomicUsize, Ordering};

use abi::conditions::Conditions;
use abi::wait_set::{PROCESS_ENTRIES, RIGHTS};
use abi::{AxiomError, Handle, ObjectKind};
use handle_table::Access;
use object_arena::ObjectId;
use wait_set::{Set, Source, Store, Watch, Watchers};

use super::jobs::Record;
use super::reaper::Hint;
use super::wait::{self, CallError, Event};
use super::{Object, ObjectArena, ProcessHandles, arena_error, drop_reference, interrupt_entries};
use crate::arch::SourceSet;
use crate::ipc::calls::allocate_one;
use crate::scheduler::{self, WaitList};
use crate::synchronization::{Lock, LockName};

/// The most entries that all sets together have room for: 528 KiB of the heap.
const ALL_ENTRIES: usize = 8192;
/// The most entries that one hold takes out of a closed set.
pub(super) const STEP: usize = 64;

/// Room for entries that live sets have taken. Changes only in a hold of `OBJECTS`.
static USED_ENTRIES: AtomicUsize = AtomicUsize::new(0);

/// The closed sets with a step to do, in the order in which they were closed, linked
/// through [`WaitSet::next`]. The lock is taken only in a hold of `OBJECTS`, and nothing
/// is taken after it.
struct Closed {
    first: Option<ObjectId>,
    last: Option<ObjectId>,
}

static CLOSED: Lock<Closed> = Lock::new(
    LockName::Reaper,
    Closed {
        first: None,
        last: None,
    },
);

pub(crate) struct WaitSet {
    pub entries: Set,
    /// The sources of its interrupts ([`interrupt_entries`]).
    pub sources: SourceSet,
    /// Threads that wait for an event.
    pub waiters: WaitList,
    /// The next closed set.
    next: Option<ObjectId>,
}

#[cfg(feature = "job-recount")]
impl WaitSet {
    /// Heap bytes of the record and its arrays.
    pub(crate) fn backing_bytes(&self) -> usize {
        size_of_val(self) + entry_backing(self.entries.backing_sizes())
    }
}

/// Heap bytes of the slot and the timer array. The heap rounds each of them.
fn entry_backing(arrays: [usize; 2]) -> usize {
    arrays
        .into_iter()
        .map(|bytes| {
            crate::memory::heap::byte_allocation_size(bytes)
                .unwrap_or_else(|| panic!("the arrays of a wait set have a bounded size"))
        })
        .sum()
}

/// The sets and the watched objects in the arena.
pub(crate) struct Sets<'a>(pub &'a mut ObjectArena);

impl Sets<'_> {
    /// The sources that a thread watches while it waits on the set `id`.
    pub(crate) fn sources(&mut self, id: ObjectId) -> SourceSet {
        set_at(self.0, id).sources
    }
}

impl Store for Sets<'_> {
    fn set(&mut self, id: ObjectId) -> &mut Set {
        &mut set_at(self.0, id).entries
    }

    fn watchers(&mut self, id: ObjectId) -> &mut Watchers {
        watchers_at(self.0, id)
    }

    fn last_unlinked(&mut self, id: ObjectId) {
        if let Some(end) = crate::ipc::endpoint(self.0, id)
            && let Some(mut pair) = end.lock_native()
        {
            pair.here_mut().watched = false;
            end.check_watched(&pair);
        }
    }

    fn wake(&mut self, id: ObjectId) {
        wait::wake(self.0, (id, Event::Set));
    }
}

fn watchers_at(arena: &mut ObjectArena, id: ObjectId) -> &mut Watchers {
    match arena.get_mut(id).ok().and_then(Object::watchers) {
        Some(watchers) => watchers,
        None => panic!("an entry of a wait set names no object (W2)"),
    }
}

pub(super) fn set_at(arena: &mut ObjectArena, id: ObjectId) -> &mut WaitSet {
    let Ok(set) = arena
        .get_mut(id)
        .map_err(arena_error)
        .and_then(Object::as_wait_set_mut)
    else {
        panic!("a wait set that is still in use is gone (W2)");
    };
    set
}

/// Creates a set of the process `owner` with room for `capacity` entries, and
/// returns a handle to it.
///
/// # Errors
///
/// `OutOfMemory` over a limit, and without room on the heap, for the object, or for
/// its handle.
pub(crate) fn create(
    arena: &mut ObjectArena,
    handles: &mut ProcessHandles,
    (owner, capacity): (ObjectId, u16),
) -> Result<Handle, AxiomError> {
    let process = arena.get(owner).map_err(arena_error)?.as_process()?;
    let used = USED_ENTRIES.load(Ordering::Relaxed) + usize::from(capacity);
    let used_here = process.set_entries + capacity;
    if used > ALL_ENTRIES || used_here > PROCESS_ENTRIES || !arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }

    handles.check_room(1)?;
    let job = handles.job();
    let entry_bytes = entry_backing(Set::allocation_sizes(capacity));
    let total_bytes = size_of::<WaitSet>() + entry_bytes;
    let set = arena.ensure_slots(1, |arena| {
        let staged = arena.stage_in((job, total_bytes), || {
            let entries = crate::memory::heap::provision(entry_bytes, || Set::new(owner, capacity))
                .map_err(|_| AxiomError::OutOfMemory)?;
            debug_assert_eq!(entry_backing(entries.backing_sizes()), entry_bytes);
            allocate_one(WaitSet {
                entries,
                sources: SourceSet::EMPTY,
                waiters: WaitList::EMPTY,
                next: None,
            })
        })?;
        if let Err(error) = handles.ensure(arena, 1) {
            staged.discard_in(arena);
            return Err(error);
        }
        Ok(staged.commit(arena))
    })?;
    let id = arena.insert_in(job, Object::WaitSet(set))?;
    let handle = handles
        .insert(Access::new(ObjectKind::WaitSet, RIGHTS), id)
        .inspect_err(|_| drop_reference(arena, id))?;

    arena
        .get_mut(owner)
        .map_err(arena_error)?
        .as_process_mut()?
        .set_entries = used_here;
    USED_ENTRIES.store(used, Ordering::Relaxed);
    Ok(handle)
}

struct DeferredWake<'a> {
    arena: &'a mut ObjectArena,
    wake: Option<ObjectId>,
}

impl Store for DeferredWake<'_> {
    fn set(&mut self, id: ObjectId) -> &mut Set {
        &mut set_at(self.arena, id).entries
    }

    fn watchers(&mut self, id: ObjectId) -> &mut Watchers {
        watchers_at(self.arena, id)
    }

    fn last_unlinked(&mut self, id: ObjectId) {
        Sets(self.arena).last_unlinked(id);
    }

    fn wake(&mut self, id: ObjectId) {
        debug_assert!(self.wake.is_none() || self.wake == Some(id));
        self.wake = Some(id);
    }
}

/// Adds an entry for an object to the set `id` and returns its number. The second part of
/// `armed` says whether one of its conditions holds now. `None` if the set is full.
pub(crate) fn add(arena: &mut ObjectArena, id: ObjectId, armed: (Watch, bool)) -> Option<u64> {
    let (watch, mut holds) = armed;
    let object = watch.object;
    let set = &set_at(arena, id).entries;
    if set.is_full() || set.is_closed() {
        #[cfg(debug_assertions)]
        if let Some(end) = crate::ipc::endpoint(arena, object)
            && let Some(pair) = end.lock_native()
        {
            end.check_watched(&pair);
        }
        return None;
    }

    let owner = crate::ipc::endpoint(arena, object).and_then(|end| end.pair_owner().ok());
    let mut pair = owner.as_ref().map(crate::ipc::PairOwner::lock);
    if let Some(pair) = &mut pair {
        if let Some(end) = crate::ipc::endpoint(arena, object) {
            end.check_watched(pair);
        }
        pair.here_mut().watched = true;
        #[cfg(feature = "test-smp-ipc")]
        assert!(pair.here().watched, "snapshot before watcher flag");
        holds = watch.conditions.is_some_and(|conditions| {
            conditions
                .iter()
                .any(|condition| pair.condition_holds(condition) == Some(true))
        });
    }
    let mut store = DeferredWake { arena, wake: None };
    let number = wait_set::add(&mut store, id, (watch, holds))
        .unwrap_or_else(|| panic!("the set lost its checked slot"));
    let wake = store.wake;
    if let Some(pair) = &pair
        && let Some(end) = crate::ipc::endpoint(arena, object)
    {
        end.check_watched(pair);
    }
    drop(pair);
    if let Some(set) = wake {
        wait::wake(arena, (set, Event::Set));
    }
    interrupt_entries::watch(arena, object);
    Some(number)
}

/// Removes the entry `number` of the set `id`. `false` if there is none.
pub(crate) fn remove(arena: &mut ObjectArena, (id, number): (ObjectId, u64)) -> bool {
    if let Some(Source::Object(watch)) = set_at(arena, id).entries.source(number) {
        interrupt_entries::unwatch(arena, watch.object);
    }
    wait_set::remove(&mut Sets(arena), (id, number))
}

/// Puts the entries that watch one of `conditions` of the object `id` on the ready
/// lists of their sets. An object without a list has no entries.
pub(crate) fn signal(arena: &mut ObjectArena, id: ObjectId, conditions: Conditions) {
    if has_entries(arena, id) {
        wait_set::signal(&mut Sets(arena), id, conditions);
    }
}

/// Removes the entries of the process `owner` for a handle that leaves its table in
/// this hold.
pub(super) fn forget(arena: &mut ObjectArena, owner: ObjectId, (handle, id): (Handle, ObjectId)) {
    if has_entries(arena, id) {
        // An interrupt has no second handle, so its entry goes.
        interrupt_entries::unwatch(arena, id);
        wait_set::forget(&mut Sets(arena), owner, (handle, id));
    }
}

fn has_entries(arena: &mut ObjectArena, id: ObjectId) -> bool {
    let watchers = arena.get_mut(id).ok().and_then(Object::watchers);
    watchers.is_some_and(|watchers| !watchers.is_empty())
}

/// Closes a set whose last handle is about to go, and keeps the reference of that
/// handle for the steps that take it apart. The `close` wakes the threads of the process
/// ([`crate::process::handles_changed`]), so one that waits on the set finds the handle
/// gone. For any other object, and for a set with more handles, nothing happens, and it
/// returns `false`.
pub(super) fn drop_last_handle(arena: &mut ObjectArena, id: ObjectId) -> bool {
    if arena.references(id) != Ok(1) || !matches!(arena.get(id), Ok(Object::WaitSet(_))) {
        return false;
    }

    set_at(arena, id).entries.close();
    enqueue(arena, id);
    true
}

static PENDING: Hint = Hint::new();

/// Puts a set at the end of the list of closed ones.
fn enqueue(arena: &mut ObjectArena, id: ObjectId) {
    let owner = set_at(arena, id).entries.owner();
    if let Ok(process) = arena
        .get_mut(owner)
        .map_err(arena_error)
        .and_then(Object::as_process_mut)
    {
        process.closing_sets += 1;
    }

    let last = {
        let mut closed = CLOSED.lock();
        if closed.first.is_none() {
            closed.first = Some(id);
            PENDING.set();
        }
        closed.last.replace(id)
    };
    if let Some(last) = last {
        set_at(arena, last).next = Some(id);
    }
    scheduler::work_for_kernel_thread();
}

/// Takes the first set off the list. `next` is the one behind it.
fn dequeue(next: Option<ObjectId>) {
    let mut closed = CLOSED.lock();
    closed.first = next;
    if next.is_none() {
        closed.last = None;
        PENDING.clear();
    }
}

/// Closes a set of a process that has ended. Its handles go later.
pub(super) fn close(arena: &mut ObjectArena, id: ObjectId) {
    set_at(arena, id).entries.close();
}

/// Takes at most [`STEP`] entries out of the closed set `id`. Returns whether none is
/// left.
pub(super) fn take_apart(arena: &mut ObjectArena, id: ObjectId) -> bool {
    wait_set::take_apart(&mut Sets(arena), id, STEP)
}

/// Whether a closed set has a step to do.
pub(super) fn has_work() -> bool {
    PENDING.pending()
}

/// What a step has left over. Its memory is freed after the hold (O3).
pub(super) type Remains = Option<Record<WaitSet>>;

/// Does one step for the first closed set. `None` if there is none.
pub(crate) fn step(arena: &mut ObjectArena) -> Option<Remains> {
    let id = CLOSED.lock().first?;
    if !take_apart(arena, id) {
        return Some(None);
    }

    let set = set_at(arena, id);
    dequeue(set.next);
    let (owner, capacity) = (set.entries.owner(), set.entries.capacity());
    USED_ENTRIES.fetch_sub(capacity.into(), Ordering::Relaxed);
    // The process is not settled before its sets are gone.
    if let Ok(process) = arena
        .get_mut(owner)
        .map_err(arena_error)
        .and_then(Object::as_process_mut)
    {
        process.set_entries -= capacity;
        process.closing_sets -= 1;
    }
    match arena.release(id) {
        Ok(Some(Object::WaitSet(mut set))) => {
            let [record] = set.as_mut();
            record.waiters.wake_all();
            Some(Some(set))
        }
        _ => panic!("a closed wait set has another reference (W2)"),
    }
}

/// Frees a closed set's backing and refunds its charge outside `OBJECTS`.
pub(super) fn free_remains(remains: Remains) {
    if let Some(set) = remains {
        #[cfg(feature = "test-jobs-root")]
        crate::tests::jobs_root::before_wait_set_free(&set);
        set.free();
    }
}

/// Checks that the closed wait-set queue names only live closed sets in the arena.
#[cfg(feature = "job-recount")]
pub(super) fn recount_closed(arena: &ObjectArena) {
    let closed = CLOSED.lock();
    let mut current = closed.first;
    let mut last = None;
    let mut seen = 0usize;
    while let Some(id) = current {
        let Ok(Object::WaitSet(set)) = arena.get(id) else {
            panic!("closed wait-set queue names no live wait set");
        };
        let [record] = set.as_ref();
        assert!(
            record.entries.is_closed(),
            "open wait set sits on the closed queue"
        );
        assert_eq!(
            arena.references(id),
            Ok(1),
            "closed wait set on queue must hold its closing reference"
        );
        last = Some(id);
        current = record.next;
        seen += 1;
        assert!(
            seen <= super::OBJECT_LIMIT,
            "cycle in closed wait-set queue"
        );
    }
    assert_eq!(last, closed.last, "closed wait-set queue tail disagrees");
}

/// Takes the closed sets apart, from the first one to the set `id` of the caller. So sets
/// that are closed later do not hold it up.
///
/// # Errors
///
/// [`CallError::Ended`] if the thread is marked. The reaper goes on without it.
pub(crate) fn finish_closed(id: ObjectId) -> Result<(), CallError> {
    let round = |arena: &mut ObjectArena| {
        if arena.get(id).is_err() {
            return None;
        }
        step(arena)
    };

    while let Some(remains) = wait::until(|arena, _| Ok(round(arena)))? {
        free_remains(remains);
    }
    Ok(())
}
