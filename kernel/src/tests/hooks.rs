//! Hooks for the cases that change an address space while a system call is
//! between two of its rounds: they do what another thread of the process, or
//! the memory manager, would do at that time.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

#[cfg(any(
    feature = "test-netd",
    feature = "test-services",
    feature = "thread-hooks"
))]
use core::sync::atomic::AtomicBool;
#[cfg(feature = "test-udev-driver")]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicUsize, Ordering};

#[cfg(any(
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "thread-hooks"
))]
use abi::Rights;
use abi::memory::Permissions;
use abi::user;
use alloc::boxed::Box;
use mapping_table::{Afterward, Span};
use object_arena::ObjectId;

use crate::arch::paging::{PageChange, UserAddress};
use crate::memory::Pages;
#[cfg(feature = "thread-hooks")]
use crate::objects::ProcessState;
use crate::objects::address_space::{self, Change, Refused};
#[cfg(debug_assertions)]
use crate::objects::is_held_here;
use crate::objects::with_objects;
#[cfg(any(
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "thread-hooks"
))]
use crate::objects::{self, Object};
#[cfg(any(
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "thread-hooks"
))]
use crate::process;
#[cfg(feature = "thread-hooks")]
use crate::process::UserReturn;
#[cfg(feature = "test-udev-driver")]
use crate::process::usermode::KERNEL_STACK_SLOTS;
#[cfg(any(
    feature = "test-msg-call",
    feature = "test-netd",
    feature = "test-services",
    feature = "thread-hooks"
))]
use crate::scheduler::clock;
use crate::scheduler::{self, Block, ThreadState};
use crate::synchronization::{Lock, LockName};
#[cfg(feature = "thread-hooks")]
use crate::tests::proxy::Proxy;

/// Ticks to give the user threads before a check fails.
#[cfg(feature = "thread-hooks")]
pub(super) const PATIENCE_TICKS: u64 = 2_000;

/// An action for [`after_round`] to run.
struct Hook {
    slot: Option<usize>,
    /// Rounds still to come, with the one that triggers the action.
    rounds: usize,
    action: Box<dyn FnOnce() + Send>,
}

static HOOK: Lock<Option<Hook>> = Lock::new(LockName::Test, None);

/// Rounds of system calls so far.
static ROUNDS: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(
    feature = "test-futex",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-threads",
    feature = "test-udev-reset",
    feature = "test-udev-set",
    feature = "test-timers",
    feature = "test-tickets-negative",
    feature = "test-waitset"
))]
pub(super) fn rounds() -> usize {
    ROUNDS.load(Ordering::Relaxed)
}

/// An action for [`after_look`] to run.
#[cfg(feature = "test-udev-set")]
static IN_LOOK: Lock<Option<Box<dyn FnOnce() + Send>>> = Lock::new(LockName::Test, None);

/// Runs `action` in the next look of a wait at an entry, after it has read the count.
#[cfg(feature = "test-udev-set")]
pub(super) fn arm_look(action: impl FnOnce() + Send + 'static) {
    // The heap comes before a lock of the tests (A6).
    let action: Box<dyn FnOnce() + Send> = Box::new(action);
    let old = IN_LOOK.lock().replace(action);
    drop(old);
}

/// Called by a wait on a set after each look at an entry, with `OBJECTS` held.
#[cfg(feature = "test-udev-set")]
pub(crate) fn after_look() {
    let action = IN_LOOK.lock().take();
    if let Some(action) = action {
        action();
    }
}

/// Runs `action` after the next `rounds` rounds of system calls.
pub(super) fn arm(rounds: usize, action: impl FnOnce() + Send + 'static) {
    arm_hook(None, rounds, action);
}

/// Runs `action` after `rounds` rounds of system calls on the chosen thread.
#[cfg(any(feature = "test-msg", feature = "test-waitset"))]
pub(super) fn arm_for(slot: usize, rounds: usize, action: impl FnOnce() + Send + 'static) {
    arm_hook(Some(slot), rounds, action);
}

fn arm_hook(slot: Option<usize>, rounds: usize, action: impl FnOnce() + Send + 'static) {
    let hook = Hook {
        slot,
        rounds,
        action: Box::new(action),
    };

    // An action that never ran is freed here, after the release of `HOOK`,
    // because the heap comes before it in the lock order (A6).
    let old = HOOK.lock().replace(hook);
    drop(old);
}

/// Called by the copy loop after each round, with no lock held.
pub(crate) fn after_round() {
    ROUNDS.fetch_add(1, Ordering::Relaxed);
    #[cfg(any(feature = "test-netd", feature = "test-services"))]
    HeldThread::hold();
    let due = {
        let mut hook = HOOK.lock();
        if let Some(hook) = hook.as_mut() {
            if hook
                .slot
                .is_some_and(|slot| scheduler::current_slot() != slot)
            {
                return;
            }
            hook.rounds -= 1;
        }
        hook.take_if(|hook| hook.rounds == 0)
    };
    if let Some(hook) = due {
        (hook.action)();
    }
}

#[cfg(any(feature = "test-netd", feature = "test-services"))]
static HELD_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Whether that thread is between two rounds now.
#[cfg(any(feature = "test-netd", feature = "test-services"))]
static IS_HELD: AtomicBool = AtomicBool::new(false);

/// A user thread that stops after each round of its system calls. A drop lets it
/// run again.
#[cfg(any(feature = "test-netd", feature = "test-services"))]
pub(super) struct HeldThread(());

#[cfg(any(feature = "test-netd", feature = "test-services"))]
impl HeldThread {
    /// The thread in `slot` stops after its next round, which can be a while.
    pub(super) fn new(slot: usize) -> Self {
        IS_HELD.store(false, Ordering::Relaxed);
        HELD_SLOT.store(slot, Ordering::Relaxed);
        Self(())
    }

    /// Lets the thread go on until it is after its next round.
    pub(super) fn step(&self) {
        IS_HELD.store(false, Ordering::Relaxed);
        let end = clock::ticks() + 500;
        while !IS_HELD.load(Ordering::Relaxed) {
            assert!(clock::ticks() < end, "the thread makes no call");
            scheduler::kernel_yield();
        }
    }

    /// Stops the current thread if it is the chosen one.
    fn hold() {
        let is_chosen = || HELD_SLOT.load(Ordering::Relaxed) == scheduler::current_slot();
        if !is_chosen() {
            return;
        }

        IS_HELD.store(true, Ordering::Relaxed);
        while is_chosen() && IS_HELD.load(Ordering::Relaxed) {
            scheduler::yield_now();
        }
    }
}

#[cfg(any(feature = "test-netd", feature = "test-services"))]
impl Drop for HeldThread {
    fn drop(&mut self) {
        HELD_SLOT.store(usize::MAX, Ordering::Relaxed);
    }
}

/// Whether a change of a mapping stays between two of its groups.
#[cfg(feature = "thread-hooks")]
static ARE_CHANGES_HELD: AtomicBool = AtomicBool::new(false);

/// Holds the changes that system calls make after their next group.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-threads",
    feature = "test-udev-negative"
))]
pub(super) fn hold_changes() {
    ARE_CHANGES_HELD.store(true, Ordering::Relaxed);
}

/// Lets the held changes go on.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-threads",
    feature = "test-udev-negative"
))]
pub(super) fn release_changes() {
    ARE_CHANGES_HELD.store(false, Ordering::Relaxed);
}

/// Called by a system call between two groups of a change, with no lock held.
#[cfg(feature = "thread-hooks")]
pub(crate) fn between_groups() {
    #[cfg(feature = "test-smp-unmap")]
    super::smp_unmap::confirmation::park_between_groups();
    while ARE_CHANGES_HELD.load(Ordering::Relaxed) {
        scheduler::yield_now();
    }
}

#[cfg(feature = "test-threads")]
static ARE_CREATES_HELD: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-threads")]
static CREATES_WAITING: AtomicUsize = AtomicUsize::new(0);

/// Holds `memory_create` calls after their first group of pages.
#[cfg(feature = "test-threads")]
pub(super) fn hold_creates() {
    CREATES_WAITING.store(0, Ordering::Relaxed);
    ARE_CREATES_HELD.store(true, Ordering::Release);
}

/// Lets held `memory_create` calls finish.
#[cfg(feature = "test-threads")]
pub(super) fn release_creates() {
    ARE_CREATES_HELD.store(false, Ordering::Release);
}

/// How many threads are paused inside `memory_create`.
#[cfg(feature = "test-threads")]
pub(super) fn creates_waiting() -> usize {
    CREATES_WAITING.load(Ordering::Acquire)
}

/// Called by `memory_create` between groups of pages, with no lock held.
#[cfg(feature = "test-threads")]
pub(crate) fn between_creates() {
    if ARE_CREATES_HELD.load(Ordering::Acquire) {
        CREATES_WAITING.fetch_add(1, Ordering::Release);
        while ARE_CREATES_HELD.load(Ordering::Acquire) {
            scheduler::yield_now();
        }
        CREATES_WAITING.fetch_sub(1, Ordering::Release);
    }
}

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MappingPause {
    #[cfg(any(feature = "test-delegate-end", feature = "test-threads"))]
    BetweenGroups,
    #[cfg(any(feature = "test-delegate-end", feature = "test-threads"))]
    GivingAccess,
    #[cfg(feature = "test-delegate-end")]
    AfterUnmapTake,
    BeforeFinish,
}

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
static MAPPING_PAUSE: Lock<Option<(usize, MappingPause)>> = Lock::new(LockName::Test, None);

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
static AT_MAPPING_PAUSE: AtomicBool = AtomicBool::new(false);

/// Pauses the chosen thread at one point in its change, or releases it with `None`.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
pub(super) fn hold_mapping_at(point: Option<(usize, MappingPause)>) {
    AT_MAPPING_PAUSE.store(false, Ordering::Relaxed);
    *MAPPING_PAUSE.lock() = point;
}

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
pub(super) fn mapping_is_held() -> bool {
    AT_MAPPING_PAUSE.load(Ordering::Relaxed)
}

#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-negative",
    feature = "test-threads",
    feature = "test-tickets-negative"
))]
pub(crate) fn pause_mapping(point: MappingPause) {
    let selected = Some((scheduler::current_slot(), point));
    let is_chosen = || *MAPPING_PAUSE.lock() == selected;
    if is_chosen() {
        AT_MAPPING_PAUSE.store(true, Ordering::Relaxed);
        while is_chosen() {
            scheduler::yield_now();
        }
    }
}

/// The ended process whose turns the reaper skips.
#[cfg(feature = "thread-hooks")]
static SKIPPED: Lock<Option<ObjectId>> = Lock::new(LockName::Test, None);

#[cfg(feature = "test-delegate-end")]
static HELD_READ_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);

#[cfg(feature = "test-delegate-end")]
static AT_READ_PAUSE: AtomicBool = AtomicBool::new(false);

/// Holds the thread in `slot` after console `read` enters and before its round,
/// or releases it with `None`.
#[cfg(feature = "test-delegate-end")]
pub(super) fn hold_read(slot: Option<usize>) {
    AT_READ_PAUSE.store(false, Ordering::Release);
    HELD_READ_SLOT.store(slot.unwrap_or(usize::MAX), Ordering::Release);
}

/// Whether the chosen thread is paused after entering console `read`.
#[cfg(feature = "test-delegate-end")]
pub(super) fn read_is_held() -> bool {
    AT_READ_PAUSE.load(Ordering::Acquire)
}

/// Called by console `read` after entry validation and before its round, with no
/// lock held.
#[cfg(feature = "test-delegate-end")]
pub(crate) fn pause_read() {
    let slot = scheduler::current_slot();
    if HELD_READ_SLOT.load(Ordering::Acquire) == slot {
        AT_READ_PAUSE.store(true, Ordering::Release);
        while HELD_READ_SLOT.load(Ordering::Acquire) == slot {
            scheduler::yield_now();
        }
    }
}

/// Makes the reaper skip the turns of the process `id`, or of none.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-last-close",
    feature = "test-stop",
    feature = "test-linux-probe"
))]
pub(super) fn skip_turns(id: Option<ObjectId>) {
    *SKIPPED.lock() = id;
}

/// Asked by the reaper in the turn of the ended process `id`, with `OBJECTS` held.
#[cfg(feature = "thread-hooks")]
pub(crate) fn skips_turn(id: ObjectId) -> bool {
    *SKIPPED.lock() == Some(id)
}

#[cfg(feature = "test-tickets")]
static BEFORE_FAULT_REPORT: Lock<Option<Box<dyn FnOnce() + Send>>> =
    Lock::new(LockName::Test, None);

/// Runs `action` once directly before the next `fault_port::report_event` hold.
#[cfg(feature = "test-tickets")]
pub(super) fn arm_before_fault_report(action: impl FnOnce() + Send + 'static) {
    let action: Box<dyn FnOnce() + Send> = Box::new(action);
    let old = BEFORE_FAULT_REPORT.lock().replace(action);
    drop(old);
}

#[cfg(feature = "test-tickets")]
pub(crate) fn before_fault_report() {
    let action = BEFORE_FAULT_REPORT.lock().take();
    if let Some(action) = action {
        action();
    }
}

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
static HELD_FAULT_EXIT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Holds the thread in `slot` at the exit of `fault_port::report_event` before
/// it reaches `stop_if_marked`, or releases with `None`.
#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(super) fn hold_fault_exit(slot: Option<usize>) {
    HELD_FAULT_EXIT.store(slot.unwrap_or(usize::MAX), Ordering::Release);
}

#[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
pub(crate) fn pause_fault_exit() {
    let slot = scheduler::current_slot();
    while HELD_FAULT_EXIT.load(Ordering::Acquire) == slot {
        scheduler::yield_now();
    }
}

/// Called when the pages of a memory object go. That can free many frames, so
/// it never happens under the object lock (O3). Only a debug build checks it.
pub(crate) fn pages_dropped() {
    #[cfg(debug_assertions)]
    assert!(!is_held_here(), "pages freed under OBJECTS (O3)");
    #[cfg(feature = "test-delegate-smp")]
    super::delegate_smp::pages_dropped();
}

/// The address space of a proxy.
#[derive(Clone, Copy)]
pub(super) struct Space {
    pub(super) id: ObjectId,
    pub(super) root: u64,
}

impl Space {
    pub(super) fn address(self, virt: u64) -> UserAddress {
        UserAddress {
            root: self.root,
            virt,
        }
    }

    /// Changes the page at `page`, and starts the next round of a call that
    /// waits, unless the change is one a waiting call can ignore.
    pub(super) fn change(self, page: u64, change: PageChange) {
        with_objects(|arena, _| address_space::change_user_page(arena, (self.id, page), change))
            .expect("a mapped page");
        match change {
            PageChange::Arrive | PageChange::Protect => {
                self.wake();
            }
            PageChange::Leave | PageChange::Clean => {}
            #[cfg(feature = "test-smp-unmap")]
            PageChange::Widen | PageChange::Execute => {}
        }
    }

    /// Makes a page present at the deadline before any CPU can run the next wait round.
    #[cfg(any(feature = "test-msg-call", feature = "test-threads"))]
    pub(super) fn arrive_at_deadline(self, page: u64, deadline: u64) {
        with_objects(|arena, _| {
            clock::advance_to(deadline);
            address_space::change_user_page(arena, (self.id, page), PageChange::Arrive)
                .expect("the page arrives");
        });
        self.wake();
    }

    /// Wakes the threads that wait in the address space, as a page that arrives
    /// does.
    pub(super) fn wake(self) {
        with_objects(|arena, _| {
            let space = arena.get_mut(self.id).expect("a live address space");
            space.as_address_space().expect("an address space").wake();
        });
    }

    /// Wakes them because no page can be supplied.
    #[cfg(any(
        feature = "test-delegate-negative",
        feature = "test-futex",
        feature = "test-exceptions",
        feature = "test-limits",
        feature = "test-user-copy",
        feature = "test-msg-negative",
        feature = "test-msg-call",
        feature = "test-threads-negative",
        feature = "test-tickets-negative",
        feature = "test-udev-negative",
        feature = "test-udev-set",
        feature = "test-timers",
        feature = "test-waitset"
    ))]
    pub(super) fn refuse(self) {
        with_objects(|arena, _| {
            let space = arena.get_mut(self.id).expect("a live address space");
            let mut space = space.as_address_space().expect("an address space");
            space
                .waiters()
                .drain_batches(|batch| scheduler::refuse_page_places(self.id, batch));
        });
    }

    /// Unmaps the page at `page`.
    pub(super) fn unmap(self, page: u64) {
        self.begin_unmap(page, user::PAGE_SIZE)
            .complete(|| ())
            .expect("unmap");
    }

    /// Begins to unmap a range, which stays marked until the change is
    /// complete.
    pub(super) fn begin_unmap(self, start: u64, length: u64) -> Change {
        let span = Span::new(start, length).expect("whole pages");
        begun(with_objects(|arena, _| {
            address_space::begin_unmap(arena, self.id, (span, Afterward::Free))
        }))
    }

    /// Begins to protect a range, which stays marked until the change is
    /// complete.
    pub(super) fn begin_protect(
        self,
        (start, length): (u64, u64),
        permissions: Permissions,
    ) -> Change {
        let span = Span::new(start, length).expect("whole pages");
        begun(with_objects(|arena, _| {
            address_space::begin_protect(arena, self.id, (span, permissions))
        }))
    }

    /// Whether a change that covers `address` is not finished.
    #[cfg(feature = "thread-hooks")]
    pub(super) fn is_changing(self, address: u64) -> bool {
        with_objects(|arena, _| {
            let Ok(Object::AddressSpace(space)) = arena.get(self.id) else {
                panic!("a held address space");
            };
            space.lock().mappings().change_at(address).is_some()
        })
    }

    /// Maps a new page that starts with `bytes`.
    pub(super) fn map(self, page: u64, bytes: &[u8]) {
        let mut pages = Pages::new(1).expect("a page");
        pages.write(0, bytes).expect("bytes of one page");
        address_space::map_new_object(self.id, page, Permissions::READ_WRITE, pages)
            .expect("map a page");
    }
}

fn begun(result: Result<Change, Refused>) -> Change {
    match result {
        Ok(change) => change,
        Err(Refused::Changing) => panic!("the range is already changing"),
        Err(Refused::Failed(error)) => panic!("change refused: {error:?}"),
    }
}

/// System calls of the thread in each slot so far.
#[cfg(feature = "test-udev-driver")]
static USER_CALLS: [AtomicU64; KERNEL_STACK_SLOTS] =
    [const { AtomicU64::new(0) }; KERNEL_STACK_SLOTS];

/// Called at each system call.
#[cfg(feature = "test-udev-driver")]
pub(crate) fn note_user_call(number: u64) {
    let slot = scheduler::current_slot();
    if let Some(calls) = USER_CALLS.get(slot) {
        calls.fetch_add(1, Ordering::Relaxed);
    }
    if number == abi::syscall::INTERRUPT_WAIT
        && let Some(waits) = INTERRUPT_WAITS.get(slot)
    {
        waits.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(feature = "test-udev-driver")]
static INTERRUPT_WAITS: [AtomicU64; KERNEL_STACK_SLOTS] =
    [const { AtomicU64::new(0) }; KERNEL_STACK_SLOTS];

#[cfg(feature = "test-udev-driver")]
pub(super) fn interrupt_waits(slot: usize) -> u64 {
    INTERRUPT_WAITS
        .get(slot)
        .map_or(0, |waits| waits.load(Ordering::Relaxed))
}

#[cfg(feature = "test-udev-driver")]
pub(super) fn user_calls(slot: usize) -> u64 {
    USER_CALLS
        .get(slot)
        .map_or(0, |calls| calls.load(Ordering::Relaxed))
}

/// Whether the thread in `slot` waits for a page.
pub(super) fn is_waiting(slot: usize) -> bool {
    matches!(
        scheduler::state(slot),
        ThreadState::Blocked(Block::Page | Block::PageUntil(_))
    )
}

/// Gives every user thread that can run a turn, and the reaper none.
#[cfg(feature = "thread-hooks")]
pub(super) fn turn() {
    scheduler::yield_now();
}

/// The most turns before a check of `timers` fails, whose clock stands still.
#[cfg(feature = "thread-hooks")]
const PATIENCE_TURNS: u32 = 100_000;

/// Gives turns, and none to the reaper, until `done` holds. `false` if that
/// takes too long.
#[cfg(feature = "thread-hooks")]
pub(super) fn turns_until(mut done: impl FnMut() -> bool) -> bool {
    let end = clock::ticks() + PATIENCE_TICKS;
    let mut turns = 0;
    while !done() {
        turns += 1;
        let is_long = cfg!(feature = "test-timers") && turns > PATIENCE_TURNS;
        if clock::ticks() > end || is_long {
            return false;
        }
        turn();
    }
    true
}

/// Lets everything run, the reaper too, until `done` holds. `false` if that takes
/// too long.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-delegate-smp",
    feature = "test-delegate-spawn",
    feature = "test-futex",
    feature = "test-last-close",
    feature = "test-smp-files",
    feature = "test-smp-holds",
    feature = "test-threads",
    feature = "test-threads-negative",
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-negative",
    feature = "test-udev-reset",
    feature = "test-cpu-start",
    feature = "test-udev-restart",
    feature = "test-udev-set",
    feature = "test-udev-stop",
    feature = "test-waitset"
))]
pub(super) fn settles(mut done: impl FnMut() -> bool) -> bool {
    let end = clock::ticks() + PATIENCE_TICKS;
    while !done() {
        if clock::ticks() > end {
            return false;
        }
        scheduler::kernel_yield();
    }
    true
}

/// Gives turns until the thread in `slot` is blocked for something that
/// `is_wait` accepts. `false` if that takes too long.
#[cfg(feature = "thread-hooks")]
pub(super) fn waits_in(slot: usize, is_wait: impl Fn(Block) -> bool) -> bool {
    turns_until(|| matches!(scheduler::state(slot), ThreadState::Blocked(block) if is_wait(block)))
}

/// Ends a process as the `exit` of another of its threads would.
#[cfg(feature = "thread-hooks")]
pub(super) fn exit_beside(id: ObjectId, code: u64) {
    with_objects(|arena, _| {
        let reason = ProcessState::Finished(UserReturn::Exited(code));
        process::end(arena, id, reason);
    });
}

/// Drops a handle of a process as a call of its own does, without the wait.
#[cfg(any(
    feature = "test-delegate-end",
    feature = "test-exceptions",
    feature = "test-last-close",
    feature = "test-waitset"
))]
pub(super) fn drop_handle(id: ObjectId, handle: abi::Handle) {
    let released = with_objects(|arena, _| objects::close_process_handle(arena, id, handle));
    released.expect("a live handle").finish();
}

/// Drops a handle of the kernel, without the wait for a process that goes with
/// it.
#[cfg(any(feature = "test-delegate-end", feature = "test-last-close"))]
pub(super) fn drop_kernel_handle(handle: abi::Handle) {
    let released = with_objects(|arena, kernel| objects::close_handle(arena, kernel, handle));
    released.expect("a live handle").finish();
}

/// Whether the thread in `slot` has stopped and can be taken by the reaper.
#[cfg(feature = "thread-hooks")]
pub(super) fn has_stopped(slot: usize) -> bool {
    scheduler::is_reapable(slot)
}

/// How many registrations there are at all objects.
#[cfg(feature = "thread-hooks")]
pub(super) fn registrations() -> u32 {
    with_objects(|arena, _| {
        arena
            .iter()
            .map(|(_, object)| match object {
                Object::Channel(endpoint) => endpoint.waiting(),
                Object::AddressSpace(space) => space.lock().waiting(),
                Object::Process(process) => {
                    let [process] = process.as_ref();
                    process.waiters.len()
                }
                Object::Thread(thread) => {
                    let [thread] = thread.as_ref();
                    thread.waiters.len() + thread.fault_waiters.len()
                }
                Object::Device(device) => device.waiters.len(),
                Object::Interrupt(interrupt) => interrupt.waiters.len(),
                Object::FaultPort(port) => port.waiter_count(),
                Object::Memory(memory) => memory.word_waiters.len(),
                Object::WaitSet(set) => {
                    let [set] = set.as_ref();
                    set.waiters.len()
                }
                Object::Job(job) => {
                    let [job] = job.as_ref();
                    job.waiters.len()
                }
                Object::Console
                | Object::KernelTask
                | Object::Heap
                | Object::File(_)
                | Object::Directory(_)
                | Object::NetDevice(_)
                | Object::MediatedPorts
                | Object::DevicesRoot => 0,
            })
            .sum()
    })
}

/// Runs a program from a file once. That builds the page tables that every
/// address space shares, and lets the file system take the room it keeps.
#[cfg(feature = "thread-hooks")]
pub(super) fn warm_up() {
    let root = objects::boot_handles().expect("boot handles").root;
    let read = u64::from(Rights::READ.bits());
    let (mut p, handles) = Proxy::new(&[(root, Rights::READ)]);
    let root = *handles.first().expect("one handle");
    let file = p.open(root, "bin/hello", read).expect("open");
    let child = p.spawn(file, &[], b"").expect("spawn");
    p.wait(child).expect("wait");
}

/// Everything a process can hold, and the heap without the growing registries
/// that keep the size they grew to (address-space roots and scheduler slabs).
#[cfg(any(feature = "thread-hooks", feature = "test-spawn"))]
pub(super) fn resources() -> (super::Counts, usize) {
    let heap = crate::memory::stats().expect("memory stats").heap_used;
    let retained = crate::memory::root_registry_bytes() + scheduler::slab_backing_bytes();
    #[cfg(all(feature = "job-recount", feature = "thread-hooks"))]
    let retained = retained + with_objects(|arena, _| arena.queue_recount.registry_bytes());
    (super::counts(), heap - retained)
}

#[cfg(any(feature = "test-limits", feature = "test-stop"))]
pub(super) fn resources_and_job() -> (super::Counts, usize, job_accounting::Totals) {
    let (counts, heap) = resources();
    let mut totals = objects::jobs::assert_recount(objects::jobs::PrivateBacking::default());
    let retained = crate::memory::root_registry_bytes()
        + scheduler::slab_backing_bytes()
        + process::usermode::spare_stack_count() * process::usermode::KERNEL_STACK_BYTES;
    totals.committed.memory = totals
        .committed
        .memory
        .checked_sub(retained)
        .expect("retained registry backing fits in committed job totals");
    (counts, heap, totals)
}

/// How many threads are registered in the address spaces.
#[cfg(feature = "test-user-copy")]
pub(super) fn page_waits() -> usize {
    with_objects(|arena, _| {
        arena
            .iter()
            .filter_map(|(_, object)| object.as_address_space().ok())
            .map(|space| space.waiting() as usize)
            .sum()
    })
}

/// Occupies the original arena places while a test uses identities in a later slab.
#[cfg(any(
    feature = "test-limits",
    feature = "test-tickets-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
pub(super) struct LaterSlab(alloc::vec::Vec<ObjectId>);

#[cfg(any(
    feature = "test-limits",
    feature = "test-tickets-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
impl LaterSlab {
    pub(super) fn fill() -> Self {
        Self(with_objects(|arena, _| {
            let mut ids = alloc::vec::Vec::new();
            while let Ok(id) = arena.insert(Object::Heap) {
                if usize::from(id.index()) >= objects::BOOT_OBJECT_SLOTS {
                    objects::drop_reference(arena, id);
                    return ids;
                }
                ids.push(id);
            }
            panic!("a later test slab fits");
        }))
    }
}

#[cfg(any(
    feature = "test-limits",
    feature = "test-tickets-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
impl Drop for LaterSlab {
    fn drop(&mut self) {
        objects::release(&self.0);
    }
}

/// Objects that take the free places in the arena, and every one in the kernel's
/// table.
#[cfg(any(
    feature = "test-delegate-negative",
    feature = "test-limits",
    feature = "test-smp-files",
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
pub(super) struct Fillers {
    handles: alloc::vec::Vec<abi::Handle>,
    ids: alloc::vec::Vec<ObjectId>,
    refused_growth: bool,
}

#[cfg(any(
    feature = "test-delegate-negative",
    feature = "test-limits",
    feature = "test-smp-files",
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
impl Fillers {
    /// Takes every free place.
    #[cfg(any(
        feature = "test-limits",
        feature = "test-smp-files",
        feature = "test-stop",
        feature = "test-threads-negative",
        feature = "test-udev-negative",
        feature = "test-waitset"
    ))]
    pub(super) fn new() -> Self {
        Self::leaving(0)
    }

    /// Leaves `free` places for objects.
    pub(super) fn leaving(free: usize) -> Self {
        let mut handles = alloc::vec::Vec::with_capacity(handle_table::SLAB_SLOTS);
        let mut ids = alloc::vec::Vec::new();
        let refused_growth = with_objects(|arena, kernel| {
            let refused = arena.refuse_growth(true);
            while arena.has_free_slots(free + 1) {
                let id = arena.insert(Object::KernelTask).expect("a free place");
                match kernel.insert(
                    handle_table::Access::new(abi::ObjectKind::Task, Rights::NONE),
                    id,
                ) {
                    Ok(handle) => handles.push(handle),
                    Err(_) => ids.push(id),
                }
            }
            refused
        });
        Self {
            handles,
            ids,
            refused_growth,
        }
    }
}

#[cfg(any(
    feature = "test-delegate-negative",
    feature = "test-limits",
    feature = "test-smp-files",
    feature = "test-mem-program",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
impl Drop for Fillers {
    fn drop(&mut self) {
        for &handle in &self.handles {
            process::close(handle).expect("close");
        }
        objects::release(&self.ids);
        with_objects(|arena, _| {
            arena.refuse_growth(self.refused_growth);
        });
    }
}
