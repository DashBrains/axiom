//! Preemptive round-robin scheduling of user threads and the kernel thread
//! (invariants S1-S7).
//!
//! User thread slots live in nonmoving heap slabs indexed through a static
//! directory; the kernel thread has a dedicated static slot. Every user slot
//! carries a 48-bit generation inside [`ThreadPlace`] so an old claim, mark, or
//! wake never acts on a reused slot. Four intrusive queues (`runnable`, `timed`,
//! `polled`, `stopped`) replace full-table scans on switches and wakes.

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

use abi::AxiomError;
pub(crate) use cpu_state::ThreadPlace;
use cpu_state::{Claims, CpuIndex};
use object_arena::ObjectId;

use crate::arch::user::{self, UserEntry};
use crate::arch::{InterruptSource, PortRanges, SaveArea, SourceSet};
use crate::memory::heap;
use crate::synchronization::{self, Lock, LockName};
use crate::{arch, console, objects};

pub(crate) mod clock;
pub(crate) mod cpu;
#[cfg(feature = "test-cpu-start")]
pub(crate) use cpu::is_secondary_idle;
mod identity;
pub(crate) use identity::{Anchors, CallerIdentity, RunningClaim, running as running_caller};
mod idle;
mod switch;
pub(crate) mod task;
mod wait_list;

use self::identity::Published;
use self::switch::Leave;
#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-serial-input"
))]
pub(crate) use idle::idle_mask;
#[cfg(feature = "test-smp-ipc")]
pub(crate) use idle::nudge_kernel_thread;
#[cfg(any(feature = "test-futex", feature = "test-smp-ipc"))]
pub(crate) use idle::run_ready;
pub(crate) use idle::secondary_wait;
pub(crate) use idle::{kernel_wait, wake_one_cpu, work_for_kernel_thread};
pub(crate) use idle::{kernel_wait_for_disk, work_while_waiting};
pub(crate) use wait_list::{WaitLink, WaitList};

pub(crate) const SLAB_THREADS: usize = 16;
pub(crate) const USER_THREADS: usize = 1024;
const MAX_SLABS: usize = USER_THREADS / SLAB_THREADS;
const KERNEL_THREAD: usize = USER_THREADS;
const _: () = assert!(USER_THREADS.is_multiple_of(SLAB_THREADS) && MAX_SLABS <= u64::BITS as usize);
const _: () = assert!(SLAB_THREADS <= u16::BITS as usize);

const NONE_NODE: u16 = u16::MAX;
const PROMOTE_LIMIT: usize = 64;

/// Why a thread is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Block {
    Input,
    Until(u64),
    Message {
        deadline: u64,
    },
    Page,
    PageUntil(u64),
    Process {
        deadline: u64,
    },
    Thread {
        deadline: u64,
    },
    FaultPort {
        deadline: u64,
    },
    Device {
        deadline: u64,
    },
    Interrupt {
        source: InterruptSource,
        seen: u64,
        deadline: u64,
    },
    Set {
        deadline: u64,
        sources: SourceSet,
    },
    Word {
        deadline: u64,
    },
    Turn,
    CleanupTurn {
        place: ThreadPlace,
    },
}

impl Block {
    pub(crate) const fn page(deadline: u64) -> Self {
        if deadline == u64::MAX {
            Self::Page
        } else {
            Self::PageUntil(deadline)
        }
    }

    fn holds(self) -> bool {
        match self {
            Self::Input => console::input_available(),
            Self::Interrupt {
                source,
                seen,
                deadline,
            } => source.deliveries() > seen || clock::ticks() >= deadline,
            Self::Set { deadline, sources } => sources.has_signal() || clock::ticks() >= deadline,
            Self::Until(deadline)
            | Self::Message { deadline }
            | Self::Process { deadline }
            | Self::PageUntil(deadline)
            | Self::Thread { deadline }
            | Self::FaultPort { deadline }
            | Self::Device { deadline }
            | Self::Word { deadline } => clock::ticks() >= deadline,
            Self::CleanupTurn { place } => crate::filesystem::turn::owns_disk(place),
            Self::Page | Self::Turn => false,
        }
    }

    fn is_polled(self) -> bool {
        match self {
            Self::Input | Self::Interrupt { .. } => true,
            Self::Set { sources, .. } => sources != SourceSet::EMPTY,
            Self::Until(_)
            | Self::Message { .. }
            | Self::Page
            | Self::PageUntil(_)
            | Self::Process { .. }
            | Self::Thread { .. }
            | Self::FaultPort { .. }
            | Self::Device { .. }
            | Self::Word { .. }
            | Self::Turn
            | Self::CleanupTurn { .. } => false,
        }
    }

    const fn deadline(self) -> Option<u64> {
        let deadline = match self {
            Self::Until(d)
            | Self::Message { deadline: d }
            | Self::PageUntil(d)
            | Self::Process { deadline: d }
            | Self::Thread { deadline: d }
            | Self::FaultPort { deadline: d }
            | Self::Device { deadline: d }
            | Self::Interrupt { deadline: d, .. }
            | Self::Set { deadline: d, .. }
            | Self::Word { deadline: d } => d,
            Self::Input | Self::Page | Self::Turn | Self::CleanupTurn { .. } => u64::MAX,
        };
        if deadline == u64::MAX {
            None
        } else {
            Some(deadline)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadState {
    Free,
    Runnable,
    Running,
    Blocked(Block),
    /// Has left its kernel stack for good. The reaper frees the slot (S4).
    Stopped(ThreadEnd),
}

/// How a thread ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadEnd {
    Exited(u64),
    Faulted,
    WithProcess,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PageWait {
    None,
    Until { space: ObjectId, deadline: u64 },
    Refused,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueKind {
    None,
    Runnable,
    Timed,
    Polled,
    Stopped,
}

#[derive(Clone, Copy)]
struct QueueLink {
    kind: QueueKind,
    prev: u16,
    next: u16,
}

impl QueueLink {
    const EMPTY: Self = Self {
        kind: QueueKind::None,
        prev: NONE_NODE,
        next: NONE_NODE,
    };
}

/// Mutable per-slot state guarded solely by `SCHEDULER`.
struct SlotInner {
    generation: u64,
    pub(super) state: ThreadState,
    page_wait: PageWait,
    pub(super) mark: Option<ThreadEnd>,
    ports: PortRanges,
    #[cfg(feature = "smp-user-hooks")]
    pub(super) placement: Option<CpuIndex>,
    queue: QueueLink,
}

impl SlotInner {
    const fn free(generation: u64) -> Self {
        Self {
            generation,
            state: ThreadState::Free,
            page_wait: PageWait::None,
            mark: None,
            ports: [None; 8],
            #[cfg(feature = "smp-user-hooks")]
            placement: None,
            queue: QueueLink::EMPTY,
        }
    }

    pub(super) fn is_over(&self, slot: &ThreadSlot, block: Block) -> bool {
        if matches!(block, Block::CleanupTurn { .. }) {
            return block.holds();
        }
        slot.woken.load(Ordering::Relaxed) || self.mark.is_some() || block.holds()
    }

    pub(super) fn can_run(&self, slot: &ThreadSlot) -> bool {
        match self.state {
            ThreadState::Runnable => true,
            ThreadState::Blocked(block) => self.is_over(slot, block),
            ThreadState::Free | ThreadState::Running | ThreadState::Stopped(_) => false,
        }
    }

    fn place(&self, index: usize) -> ThreadPlace {
        let index = u16::try_from(index).unwrap_or_else(|_| panic!("user slot fits u16"));
        ThreadPlace::new(index, self.generation)
    }
}

/// Nonmoving per-thread scheduler record. No code ever forms `&mut ThreadSlot`:
/// `inner` is accessed solely under `SCHEDULER`, `caller` under `SCHEDULER` or a
/// CPU claim, and atomic fields / `save_area` lock-free by the claiming CPU or IRQ.
struct ThreadSlot {
    save_area: SaveArea,
    context: AtomicU64,
    stack_top: AtomicU64,
    ticks_charged: AtomicU64,
    #[cfg(feature = "qemu-test")]
    switch_ins: AtomicU64,
    marks: AtomicU8,
    // The claimant can clear this under its readiness owner. Remote writers
    // validate the generation and publish under SCHEDULER.
    woken: AtomicBool,
    foreign: AtomicBool,
    port_hint: AtomicU32,
    caller: Published,
    private_word: objects::word::PrivateWord,
    wait_links: [UnsafeCell<WaitLink>; abi::channel::MAX_WAIT],
    inner: UnsafeCell<SlotInner>,
}

// SAFETY: `inner` is accessed exclusively while holding `SCHEDULER`; `wait_links`
// cells are accessed exclusively under the owning lock of the `WaitList` each link
// is registered in (and checked after the thread is stopped and unclaimed); `caller`
// is synchronized by `Published`; all other fields are atomic or `SaveArea`.
unsafe impl Sync for ThreadSlot {}

type ThreadSlab = [ThreadSlot; SLAB_THREADS];

/// Staged scheduler slab ready to publish without allocating.
pub(crate) struct Slab(Box<ThreadSlab>);

impl Slab {
    pub(crate) const BYTES: usize = size_of::<ThreadSlab>();
}

/// Scheduler slot backing reserved with each user thread.
pub(crate) const THREAD_SLOT_BYTES: usize = size_of::<ThreadSlot>();

/// Dedicated static slot for the boot kernel thread.
struct KernelSlot {
    context: AtomicU64,
    ticks_charged: AtomicU64,
    #[cfg(feature = "qemu-test")]
    switch_ins: AtomicU64,
    wait_link: UnsafeCell<WaitLink>,
    walk_cursor: UnsafeCell<WaitLink>,
    reaper_disk: UnsafeCell<WaitLink>,
}

// SAFETY: `wait_link` and `reaper_disk` are accessed under `OBJECTS` for disk turns;
// `walk_cursor` is accessed exclusively under the owning lock of the `WaitList`
// the kernel thread is walking.
unsafe impl Sync for KernelSlot {}

static KERNEL_SLOT: KernelSlot = KernelSlot {
    context: AtomicU64::new(0),
    ticks_charged: AtomicU64::new(0),
    #[cfg(feature = "qemu-test")]
    switch_ins: AtomicU64::new(0),
    wait_link: UnsafeCell::new(WaitLink::EMPTY),
    walk_cursor: UnsafeCell::new(WaitLink::EMPTY),
    reaper_disk: UnsafeCell::new(WaitLink::EMPTY),
};

static SLABS: [AtomicPtr<ThreadSlab>; MAX_SLABS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_SLABS];

/// Lock-free hint for `has_stopped_thread`. Written solely under `SCHEDULER`.
static HAS_STOPPED: AtomicBool = AtomicBool::new(false);

const IS_MARKED: u8 = 1 << 0;
const REPORT_REQUESTED: u8 = 1 << 1;

#[inline(always)]
fn slot_ref(index: usize) -> Option<&'static ThreadSlot> {
    let slab_ptr = SLABS.get(index >> 4)?.load(Ordering::Acquire);
    if slab_ptr.is_null() {
        return None;
    }
    // SAFETY: slabs are published with Release and remain installed permanently.
    let slab = unsafe { &*slab_ptr };
    slab.get(index & (SLAB_THREADS - 1))
}

#[inline(always)]
fn kernel_slot() -> &'static KernelSlot {
    &KERNEL_SLOT
}

/// Intrusive doubly-linked list over user slot indices and `KERNEL_NODE`.
#[derive(Clone, Copy)]
struct SlotList {
    head: u16,
    tail: u16,
}

impl SlotList {
    const EMPTY: Self = Self {
        head: NONE_NODE,
        tail: NONE_NODE,
    };

    const fn is_empty(&self) -> bool {
        self.head == NONE_NODE
    }
}

struct Scheduler {
    installed_slabs: usize,
    allocated_slots: usize,
    live_slots: usize,
    free_slabs: u64,
    free_slots: [u16; MAX_SLABS],
    claims: Claims,
    kernel_root: u64,
    boot_turns: usize,
    kernel_left_tick: u64,
    runnable: SlotList,
    timed: SlotList,
    earliest_deadline: u64,
    polled: SlotList,
    polled_seen_epoch: u64,
    polled_earliest_deadline: u64,
    stopped: SlotList,
}

static SCHEDULER: Lock<Scheduler> = Lock::new(
    LockName::Scheduler,
    Scheduler {
        installed_slabs: 0,
        allocated_slots: 0,
        live_slots: 0,
        free_slabs: 0,
        free_slots: [0; MAX_SLABS],
        claims: Claims::new(ThreadPlace::KERNEL),
        kernel_root: 0,
        boot_turns: 0,
        kernel_left_tick: 0,
        runnable: SlotList::EMPTY,
        timed: SlotList::EMPTY,
        earliest_deadline: u64::MAX,
        polled: SlotList::EMPTY,
        polled_seen_epoch: 0,
        polled_earliest_deadline: u64::MAX,
        stopped: SlotList::EMPTY,
    },
);

/// Monotonic counter raised by every polled signal producer (console input and
/// interrupt sources).
///
/// Ordering protocol:
/// 1. Every producer first stores its own state with Release (console ring
///    `HEAD`, source `DELIVERIES`, and `SIGNALS` bit) and then raises this
///    counter with Release via [`signal_polled_source`].
/// 2. Under `SCHEDULER`, [`Scheduler::promote_ready_waiters`] loads this
///    counter with Acquire before walking `polled`, and stores that pre-walk
///    value into `polled_seen_epoch` only under `SCHEDULER` after the walk.
///    Any signal raised during or after the walk raises the counter above the
///    saved value so the next switch walks `polled` again.
/// 3. Parking checks `is_over` directly under `SCHEDULER` (bypassing
///    `polled_seen_epoch`), and `switch::finish` checks `can_run` directly
///    after dropping a thread's leaving claim. A ready waiter that was still
///    claimed by another CPU during a walk is therefore picked up by `finish`.
static POLLED_EPOCH: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "test-smp-ipc")]
static POLLED_WALKS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Records that a polled signal producer published new state.
#[inline]
pub(crate) fn signal_polled_source() {
    POLLED_EPOCH.fetch_add(1, Ordering::Release);
}

#[cfg(feature = "test-jobs-root")]
static REFUSE_SLAB_ALLOC: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-jobs-root")]
static SLAB_ALLOC_REFUSALS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

impl Scheduler {
    /// Mutable access to a known nonmoving user slot's scheduler-owned fields.
    #[inline(always)]
    pub(super) fn slot_inner_mut(&mut self, slot: &'static ThreadSlot) -> &mut SlotInner {
        // SAFETY: `&mut Scheduler` holds `SCHEDULER` exclusively; no other code touches `inner`.
        unsafe { &mut *slot.inner.get() }
    }

    #[inline(always)]
    fn slot(&self, index: usize) -> Option<&'static ThreadSlot> {
        let slab_ptr = SLABS.get(index >> 4)?.load(Ordering::Relaxed);
        if slab_ptr.is_null() {
            return None;
        }
        // SAFETY: `SCHEDULER` makes published, permanently installed slabs visible.
        unsafe { (&*slab_ptr).get(index & (SLAB_THREADS - 1)) }
    }

    #[inline(always)]
    pub(super) fn inner_mut(&mut self, index: usize) -> Option<&mut SlotInner> {
        Some(self.slot_inner_mut(self.slot(index)?))
    }

    #[inline(always)]
    fn view(&self, index: usize) -> Option<(&SlotInner, &'static ThreadSlot)> {
        let slot = self.slot(index)?;
        // SAFETY: `&self` holds `SCHEDULER`; no mutable reference to `inner` exists.
        Some((unsafe { &*slot.inner.get() }, slot))
    }

    #[inline(always)]
    pub(super) fn inner(&self, index: usize) -> Option<&SlotInner> {
        self.view(index).map(|(inner, _)| inner)
    }

    #[inline]
    fn slot_for_place(&self, place: ThreadPlace) -> Option<&'static ThreadSlot> {
        if !place.is_user() {
            return None;
        }
        let (inner, slot) = self.view(place.index())?;
        (inner.generation == place.generation()).then_some(slot)
    }

    #[inline]
    pub(super) fn inner_for_place_mut(&mut self, place: ThreadPlace) -> Option<&mut SlotInner> {
        Some(self.slot_inner_mut(self.slot_for_place(place)?))
    }

    #[inline(always)]
    fn queue_link(&self, node: u16) -> QueueLink {
        self.inner(usize::from(node))
            .unwrap_or_else(|| panic!("queue node {node} has no slab"))
            .queue
    }

    #[inline(always)]
    fn queue_link_mut(&mut self, node: u16) -> &mut QueueLink {
        &mut self
            .inner_mut(usize::from(node))
            .unwrap_or_else(|| panic!("queue node {node} has no slab"))
            .queue
    }

    fn list_mut(&mut self, kind: QueueKind) -> &mut SlotList {
        match kind {
            QueueKind::Runnable => &mut self.runnable,
            QueueKind::Timed => &mut self.timed,
            QueueKind::Polled => &mut self.polled,
            QueueKind::Stopped => &mut self.stopped,
            QueueKind::None => panic!("QueueKind::None has no list"),
        }
    }

    pub(super) fn unlink(&mut self, node: u16) {
        let link = self.queue_link(node);
        if link.kind == QueueKind::None {
            return;
        }
        if link.prev != NONE_NODE {
            self.queue_link_mut(link.prev).next = link.next;
        } else {
            self.list_mut(link.kind).head = link.next;
        }
        if link.next != NONE_NODE {
            self.queue_link_mut(link.next).prev = link.prev;
        } else {
            self.list_mut(link.kind).tail = link.prev;
        }
        *self.queue_link_mut(node) = QueueLink::EMPTY;
        if link.kind == QueueKind::Timed && self.timed.is_empty() {
            self.earliest_deadline = u64::MAX;
        } else if link.kind == QueueKind::Polled && self.polled.is_empty() {
            self.polled_earliest_deadline = u64::MAX;
        }
    }

    pub(super) fn push_back(&mut self, kind: QueueKind, node: u16) {
        let current = self.queue_link(node).kind;
        if current == kind {
            return;
        }
        if current != QueueKind::None {
            self.unlink(node);
        }
        let tail = self.list_mut(kind).tail;
        if tail != NONE_NODE {
            self.queue_link_mut(tail).next = node;
        } else {
            self.list_mut(kind).head = node;
        }
        self.list_mut(kind).tail = node;
        *self.queue_link_mut(node) = QueueLink {
            kind,
            prev: tail,
            next: NONE_NODE,
        };
    }

    pub(super) fn pop_front(&mut self, kind: QueueKind) -> Option<u16> {
        let head = self.list_mut(kind).head;
        if head == NONE_NODE {
            return None;
        }
        self.unlink(head);
        Some(head)
    }

    pub(super) fn enqueue_blocked(&mut self, index: usize, block: Block) {
        let node = u16::try_from(index).unwrap_or_else(|_| panic!("user slot fits u16"));
        if block.is_polled() {
            self.push_back(QueueKind::Polled, node);
            if let Some(deadline) = block.deadline()
                && deadline < self.polled_earliest_deadline
            {
                self.polled_earliest_deadline = deadline;
            }
        } else if let Some(deadline) = block.deadline() {
            self.push_back(QueueKind::Timed, node);
            if deadline < self.earliest_deadline {
                self.earliest_deadline = deadline;
            }
        }
    }

    /// A waiter whose deadline has passed stays in its queue only while a CPU still
    /// leaves it. `switch::finish` promotes that one, so its deadline asks for no walk.
    ///
    /// Caps promotions per hold to [`PROMOTE_LIMIT`] so a switch stays well under the
    /// hold limit even with 1,024 ready waiters; when capped, the seen epoch / earliest
    /// deadline stays unadvanced so the next switch resumes without a new signal or tick.
    pub(super) fn promote_ready_waiters(&mut self) {
        let mut promoted = 0;

        if !self.polled.is_empty() {
            let epoch = POLLED_EPOCH.load(Ordering::Acquire);
            let now = clock::ticks();
            if epoch != self.polled_seen_epoch || now >= self.polled_earliest_deadline {
                #[cfg(feature = "test-smp-ipc")]
                POLLED_WALKS.fetch_add(1, Ordering::Relaxed);
                let mut next_earliest = u64::MAX;
                let mut cursor = self.polled.head;
                while cursor != NONE_NODE && promoted < PROMOTE_LIMIT {
                    let next = self.queue_link(cursor).next;
                    let index = usize::from(cursor);
                    let (ready, deadline) = match self.view(index) {
                        Some((inner, slot)) => (
                            inner.can_run(slot) && self.claims.holder_at_index(index).is_none(),
                            match inner.state {
                                ThreadState::Blocked(b) => b.deadline().unwrap_or(u64::MAX),
                                ThreadState::Free
                                | ThreadState::Runnable
                                | ThreadState::Running
                                | ThreadState::Stopped(_) => u64::MAX,
                            },
                        ),
                        None => (false, u64::MAX),
                    };
                    if ready {
                        self.push_back(QueueKind::Runnable, cursor);
                        promoted += 1;
                    } else if deadline > now && deadline < next_earliest {
                        next_earliest = deadline;
                    }
                    cursor = next;
                }
                #[cfg(feature = "test-smp-ipc")]
                crate::tests::smp_ipc::on_polled_walk();
                if cursor == NONE_NODE {
                    self.polled_seen_epoch = epoch;
                    self.polled_earliest_deadline = next_earliest;
                } else if now >= self.polled_earliest_deadline {
                    self.polled_earliest_deadline = now;
                }
            }
        }

        if !self.timed.is_empty() && promoted < PROMOTE_LIMIT {
            let now = clock::ticks();
            if now >= self.earliest_deadline {
                let mut next_earliest = u64::MAX;
                let mut cursor = self.timed.head;
                while cursor != NONE_NODE && promoted < PROMOTE_LIMIT {
                    let next = self.queue_link(cursor).next;
                    let index = usize::from(cursor);
                    let (ready, deadline) = match self.view(index) {
                        Some((inner, slot)) => (
                            inner.can_run(slot) && self.claims.holder_at_index(index).is_none(),
                            match inner.state {
                                ThreadState::Blocked(b) => b.deadline().unwrap_or(u64::MAX),
                                ThreadState::Free
                                | ThreadState::Runnable
                                | ThreadState::Running
                                | ThreadState::Stopped(_) => u64::MAX,
                            },
                        ),
                        None => (false, u64::MAX),
                    };
                    if ready {
                        self.push_back(QueueKind::Runnable, cursor);
                        promoted += 1;
                    } else if deadline > now && deadline < next_earliest {
                        next_earliest = deadline;
                    }
                    cursor = next;
                }
                self.earliest_deadline = if cursor == NONE_NODE {
                    next_earliest
                } else {
                    now
                };
            }
        }
    }

    #[inline]
    fn first_runnable(&mut self, _cpu: CpuIndex) -> Option<ThreadPlace> {
        let mut cursor = self.runnable.head;
        while cursor != NONE_NODE {
            let index = usize::from(cursor);
            let Some((inner, slot)) = self.view(index) else {
                break;
            };
            let next = inner.queue.next;
            let can_run = inner.can_run(slot);
            let state = inner.state;
            let place = inner.place(index);
            #[cfg(feature = "smp-user-hooks")]
            let wrong_cpu = inner.placement.is_some_and(|target| target != _cpu);
            if !can_run {
                // Another consumer cleared the polled condition before this waiter ran.
                // Return it to its blocked queue with its deadline intact.
                self.unlink(cursor);
                if let ThreadState::Blocked(block) = state {
                    self.enqueue_blocked(index, block);
                }
                cursor = next;
                continue;
            }
            #[cfg(feature = "smp-user-hooks")]
            if wrong_cpu {
                cursor = next;
                continue;
            }
            if self.claims.holder_at_index(index).is_none() {
                return Some(place);
            }
            cursor = next;
        }
        None
    }

    #[cfg(feature = "test-smp-ipc")]
    fn runnable_candidates(&self, _cpu: CpuIndex) -> impl Iterator<Item = ThreadPlace> + '_ {
        let mut cursor = self.runnable.head;
        core::iter::from_fn(move || {
            while cursor != NONE_NODE {
                let index = usize::from(cursor);
                let Some((inner, slot)) = self.view(index) else {
                    break;
                };
                cursor = inner.queue.next;
                #[cfg(feature = "smp-user-hooks")]
                if inner.placement.is_some_and(|target| target != _cpu) {
                    continue;
                }
                if inner.can_run(slot) {
                    return Some(inner.place(index));
                }
            }
            None
        })
    }

    #[inline]
    fn should_run_kernel(&self) -> bool {
        self.runnable.is_empty()
            || self.boot_turns >= self.live_slots
            || clock::ticks() != self.kernel_left_tick
            || HAS_STOPPED.load(Ordering::Relaxed)
    }

    /// Whether `place` still named the thread in its slot, and whether it was
    /// newly promoted onto `runnable` (needing an idle-CPU wake).
    fn wake_exact(
        &mut self,
        place: ThreadPlace,
        before_wake: &mut impl FnMut(&mut SlotInner) -> bool,
    ) -> (bool, bool) {
        let index = place.index();
        let Some(slot) = self.slot_for_place(place) else {
            return (false, false);
        };
        let inner = self.slot_inner_mut(slot);
        if !before_wake(inner) {
            return (false, false);
        }
        slot.woken.store(true, Ordering::Relaxed);
        let prev_kind = inner.queue.kind;
        if prev_kind == QueueKind::Runnable {
            return (true, false);
        }
        let blocked = matches!(inner.state, ThreadState::Blocked(_));
        let ready = blocked && inner.can_run(slot);
        if !ready || self.claims.holder_at_index(index).is_some() {
            return (true, true);
        }
        let node = Self::node_of(place);
        if prev_kind == QueueKind::None {
            let tail = self.runnable.tail;
            if tail != NONE_NODE {
                self.queue_link_mut(tail).next = node;
            } else {
                self.runnable.head = node;
            }
            self.runnable.tail = node;
            if let Some(inner) = self.inner_mut(index) {
                inner.queue = QueueLink {
                    kind: QueueKind::Runnable,
                    prev: tail,
                    next: NONE_NODE,
                };
            }
        } else {
            self.push_back(QueueKind::Runnable, node);
        }
        (true, true)
    }

    #[inline(always)]
    fn node_of(place: ThreadPlace) -> u16 {
        u16::try_from(place.index()).unwrap_or_else(|_| panic!("user slot fits u16"))
    }

    fn slab_has_room(&self) -> bool {
        self.free_slabs != 0 || self.installed_slabs < MAX_SLABS
    }
}

/// Initializes a single `ThreadSlot` directly in heap memory without building
/// a full slab or `SaveArea` copy on the kernel stack.
///
/// # Safety
///
/// `slot` must point to valid, writable, properly aligned uninitialized memory for `ThreadSlot`.
unsafe fn init_slot_in_place(slot: *mut ThreadSlot) {
    // SAFETY: `slot` points to valid uninitialized `ThreadSlot` storage.
    let save_area = unsafe { &raw mut (*slot).save_area };
    // SAFETY: `SaveArea` consists solely of `AtomicU64` words whose zero state matches `SaveArea::new()`.
    unsafe { ptr::write_bytes(save_area, 0, 1) };

    macro_rules! init_field {
        ($field:ident, $value:expr) => {{
            // SAFETY: `slot` points to valid uninitialized `ThreadSlot` storage.
            let target = unsafe { &raw mut (*slot).$field };
            // SAFETY: `target` is valid, properly aligned, and exclusively owned here.
            unsafe { ptr::write(target, $value) };
        }};
    }
    init_field!(context, AtomicU64::new(0));
    init_field!(stack_top, AtomicU64::new(0));
    init_field!(ticks_charged, AtomicU64::new(0));
    #[cfg(feature = "qemu-test")]
    init_field!(switch_ins, AtomicU64::new(0));
    init_field!(marks, AtomicU8::new(0));
    init_field!(woken, AtomicBool::new(false));
    init_field!(foreign, AtomicBool::new(false));
    init_field!(port_hint, AtomicU32::new(0));
    init_field!(caller, Published::new());
    init_field!(private_word, objects::word::PrivateWord::new());
    init_field!(
        wait_links,
        [const { UnsafeCell::new(WaitLink::EMPTY) }; abi::channel::MAX_WAIT]
    );
    init_field!(inner, UnsafeCell::new(SlotInner::free(1)));
}

pub(super) fn wait_link_cell(slot: usize, link: usize) -> &'static UnsafeCell<WaitLink> {
    slot_ref(slot)
        .and_then(|entry| entry.wait_links.get(link))
        .unwrap_or_else(|| panic!("wait link ({slot}, {link}) is out of range"))
}

/// The record of a place retained by the current claim or by a Space waiter
/// list under its lock.
pub(crate) fn private_word(place: ThreadPlace) -> &'static objects::word::PrivateWord {
    &slot_ref(place.index())
        .unwrap_or_else(|| panic!("private word wait names a missing slot"))
        .private_word
}

#[cold]
#[inline(never)]
pub(super) fn kernel_wait_link_cell() -> &'static UnsafeCell<WaitLink> {
    &KERNEL_SLOT.wait_link
}

pub(crate) use wait_list::REAPER as REAPER_DISK;

fn reaper_disk_link_cell() -> &'static UnsafeCell<WaitLink> {
    &KERNEL_SLOT.reaper_disk
}

#[cold]
#[inline(never)]
pub(super) fn kernel_walk_cursor_cell() -> &'static UnsafeCell<WaitLink> {
    &KERNEL_SLOT.walk_cursor
}

fn assert_links_unlinked(slot: &ThreadSlot) {
    for link in &slot.wait_links {
        // SAFETY: `slot` is stopped and unclaimed (or unstarted), and a thread
        // withdraws every registration under its owner's lock before stopping,
        // so no `WaitList` holds or walks any link of this slot.
        let linked = unsafe { (*link.get()).is_linked() };
        assert!(!linked, "a thread ended with a WaitLink still linked (S6)");
    }
}

/// Allocates and initializes one scheduler slab in place on the heap, outside `SCHEDULER`.
#[inline(never)]
pub(crate) fn stage_slab() -> Result<Slab, AxiomError> {
    #[cfg(feature = "test-jobs-root")]
    if REFUSE_SLAB_ALLOC.load(Ordering::Relaxed) {
        SLAB_ALLOC_REFUSALS.fetch_add(1, Ordering::Relaxed);
        return Err(AxiomError::OutOfMemory);
    }
    let mut raw: Box<MaybeUninit<ThreadSlab>> =
        heap::provision(Slab::BYTES, Box::try_new_uninit).map_err(|_| AxiomError::OutOfMemory)?;
    let base = raw.as_mut_ptr().cast::<ThreadSlot>();
    for index in 0..SLAB_THREADS {
        // SAFETY: `index < SLAB_THREADS` stays within the uninitialized slab array.
        let slot = unsafe { base.add(index) };
        // SAFETY: `slot` points to valid uninitialized `ThreadSlot` storage inside `raw`.
        unsafe { init_slot_in_place(slot) };
    }
    // SAFETY: all `SLAB_THREADS` elements were initialized above.
    Ok(Slab(unsafe { raw.assume_init() }))
}

/// Publishes a staged slab into the next empty directory entry under `SCHEDULER`.
/// Returns `Err(slab)` if the cap is reached or another CPU already filled every slot;
/// the caller drops `slab` outside `SCHEDULER`.
pub(crate) fn publish_slab(slab: Slab) -> Result<(), Slab> {
    let mut scheduler = SCHEDULER.lock();
    let index = scheduler.installed_slabs;
    if index >= MAX_SLABS {
        return Err(slab);
    }
    let Some(entry) = SLABS.get(index) else {
        return Err(slab);
    };
    let Some(mask) = scheduler.free_slots.get_mut(index) else {
        return Err(slab);
    };
    let raw = Box::into_raw(slab.0);
    entry.store(raw, Ordering::Release);
    *mask = u16::MAX >> (u16::BITS as usize - SLAB_THREADS);
    scheduler.free_slabs |= 1_u64 << index;
    scheduler.installed_slabs = index + 1;
    Ok(())
}

pub(crate) fn has_free_slot() -> bool {
    SCHEDULER.lock().slab_has_room()
}

pub(crate) fn needs_slab() -> bool {
    let scheduler = SCHEDULER.lock();
    scheduler.free_slabs == 0
}

/// Allocates a vacant user slot in `Free` state (owned by a `Created` thread until
/// [`start`] or [`release_created`]).
pub(crate) fn allocate_slot() -> Result<ThreadPlace, AxiomError> {
    let mut scheduler = SCHEDULER.lock();
    if scheduler.free_slabs == 0 {
        return Err(AxiomError::OutOfMemory);
    }
    let slab_index = scheduler.free_slabs.trailing_zeros() as usize;
    let Some(mask) = scheduler.free_slots.get_mut(slab_index) else {
        return Err(AxiomError::OutOfMemory);
    };
    let offset = mask.trailing_zeros() as usize;
    *mask &= !(1_u16 << offset);
    if *mask == 0 {
        scheduler.free_slabs &= !(1_u64 << slab_index);
    }
    let slot_index = slab_index * SLAB_THREADS + offset;
    scheduler.allocated_slots += 1;
    let inner = scheduler
        .inner(slot_index)
        .unwrap_or_else(|| panic!("allocated slot {slot_index} has no slab"));
    Ok(inner.place(slot_index))
}

/// Returns an unstarted (`Created`) slot and advances its 48-bit generation.
pub(crate) fn release_created(place: ThreadPlace) {
    if !place.is_user() {
        return;
    }
    let mut scheduler = SCHEDULER.lock();
    let index = place.index();
    let next_gen = place.next_generation().generation();
    let Some(slot) = scheduler.slot_for_place(place) else {
        panic!("releasing stale created place {place:?}");
    };
    let inner = scheduler.slot_inner_mut(slot);
    assert_eq!(
        inner.state,
        ThreadState::Free,
        "only an unstarted slot uses release_created"
    );
    assert_links_unlinked(slot);
    slot.woken.store(false, Ordering::Relaxed);
    #[cfg(feature = "smp-user-hooks")]
    let placement = inner.placement;
    *inner = SlotInner::free(next_gen);
    #[cfg(feature = "smp-user-hooks")]
    {
        inner.placement = placement;
    }
    let slab_index = index / SLAB_THREADS;
    let offset = index % SLAB_THREADS;
    if let Some(mask) = scheduler.free_slots.get_mut(slab_index) {
        *mask |= 1_u16 << offset;
        scheduler.free_slabs |= 1_u64 << slab_index;
    }
    scheduler.allocated_slots -= 1;
}

fn port_owner(process: u32, ranges: PortRanges) -> u32 {
    if ranges.iter().any(Option::is_some) {
        process
    } else {
        0
    }
}

#[inline(always)]
fn has_ports_slot(slot: &ThreadSlot, process: u32) -> bool {
    process != 0 && slot.port_hint.load(Ordering::Acquire) == process
}

/// Copies the grant list to the driver process's live places while the caller
/// holds `OBJECTS`.
pub(crate) fn set_ports(driver: ObjectId, live: &[ThreadPlace], ranges: PortRanges) {
    #[cfg(debug_assertions)]
    debug_assert!(
        objects::is_held_here(),
        "set_ports requires holding OBJECTS"
    );
    let process = driver.to_raw();
    let owner = port_owner(process, ranges);
    let mut scheduler = SCHEDULER.lock();
    for &place in live {
        if !place.is_user() {
            continue;
        }
        let Some(slot) = slot_ref(place.index()) else {
            continue;
        };
        let Some(inner) = scheduler.inner_for_place_mut(place) else {
            continue;
        };
        // SAFETY: `SCHEDULER` is held exclusively.
        if unsafe { slot.caller.get() }.is_some_and(|caller| caller.process == driver) {
            inner.ports = ranges;
            slot.port_hint.store(owner, Ordering::Release);
        }
    }
}

#[inline]
pub(crate) fn restore_ports_for_return() {
    if arch::port_refresh_pending() {
        let (cpu, running) = cpu::here();
        let slot = running.current_slot();
        let index = if slot.is_some() {
            running.current().index()
        } else {
            KERNEL_THREAD
        };
        // SAFETY: this CPU keeps its claim until it leaves its current stack.
        let process = slot
            .and_then(|entry| unsafe { entry.caller.get() })
            .map_or(0, |caller| caller.process.to_raw());
        restore_ports(cpu, (index, process));
    }
}

pub(crate) fn restore_ports(cpu: CpuIndex, (slot, process): (usize, u32)) {
    if !arch::ports_need_refresh(cpu) {
        return;
    }

    let ranges = if process == 0 {
        [None; 8]
    } else {
        #[cfg(feature = "test-tickets-stop")]
        crate::tests::tickets_stop::before_ports_lock();
        let scheduler = SCHEDULER.lock();
        // SAFETY: `SCHEDULER` keeps this slot from changing.
        let caller = slot_ref(slot).and_then(|entry| unsafe { entry.caller.get() });
        match (caller, scheduler.inner(slot)) {
            (Some(entry), Some(inner)) if entry.process.to_raw() == process => inner.ports,
            _ => [None; 8],
        }
    };
    arch::restore_ports(cpu, ranges);
}

#[cfg(feature = "test-tickets-stop")]
pub(crate) fn with_ports_lock(f: impl FnOnce()) {
    let _hold = SCHEDULER.lock();
    f();
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn test_port_hint(slot: usize, driver: ObjectId) -> bool {
    slot_ref(slot).is_some_and(|entry| entry.port_hint.load(Ordering::Acquire) == driver.to_raw())
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn replace_port_hint_for_test(slot: usize, owner: u32) -> u32 {
    slot_ref(slot)
        .unwrap_or_else(|| panic!("the port fixture needs a user slot"))
        .port_hint
        .swap(owner, Ordering::AcqRel)
}

/// Registers the running boot context as the kernel thread and installs the initial user slab.
pub(crate) fn init(kernel_root: u64) {
    objects::with_objects(|arena, _| {
        arena
            .install_boot_scheduler_slab()
            .unwrap_or_else(|error| panic!("boot scheduler slab failed: {error:?}"));
    });
    let mut scheduler = SCHEDULER.lock();
    scheduler.kernel_root = kernel_root;
}

/// A user thread to make runnable.
pub(crate) struct NewThread<'a> {
    /// Generational scheduler place allocated when the thread was created.
    pub place: ThreadPlace,
    /// Top of the thread's mapped kernel stack.
    pub stack_top: u64,
    pub identity: CallerIdentity,
    pub anchors: Anchors,
    pub limits: mapping_table::Span,
    pub entry: Option<&'a UserEntry>,
    pub ports: PortRanges,
}

/// Makes the thread runnable in its allocated place.
pub(crate) fn start(thread: NewThread<'_>) -> Result<(), AxiomError> {
    let NewThread {
        place,
        stack_top,
        identity,
        anchors,
        limits,
        entry,
        ports,
    } = thread;
    if !place.is_user() {
        return Err(AxiomError::InvalidArgument);
    }
    let index = place.index();
    let slot = slot_ref(index).ok_or(AxiomError::InvalidArgument)?;

    let mut scheduler = SCHEDULER.lock();
    let Some(target) = scheduler.inner_for_place_mut(place) else {
        return Err(AxiomError::InvalidArgument);
    };
    if target.state != ThreadState::Free {
        return Err(AxiomError::Busy);
    }

    let (saved_stack, thread_pointer, is_foreign) = match entry {
        Some(entry) => {
            // SAFETY: the slot is free, so its mapped kernel stack is not in use.
            let saved = unsafe { user::prepare_user_stack(stack_top, entry, limits)? };
            (saved, entry.thread_pointer, false)
        }
        None => {
            // SAFETY: as above; the foreign thread starts at `first_foreign_turn`.
            let saved = unsafe { user::prepare_foreign_stack(stack_top)? };
            (saved, 0, true)
        }
    };
    slot.context.store(saved_stack, Ordering::Release);
    slot.stack_top.store(stack_top, Ordering::Release);
    slot.save_area.reset(thread_pointer, limits.end());
    slot.ticks_charged.store(0, Ordering::Release);
    #[cfg(feature = "qemu-test")]
    slot.switch_ins.store(0, Ordering::Release);
    slot.marks.store(0, Ordering::Release);
    slot.foreign.store(is_foreign, Ordering::Release);
    slot.port_hint.store(
        port_owner(identity.process.to_raw(), ports),
        Ordering::Release,
    );
    // SAFETY: `SCHEDULER` is held and this slot is unclaimed.
    unsafe { slot.caller.set(Some((identity, anchors))) };

    let Some(target) = scheduler.inner_mut(index) else {
        return Err(AxiomError::InvalidArgument);
    };
    target.ports = ports;
    target.state = ThreadState::Runnable;
    slot.woken.store(false, Ordering::Relaxed);
    target.page_wait = PageWait::None;
    target.mark = None;
    scheduler.live_slots += 1;
    let node = Scheduler::node_of(place);
    scheduler.push_back(QueueKind::Runnable, node);
    let wake = idle::Wake::for_place(&scheduler, place);
    drop(scheduler);
    wake.send();
    Ok(())
}

/// The thread that `cpu` would take now if it were idle.
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn next_on(cpu: CpuIndex) -> Option<usize> {
    let scheduler = SCHEDULER.lock();
    let eligible = |index: usize| -> bool {
        if scheduler.claims.holder_at_index(index).is_some() {
            return false;
        }
        let Some((inner, slot)) = scheduler.view(index) else {
            return false;
        };
        #[cfg(feature = "smp-user-hooks")]
        if inner.placement.is_some_and(|target| target != cpu) {
            return false;
        }
        inner.can_run(slot)
    };

    for place in scheduler.runnable_candidates(cpu) {
        if place == ThreadPlace::KERNEL {
            if cpu == CpuIndex::BOOT && scheduler.claims.holder(ThreadPlace::KERNEL).is_none() {
                return Some(KERNEL_THREAD);
            }
            continue;
        }
        if eligible(place.index()) {
            return Some(place.index());
        }
    }
    let mut cursor = scheduler.polled.head;
    while cursor != NONE_NODE {
        let index = usize::from(cursor);
        if eligible(index) {
            return Some(index);
        }
        cursor = scheduler.queue_link(cursor).next;
    }
    if !scheduler.timed.is_empty() && clock::ticks() >= scheduler.earliest_deadline {
        let mut cursor = scheduler.timed.head;
        while cursor != NONE_NODE {
            let index = usize::from(cursor);
            if eligible(index) {
                return Some(index);
            }
            cursor = scheduler.queue_link(cursor).next;
        }
    }
    None
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn claimed_threads() -> usize {
    SCHEDULER.lock().claims.count()
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn polled_walks() -> usize {
    POLLED_WALKS.load(Ordering::Relaxed)
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn polled_epoch() -> u64 {
    POLLED_EPOCH.load(Ordering::Acquire)
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn runnable_empty() -> bool {
    SCHEDULER.lock().runnable.is_empty()
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn is_on_polled(slot: usize) -> bool {
    SCHEDULER
        .lock()
        .inner(slot)
        .is_some_and(|inner| inner.queue.kind == QueueKind::Polled)
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) fn promote_for_test() {
    SCHEDULER.lock().promote_ready_waiters();
}

#[cfg(feature = "qemu-test")]
pub(crate) fn state(slot: usize) -> ThreadState {
    SCHEDULER
        .lock()
        .inner(slot)
        .map_or(ThreadState::Free, |inner| inner.state)
}

#[cfg(any(feature = "job-recount", feature = "test-smp-ipc"))]
pub(crate) fn installed_slabs() -> usize {
    SCHEDULER.lock().installed_slabs
}

#[cfg(any(feature = "thread-hooks", feature = "test-spawn"))]
pub(crate) fn slab_backing_bytes() -> usize {
    SCHEDULER.lock().installed_slabs * Slab::BYTES
}

#[cfg(any(feature = "job-recount", feature = "test-smp-ipc"))]
pub(crate) fn allocated_slots() -> usize {
    SCHEDULER.lock().allocated_slots
}

#[cfg(any(feature = "job-recount", feature = "test-smp-ipc"))]
pub(crate) fn vacant_slots() -> usize {
    let scheduler = SCHEDULER.lock();
    let total = scheduler.installed_slabs * SLAB_THREADS;
    let mut free_bits = 0;
    for s in 0..scheduler.installed_slabs {
        if let Some(&mask) = scheduler.free_slots.get(s) {
            free_bits += mask.count_ones() as usize;
        }
    }
    assert_eq!(
        free_bits,
        total - scheduler.allocated_slots,
        "scheduler free bitmap differs from allocated slot count"
    );
    free_bits
}

#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-stop"
))]
pub(crate) fn user_slots_in_use() -> usize {
    let scheduler = SCHEDULER.lock();
    let mut active = 0;
    for index in 0..scheduler.installed_slabs * SLAB_THREADS {
        if scheduler
            .inner(index)
            .is_some_and(|inner| inner.state != ThreadState::Free)
        {
            active += 1;
        }
    }
    assert_eq!(
        active, scheduler.live_slots,
        "scheduler live_slots count differs from installed slots"
    );
    active
}

#[cfg(feature = "test-jobs-root")]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "test switch for one failure"
)]
pub(crate) fn refuse_slab_alloc(refuse: bool) -> bool {
    REFUSE_SLAB_ALLOC.swap(refuse, Ordering::Relaxed)
}

#[cfg(feature = "test-jobs-root")]
pub(crate) fn slab_alloc_refusals() -> usize {
    SLAB_ALLOC_REFUSALS.load(Ordering::Relaxed)
}

#[cfg(any(feature = "test-smp", feature = "test-msg-call"))]
pub(crate) fn is_woken(place: ThreadPlace) -> bool {
    if !place.is_user() {
        return false;
    }
    SCHEDULER
        .lock()
        .slot_for_place(place)
        .is_some_and(|slot| slot.woken.load(Ordering::Relaxed))
}

#[cfg(any(
    feature = "test-timers",
    feature = "test-udev-set",
    feature = "test-waitset"
))]
pub(crate) fn is_parked_on_set(slot: usize) -> bool {
    SCHEDULER.lock().view(slot).is_some_and(|(inner, slot)| {
        matches!(inner.state, ThreadState::Blocked(block @ Block::Set { .. }) if !inner.is_over(slot, block))
    })
}

#[cfg(feature = "smp-user-hooks")]
pub(crate) fn claimed_on(slot: usize) -> Option<CpuIndex> {
    SCHEDULER.lock().claims.holder_at_index(slot)
}

pub(crate) fn claimed_on_place(place: ThreadPlace) -> Option<CpuIndex> {
    SCHEDULER.lock().claims.holder(place)
}

#[cfg(feature = "smp-user-hooks")]
pub(crate) fn place_test_thread(slot: usize, cpu: Option<CpuIndex>) {
    let mut scheduler = SCHEDULER.lock();
    let Some(target) = scheduler.inner_mut(slot) else {
        panic!("test placement needs an installed user thread slot");
    };
    target.placement = cpu;
}

/// A thread that has left its slot.
pub(crate) struct StoppedThread {
    pub thread: ObjectId,
    pub process: ObjectId,
    pub end: ThreadEnd,
}

/// Takes a stopped thread out of the scheduler, frees its slot, and advances its generation.
pub(crate) fn take_stopped() -> Option<StoppedThread> {
    let mut scheduler = SCHEDULER.lock();
    let node = scheduler.pop_front(QueueKind::Stopped)?;
    if scheduler.stopped.is_empty() {
        HAS_STOPPED.store(false, Ordering::Release);
    }
    let index = usize::from(node);
    assert!(
        scheduler.claims.holder_at_index(index).is_none(),
        "a reapable slot still has a CPU claim"
    );
    let slot = slot_ref(index)?;
    assert_links_unlinked(slot);
    slot.woken.store(false, Ordering::Relaxed);
    let end = {
        let entry = scheduler.inner_mut(index)?;
        let ThreadState::Stopped(end) = entry.state else {
            panic!("a reapable slot has not stopped");
        };
        let next_gen = entry.place(index).next_generation().generation();
        #[cfg(feature = "smp-user-hooks")]
        let placement = entry.placement;
        *entry = SlotInner::free(next_gen);
        #[cfg(feature = "smp-user-hooks")]
        {
            entry.placement = placement;
        }
        end
    };
    // SAFETY: `SCHEDULER` is held and this slot is unclaimed.
    let Some(CallerIdentity {
        thread, process, ..
    }) = (unsafe { slot.caller.get() })
    else {
        panic!("a stopped slot has no identity");
    };
    // SAFETY: as above.
    unsafe { slot.caller.set(None) };
    slot.port_hint.store(0, Ordering::Release);

    let slab_index = index / SLAB_THREADS;
    let offset = index % SLAB_THREADS;
    if let Some(mask) = scheduler.free_slots.get_mut(slab_index) {
        *mask |= 1_u16 << offset;
        scheduler.free_slabs |= 1_u64 << slab_index;
    }
    scheduler.live_slots -= 1;
    scheduler.allocated_slots -= 1;
    Some(StoppedThread {
        thread,
        process,
        end,
    })
}

pub(crate) fn has_stopped_thread() -> bool {
    HAS_STOPPED.load(Ordering::Acquire)
}

#[cfg(feature = "thread-hooks")]
pub(crate) fn is_reapable(slot: usize) -> bool {
    SCHEDULER
        .lock()
        .inner(slot)
        .is_some_and(|inner| inner.queue.kind == QueueKind::Stopped)
}

/// Counts a timer tick against the running user thread. Lock-free; called by
/// the timer interrupt handler (I1, I3, A5).
#[inline]
pub(crate) fn charge_tick() {
    if let Some(slot) = cpu::this().current_slot() {
        slot.ticks_charged.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg_attr(
    not(feature = "qemu-test"),
    expect(dead_code, reason = "only the test kernels read the tick count")
)]
pub(crate) fn ticks_charged(slot: usize) -> u64 {
    if slot == KERNEL_THREAD {
        return KERNEL_SLOT.ticks_charged.load(Ordering::Acquire);
    }
    slot_ref(slot).map_or(0, |entry| entry.ticks_charged.load(Ordering::Acquire))
}

#[cfg(feature = "qemu-test")]
pub(crate) fn switch_ins(slot: usize) -> u64 {
    if slot == KERNEL_THREAD {
        return KERNEL_SLOT.switch_ins.load(Ordering::Acquire);
    }
    slot_ref(slot).map_or(0, |entry| entry.switch_ins.load(Ordering::Acquire))
}

#[cfg(feature = "test-fpu-preempt")]
pub(crate) fn save_area(slot: usize) -> Option<&'static SaveArea> {
    slot_ref(slot).map(|entry| &entry.save_area)
}

#[inline]
pub(crate) fn current_place() -> ThreadPlace {
    cpu::this().current()
}

/// The running thread's slot index (`KERNEL_THREAD` for the boot kernel thread).
#[inline]
pub(crate) fn current_slot() -> usize {
    let place = current_place();
    if place == ThreadPlace::KERNEL {
        KERNEL_THREAD
    } else if place.is_user() {
        place.index()
    } else {
        KERNEL_THREAD + 1
    }
}

#[cfg(any(
    debug_assertions,
    feature = "test-exceptions",
    feature = "test-tickets",
    feature = "test-tickets-negative"
))]
pub(crate) fn current_kernel_stack() -> u64 {
    cpu::this()
        .current_slot()
        .unwrap_or_else(|| panic!("current_kernel_stack needs a user thread"))
        .stack_top
        .load(Ordering::Relaxed)
}

pub(crate) fn current_thread() -> ObjectId {
    running_caller().map_or(ObjectId::from_raw(0), |caller| caller.thread)
}

pub(crate) fn set_thread_pointer(value: u64) -> Result<(), AxiomError> {
    with_interrupts_masked(|| {
        let slot = cpu::this().current_slot().ok_or(AxiomError::Busy)?;
        // SAFETY: interrupts are masked, and this place is claimed by the running
        // thread. No other CPU can switch or reuse its area while claimed.
        unsafe { slot.save_area.set_thread_pointer(value) }
    })
}

pub(crate) fn segment_bases() -> (u64, u64) {
    cpu::this()
        .current_slot()
        .unwrap_or_else(|| panic!("a user thread has no register save area"))
        .save_area
        .bases()
}

/// Loads the answered bases on the CPU of the resuming thread.
///
/// # Safety
///
/// Interrupts must be masked. Both bases must have been checked for the
/// current thread, or taken from its stored bases.
pub(crate) unsafe fn restore_segment_bases(bases: (u64, u64)) {
    let slot = cpu::this()
        .current_slot()
        .unwrap_or_else(|| panic!("a user thread has no register save area"));
    // SAFETY: caller provides checked bases and a masked local CPU.
    unsafe { slot.save_area.restore_bases(bases) };
}

#[inline(always)]
pub(crate) fn is_kernel_thread() -> bool {
    current_place() == ThreadPlace::KERNEL
}

#[inline(always)]
fn with_current<R>(f: impl FnOnce(&mut SlotInner) -> R) -> Option<R> {
    let slot = cpu::this().current_slot()?;
    Some(f(SCHEDULER.lock().slot_inner_mut(slot)))
}

/// Clears the claimant's sticky wake while the caller holds the readiness
/// owner across the final condition check and registration.
pub(crate) fn clear_wake_only() {
    if let Some(slot) = cpu::this().current_slot() {
        slot.woken.store(false, Ordering::Relaxed);
    }
}

pub(crate) fn clear_wake() {
    if let Some(slot) = cpu::this().current_slot() {
        let mut scheduler = SCHEDULER.lock();
        slot.woken.store(false, Ordering::Relaxed);
        scheduler.slot_inner_mut(slot).page_wait = PageWait::None;
    }
}

pub(crate) fn expect_page(space: ObjectId, deadline: u64) {
    with_current(|slot| slot.page_wait = PageWait::Until { space, deadline });
}

fn wake_places_with(
    places: &[ThreadPlace],
    mut before_wake: impl FnMut(&mut SlotInner) -> bool,
) -> usize {
    if places.is_empty() {
        return 0;
    }
    let mut scheduler = SCHEDULER.lock();
    let mut woken = 0usize;
    let mut any = 0usize;
    #[cfg(feature = "smp-user-hooks")]
    let mut placed = 0u64;
    for &place in places {
        if !place.is_user() {
            continue;
        }
        let (matched, promoted) = scheduler.wake_exact(place, &mut before_wake);
        if matched {
            woken += 1;
        }
        if promoted {
            #[cfg(feature = "smp-user-hooks")]
            if let Some(cpu) = scheduler
                .inner(place.index())
                .and_then(|inner| inner.placement)
            {
                placed |= 1 << cpu.get();
                continue;
            }
            any += 1;
        }
    }
    let wake = idle::Wake::from_counts(
        any,
        #[cfg(feature = "smp-user-hooks")]
        placed,
    );
    drop(scheduler);
    wake.send();
    woken
}

/// Wakes one thread if its slot still holds `place`'s exact generation.
pub(crate) fn wake_place(place: ThreadPlace) {
    wake_places(&[place]);
}

/// The current generational place of `slot` (used by slot-indexed test fixtures).
#[cfg(feature = "qemu-test")]
pub(crate) fn place_of(slot: usize) -> Option<ThreadPlace> {
    let scheduler = SCHEDULER.lock();
    scheduler.inner(slot).map(|inner| inner.place(slot))
}

/// Wakes the current occupant of `slot` (used by slot-indexed test fixtures).
#[cfg(feature = "qemu-test")]
pub(crate) fn wake_slot(slot: usize) {
    if let Some(place) = place_of(slot) {
        wake_place(place);
    }
}

/// Wakes every thread in `places` whose slot still matches its exact generation.
pub(crate) fn wake_places(places: &[ThreadPlace]) {
    let woken = wake_places_with(places, |_| true);
    #[cfg(feature = "linux-cost-hooks")]
    if woken != 0 {
        crate::tests::linux_cost::wakes_count(woken);
    }
    #[cfg(not(feature = "linux-cost-hooks"))]
    let _ = woken;
}

/// Wakes every thread in `places` except those blocked on a word wait, which
/// needs no handle. Checking `SlotInner::state` directly avoids walking
/// `Space::word_waiters` and survives moving private word waits under `Space`.
pub(crate) fn wake_handle_waiters(places: &[ThreadPlace]) {
    let _ = wake_places_with(places, |inner| {
        !matches!(inner.state, ThreadState::Blocked(Block::Word { .. }))
    });
}

/// Finds the first live, unmarked user thread matching `predicate` without
/// copying slots onto the stack.
pub(crate) fn find_unmarked_thread(
    mut predicate: impl FnMut(ObjectId, ThreadPlace) -> bool,
) -> Option<(ObjectId, ThreadPlace)> {
    let scheduler = SCHEDULER.lock();
    let limit = scheduler.installed_slabs * SLAB_THREADS;
    for index in 0..limit {
        let Some(inner) = scheduler.inner(index) else {
            continue;
        };
        if inner.state == ThreadState::Free || inner.mark.is_some() {
            continue;
        }
        let Some(slot) = slot_ref(index) else {
            continue;
        };
        // SAFETY: `SCHEDULER` keeps this slot from changing.
        let Some(caller) = (unsafe { slot.caller.get() }) else {
            continue;
        };
        let place = inner.place(index);
        if predicate(caller.thread, place) {
            return Some((caller.thread, place));
        }
    }
    None
}

#[cfg(any(
    feature = "test-futex",
    feature = "test-limits",
    feature = "test-exceptions",
    feature = "test-delegate-negative",
    feature = "test-user-copy",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-udev-set",
    feature = "test-timers",
    feature = "test-tickets-negative",
    feature = "test-waitset"
))]
pub(crate) fn refuse_page_places(space: ObjectId, places: &[ThreadPlace]) {
    let now = clock::ticks();
    let _ = wake_places_with(places, |entry| {
        if matches!(entry.page_wait, PageWait::Until { space: waiting_for, deadline }
            if waiting_for == space && now < deadline)
        {
            entry.page_wait = PageWait::Refused;
        }
        true
    });
}

pub(crate) fn is_page_refused() -> bool {
    with_current(|slot| slot.page_wait == PageWait::Refused).unwrap_or(false)
}

/// Tells the live thread at `place` to stop if its generation still matches.
pub(crate) fn mark_place(place: ThreadPlace, end: ThreadEnd) {
    mark_places(&[place], end);
}

/// Marks every live thread in `places` whose generation still matches, under one
/// `SCHEDULER` hold.
pub(crate) fn mark_places(places: &[ThreadPlace], end: ThreadEnd) {
    if places.is_empty() {
        return;
    }

    let (mut nudges, mut any) = (0u64, 0usize);
    #[cfg(feature = "smp-user-hooks")]
    let mut placed = 0u64;
    let wake = {
        let mut scheduler = SCHEDULER.lock();
        for &place in places {
            let Some(slot) = place.is_user().then(|| slot_ref(place.index())).flatten() else {
                continue;
            };
            let Some(entry) = scheduler.inner_for_place_mut(place) else {
                continue;
            };
            entry.mark.get_or_insert(end);
            let state = entry.state;
            slot.marks.fetch_or(IS_MARKED, Ordering::Release);
            if matches!(
                state,
                ThreadState::Stopped(_) | ThreadState::Blocked(Block::CleanupTurn { .. })
            ) {
                continue;
            }
            if let Some(cpu) = scheduler.claims.holder(place) {
                nudges |= 1 << cpu.get();
                continue;
            }
            if matches!(state, ThreadState::Blocked(_)) {
                scheduler.push_back(QueueKind::Runnable, Scheduler::node_of(place));
            }
            #[cfg(feature = "smp-user-hooks")]
            if let Some(cpu) = scheduler.inner(place.index()).and_then(|i| i.placement) {
                placed |= 1 << cpu.get();
                continue;
            }
            any += 1;
        }
        idle::Wake::from_counts(
            any,
            #[cfg(feature = "smp-user-hooks")]
            placed,
        )
    };

    while nudges != 0 {
        let bit = nudges.trailing_zeros() as usize;
        nudges &= nudges - 1;
        if let Some(cpu) = CpuIndex::new(bit) {
            idle::nudge(cpu);
        }
    }
    wake.send();
}

/// Marks the current occupant of `slot` (used by existing slot-indexed tests).
#[cfg(feature = "qemu-test")]
pub(crate) fn mark(slot: usize, end: ThreadEnd) {
    let place = {
        let scheduler = SCHEDULER.lock();
        let Some(inner) = scheduler.inner(slot) else {
            return;
        };
        inner.place(slot)
    };
    mark_place(place, end);
}

pub(crate) enum ReportTarget {
    AtPort,
    MayRun,
}

/// Publishes a request and reads the thread's claim in the same scheduler hold.
pub(crate) fn request_report(place: ThreadPlace, target: ReportTarget) -> Option<CpuIndex> {
    if !place.is_user() {
        panic!("a report request names a non-user place");
    }
    let index = place.index();
    let slot = slot_ref(index).unwrap_or_else(|| panic!("report request names a missing slab"));
    let mut scheduler = SCHEDULER.lock();
    let entry = scheduler.inner_for_place_mut(place)?;

    slot.marks.fetch_or(REPORT_REQUESTED, Ordering::Release);
    if matches!(target, ReportTarget::AtPort) {
        return None;
    }

    slot.woken.store(true, Ordering::Relaxed);
    let blocked = matches!(
        entry.state,
        ThreadState::Blocked(Block::Page | Block::PageUntil(_))
    );
    let holder = scheduler.claims.holder(place);
    if blocked && holder.is_none() {
        let node = Scheduler::node_of(place);
        scheduler.push_back(QueueKind::Runnable, node);
    }
    let wake = idle::Wake::for_place(&scheduler, place);
    drop(scheduler);

    if blocked && holder.is_none() {
        wake.send();
    }
    holder
}

/// Clears the pending stop-report bit for `place`.
///
/// The caller must hold `OBJECTS` across the live thread lookup that produced
/// `place` and this call; that lock keeps the reaper and thread creation from
/// recycling the slot into a new generation in between.
pub(crate) fn report_published(place: ThreadPlace) {
    #[cfg(debug_assertions)]
    debug_assert!(
        objects::is_held_here(),
        "report_published requires holding OBJECTS"
    );
    if place.is_user()
        && let Some(slot) = slot_ref(place.index())
    {
        slot.marks.fetch_and(!REPORT_REQUESTED, Ordering::Release);
    }
}

#[inline(always)]
pub(crate) fn report_requested() -> bool {
    cpu::this()
        .current_slot()
        .is_some_and(|slot| slot.marks.load(Ordering::Acquire) & REPORT_REQUESTED != 0)
}

#[inline(always)]
pub(crate) fn is_marked() -> bool {
    cpu::this()
        .current_slot()
        .is_some_and(|slot| slot.marks.load(Ordering::Acquire) & IS_MARKED != 0)
}

/// Whether `place` has been marked to stop.
///
/// The caller must hold `OBJECTS` across the live thread lookup that produced
/// `place` and this call; that lock keeps the reaper and thread creation from
/// recycling the slot into a new generation in between.
#[inline]
pub(crate) fn is_place_marked(place: ThreadPlace) -> bool {
    #[cfg(debug_assertions)]
    debug_assert!(
        objects::is_held_here(),
        "is_place_marked requires holding OBJECTS"
    );
    is_waiter_marked(place)
}

/// Reads the mark while the owner of a live registration keeps its place live.
#[inline]
pub(crate) fn is_waiter_marked(place: ThreadPlace) -> bool {
    place.is_user()
        && slot_ref(place.index())
            .is_some_and(|slot| slot.marks.load(Ordering::Acquire) & IS_MARKED != 0)
}

#[cfg(feature = "test-tickets-stop")]
pub(crate) fn is_slot_marked(slot: usize) -> bool {
    slot_ref(slot).is_some_and(|entry| entry.marks.load(Ordering::Acquire) & IS_MARKED != 0)
}

#[inline(always)]
pub(crate) fn is_foreign_thread() -> bool {
    cpu::this()
        .current_slot()
        .unwrap_or_else(|| panic!("no foreign mark for non-user place (U6)"))
        .foreign
        .load(Ordering::Acquire)
}

pub(crate) fn begin_first_turn() {
    switch::finish();
}

pub(crate) fn stop_if_marked() {
    synchronization::assert_no_lock("the return to user mode");
    if !is_marked() {
        return;
    }
    #[cfg(feature = "test-delegate-smp")]
    if crate::tests::delegate_smp::hold_stop(current_slot()) {
        return;
    }

    if let Some(switch) = switch::choose(Leave::Stops) {
        switch::perform(switch);
    }
    panic!("a stopped thread was resumed (S4)");
}

pub(crate) fn preempt() {
    leave(Leave::Ready);
}

pub(crate) fn yield_now() {
    with_interrupts_masked(|| leave(Leave::Ready));
}

fn leave(how: Leave) {
    if let Some(switch) = switch::choose(how) {
        switch::perform(switch);
    }
}

pub(crate) fn park(block: Block) {
    synchronization::assert_no_lock("a park");

    with_interrupts_masked(|| leave(Leave::Parks(block)));
}

fn with_interrupts_masked<R>(f: impl FnOnce() -> R) -> R {
    let were_enabled = arch::interrupts_enabled();
    arch::disable_interrupts();

    let result = f();

    if were_enabled {
        arch::enable_interrupts();
    }
    result
}

#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_yield() {
    if !is_kernel_thread() {
        arch::disable_interrupts();
        arch::enable_interrupts_and_wait();
        return;
    }

    let mut looks = 0;
    kernel_wait(|| {
        looks += 1;
        looks > 2
    });
}
