//! Preemptive round-robin scheduling of user threads and the kernel thread
//! (invariants S1–S7).
//!
//! There is one thread per kernel stack slot for user threads, plus the kernel
//! thread (the boot context, which runs the cooperative executor and the idle
//! loop). A process has one or more of the user threads, and the scheduler
//! treats them alike.
//!
//! - **Preemption:** the timer preempts a user thread only when it
//!   interrupted user mode (S1). Kernel code, including every syscall, is never
//!   preempted; it gives up the CPU only at explicit points (`yield`, a
//!   blocking syscall, exit, or the idle loop), holding no lock (S2).
//! - **CPUs:** a CPU claims the thread that it runs, and no other CPU takes it or
//!   frees its stack before the last step of the switch away from it (`switch.rs`).
//!   Each secondary CPU runs user threads or its own idle context.
//! - **The kernel thread:** it is always runnable, so every round-robin cycle
//!   of the boot CPU reaches it. When it has nothing to do, it runs user threads
//!   before halting (S3, `idle.rs`).
//! - **Blocked threads:** they are never switched in until something wakes them,
//!   they are marked, or their condition holds: input, the messages of a device, or a
//!   time (S6).
//! - **Stops:** a mark tells a thread to stop, and is never cleared. The switch
//!   does not look at it. A thread stops only in [`stop_if_marked`], on its way
//!   to user mode, when its kernel stack is unwound (S4, S5).

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use abi::AxiomError;
use cpu_state::Claims;
use object_arena::ObjectId;

use crate::arch::user::{self, UserEntry};
use crate::arch::{InterruptSource, PortRanges, SaveArea, SourceSet};
use crate::process::usermode;
use crate::synchronization::{self, Lock, LockName};
use crate::{arch, console};

pub(crate) mod clock;
pub(crate) mod cpu;
#[cfg(feature = "test-cpu-start")]
pub(crate) use cpu::is_secondary_idle;
mod identity;
pub(crate) use identity::{CallerIdentity, running as running_caller};
mod idle;
mod switch;
pub(crate) mod task;
mod thread_set;

use self::switch::Leave;
pub(crate) use cpu::running_process;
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
pub(crate) use thread_set::ThreadSet;

pub(crate) const USER_THREADS: usize = usermode::KERNEL_STACK_SLOTS;
const KERNEL_THREAD: usize = USER_THREADS;
const THREADS: usize = USER_THREADS + 1;

/// Why a thread is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Block {
    /// Until console input is available.
    Input,
    /// Until the tick count reaches this value.
    Until(u64),
    /// Until a watched channel changes, or the tick count reaches `deadline`
    /// (`u64::MAX`: never).
    Message { deadline: u64 },
    /// Until something changes in the thread's address space.
    Page,
    /// As [`Page`](Self::Page), or until the tick count reaches this value.
    PageUntil(u64),
    /// Until a process ends or is gone, or the tick count reaches `deadline`
    /// (`u64::MAX`: never).
    Process { deadline: u64 },
    /// Until a thread stops, or the tick count reaches `deadline` (`u64::MAX`:
    /// never).
    Thread { deadline: u64 },
    /// Until a fault wait is signaled, or its deadline passes.
    FaultPort { deadline: u64 },
    /// Until the reset of a device ends, or the tick count reaches `deadline`
    /// (`u64::MAX`: never).
    Device { deadline: u64 },
    /// Until a source has counted more than `seen` messages, its device is stopped, or the
    /// tick count reaches `deadline` (`u64::MAX`: never).
    Interrupt {
        source: InterruptSource,
        seen: u64,
        deadline: u64,
    },
    /// Until an entry of a wait set is ready, one of `sources` has a message that no round
    /// has seen, or the tick count reaches `deadline` (`u64::MAX`: never).
    Set { deadline: u64, sources: SourceSet },
    /// Until a wake for a word chooses the thread or its mapping ends, or the
    /// tick count reaches `deadline` (`u64::MAX`: never).
    Word { deadline: u64 },
    /// Until an open file or disk turn is handed over, or this thread is marked.
    Turn,
    /// The disk turn for a release that must finish even after a mark.
    CleanupTurn { slot: usize },
}

impl Block {
    /// A wait for a page until the tick count `deadline` (`u64::MAX`: never).
    pub(crate) const fn page(deadline: u64) -> Self {
        if deadline == u64::MAX {
            Self::Page
        } else {
            Self::PageUntil(deadline)
        }
    }

    /// Whether the condition of the wait holds. Input, time, and the messages of a
    /// device set no wake flag, so they are looked at here.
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
            Self::CleanupTurn { slot } => crate::filesystem::turn::owns_disk(slot),
            Self::Page | Self::Turn => false,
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
    /// It called `exit` with this code.
    Exited(u64),
    /// It faulted, and nobody handled the fault.
    Faulted,
    /// Its process ended for another reason.
    WithProcess,
}

/// What a thread has to know about the page that its call waits for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PageWait {
    /// It waits for no page. The change of a mapping is none.
    None,
    /// It waits for a page of this space until the deadline (`u64::MAX`: without end).
    Until { space: ObjectId, deadline: u64 },
    /// The page cannot be supplied. That was known before the deadline.
    Refused,
}

#[derive(Clone, Copy)]
struct Slot {
    state: ThreadState,
    /// Something changed for the thread since [`clear_wake`].
    is_woken: bool,
    page_wait: PageWait,
    /// Set once the thread has to stop. Never cleared.
    mark: Option<ThreadEnd>,
}

const FREE: Slot = Slot {
    state: ThreadState::Free,
    is_woken: false,
    page_wait: PageWait::None,
    mark: None,
};

impl Slot {
    /// Whether the thread goes on after a wait: something woke it, it has to
    /// stop, or its condition holds.
    fn is_over(&self, block: Block) -> bool {
        if matches!(block, Block::CleanupTurn { .. }) {
            return block.holds();
        }
        self.is_woken || self.mark.is_some() || block.holds()
    }

    /// Whether a CPU without a claim on the thread can take it.
    fn can_run(&self) -> bool {
        match self.state {
            ThreadState::Runnable => true,
            ThreadState::Blocked(block) => self.is_over(block),
            ThreadState::Free | ThreadState::Running | ThreadState::Stopped(_) => false,
        }
    }
}

struct Scheduler {
    slots: [Slot; THREADS],
    claims: Claims<THREADS>,
    kernel_root: u64,
    ports: [PortRanges; USER_THREADS],
    #[cfg(feature = "smp-user-hooks")]
    placement: [Option<cpu_state::CpuIndex>; USER_THREADS],
}

impl Scheduler {
    /// A thread that has stopped and that no CPU claims. A CPU with a claim can still
    /// stand on the stack of the thread.
    fn stopped(&self) -> Option<(usize, ThreadEnd)> {
        self.slots
            .iter()
            .enumerate()
            .find_map(|(slot, entry)| self.unclaimed_stop(slot, entry).map(|end| (slot, end)))
    }

    fn unclaimed_stop(&self, slot: usize, entry: &Slot) -> Option<ThreadEnd> {
        let ThreadState::Stopped(end) = entry.state else {
            return None;
        };
        self.claims.holder(slot).is_none().then_some(end)
    }
}

static SCHEDULER: Lock<Scheduler> = Lock::new(
    LockName::Scheduler,
    Scheduler {
        slots: [FREE; THREADS],
        claims: Claims::new(KERNEL_THREAD),
        kernel_root: 0,
        ports: [[None; 8]; USER_THREADS],
        #[cfg(feature = "smp-user-hooks")]
        placement: [None; USER_THREADS],
    },
);

/// A slot's owning process when it has an open range, or zero. Start,
/// publication, and reap write this under the scheduler lock. The incoming
/// claim keeps a slot from being reused while the switch reads its hint.
static PORT_HINTS: [AtomicU32; USER_THREADS] = [const { AtomicU32::new(0) }; USER_THREADS];

fn port_owner(process: u32, ranges: PortRanges) -> u32 {
    if ranges.iter().any(Option::is_some) {
        process
    } else {
        0
    }
}

fn has_ports(slot: usize, process: u32) -> bool {
    process != 0
        && PORT_HINTS
            .get(slot)
            .is_some_and(|entry| entry.load(Ordering::Acquire) == process)
}

/// Copies the grant list while its process still holds OBJECTS.
pub(crate) fn set_ports(driver: ObjectId, ranges: PortRanges) {
    let process = driver.to_raw();
    let owner = port_owner(process, ranges);
    let mut scheduler = SCHEDULER.lock();
    for (slot, (copy, hint)) in scheduler.ports.iter_mut().zip(&PORT_HINTS).enumerate() {
        // SAFETY: the scheduler lock keeps this slot from being changed.
        if unsafe { identity::at(slot) }.is_some_and(|caller| caller.process == driver) {
            *copy = ranges;
            hint.store(owner, Ordering::Release);
        }
    }
}

/// Refreshes the active process's bitmap after its root was published.
#[inline]
pub(crate) fn restore_ports_for_return() {
    if arch::port_refresh_pending() {
        let (cpu, running) = cpu::here();
        let slot = running.current();
        // SAFETY: this CPU keeps its claim until it leaves its current stack.
        let process = unsafe { identity::at(slot) }.map_or(0, |caller| caller.process.to_raw());
        restore_ports(cpu, (slot, process));
    }
}

/// The running thread keeps its claim while interrupts are masked. The lock
/// orders the read against publication, and the full identity checks who
/// owns the slot. The idle and kernel slots have no ranges.
pub(crate) fn restore_ports(cpu: cpu_state::CpuIndex, (slot, process): (usize, u32)) {
    if !arch::ports_need_refresh(cpu) {
        return;
    }

    let ranges = if process == 0 {
        [None; 8]
    } else {
        #[cfg(feature = "test-tickets-stop")]
        crate::tests::tickets_stop::before_ports_lock();
        let scheduler = SCHEDULER.lock();
        // SAFETY: the scheduler lock keeps this slot from being changed.
        let caller = unsafe { identity::at(slot) };
        match (caller, scheduler.ports.get(slot)) {
            (Some(entry), Some(ranges)) if entry.process.to_raw() == process => *ranges,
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
    has_ports(slot, driver.to_raw())
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn replace_port_hint_for_test(slot: usize, owner: u32) -> u32 {
    PORT_HINTS
        .get(slot)
        .unwrap_or_else(|| panic!("the port fixture needs a user slot"))
        .swap(owner, Ordering::AcqRel)
}

/// Saved kernel stack pointer of each thread that is not running.
static CONTEXTS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// The registers that only programs use, of each user thread that is not
/// running, and the thread pointer of each (I7). The kernel thread has none.
static SAVE_AREAS: [SaveArea; USER_THREADS] = [const { SaveArea::new() }; USER_THREADS];
/// Scheduler slot and saved kernel and user context reserved with a user stack.
pub(crate) const THREAD_SLOT_BYTES: usize = size_of::<Slot>()
    + size_of::<CallerIdentity>()
    + size_of::<AtomicU64>()
    + size_of::<SaveArea>();

/// A copy of the mark of each user thread, for its look on the way to user mode. It
/// takes no lock. Whoever sets the mark sets [`IS_MARKED`] in the same hold.
static MARKS: [AtomicU8; USER_THREADS] = [const { AtomicU8::new(0) }; USER_THREADS];
/// Whether each user thread belongs to a foreign process. Written under the
/// scheduler lock when the thread starts and read lock-free before any call
/// number is inspected.
static FOREIGN: [AtomicBool; USER_THREADS] = [const { AtomicBool::new(false) }; USER_THREADS];
/// The thread has to stop.
const IS_MARKED: u8 = 1 << 0;
const REPORT_REQUESTED: u8 = 1 << 1;
/// Timer ticks taken while each user thread was in user mode.
static TICKS_CHARGED: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// How many times each thread was switched in.
#[cfg(feature = "qemu-test")]
static SWITCH_INS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];

/// Registers the running boot context as the kernel thread.
pub(crate) fn init(kernel_root: u64) {
    let mut scheduler = SCHEDULER.lock();
    scheduler.kernel_root = kernel_root;
    if let Some(slot) = scheduler.slots.get_mut(KERNEL_THREAD) {
        *slot = Slot {
            state: ThreadState::Running,
            ..FREE
        };
    }
}

/// A user thread to make runnable.
pub(crate) struct NewThread<'a> {
    /// The thread's kernel stack slot, which is also its scheduler slot.
    pub slot: usize,
    pub identity: CallerIdentity,
    /// User address limits of the target process.
    pub limits: mapping_table::Span,
    /// Where a native thread enters user mode, or `None` for a foreign thread
    /// whose first turn delivers a start report.
    pub entry: Option<&'a UserEntry>,
    pub ports: PortRanges,
}

/// Makes the thread runnable in its slot.
pub(crate) fn start(thread: NewThread<'_>) -> Result<(), AxiomError> {
    let NewThread {
        slot,
        identity,
        limits,
        entry,
        ports,
    } = thread;
    let hint = PORT_HINTS.get(slot).ok_or(AxiomError::InvalidArgument)?;

    let mut scheduler = SCHEDULER.lock();
    let Scheduler {
        slots,
        ports: copies,
        ..
    } = &mut *scheduler;
    let target = slots.get_mut(slot).ok_or(AxiomError::InvalidArgument)?;
    let copy = copies.get_mut(slot).ok_or(AxiomError::InvalidArgument)?;
    if target.state != ThreadState::Free {
        return Err(AxiomError::Busy);
    }

    let stack_top = usermode::kernel_stack_top(slot);
    let (saved_stack, thread_pointer, is_foreign) = match entry {
        Some(entry) => {
            // SAFETY: the slot is free, so its kernel stack (mapped by
            // `usermode::init` and owned by this thread's `Thread` object) is not in
            // use by any thread.
            let saved = unsafe { user::prepare_user_stack(stack_top, entry, limits)? };
            (saved, entry.thread_pointer, false)
        }
        None => {
            // SAFETY: as above; the foreign thread starts at `first_foreign_turn`.
            let saved = unsafe { user::prepare_foreign_stack(stack_top)? };
            (saved, 0, true)
        }
    };
    store(&CONTEXTS, slot, saved_stack);
    if let Some(area) = SAVE_AREAS.get(slot) {
        // The scheduler lock publishes the initialized area with the runnable slot.
        area.reset(thread_pointer, limits.end());
    }
    store(&TICKS_CHARGED, slot, 0);
    #[cfg(feature = "qemu-test")]
    store(&SWITCH_INS, slot, 0);
    if let Some(copy) = MARKS.get(slot) {
        copy.store(0, Ordering::Release);
    }
    if let Some(flag) = FOREIGN.get(slot) {
        flag.store(is_foreign, Ordering::Release);
    }
    *copy = ports;
    hint.store(
        port_owner(identity.process.to_raw(), ports),
        Ordering::Release,
    );
    // SAFETY: the scheduler lock is held, and the free slot is unclaimed.
    unsafe { identity::publish(slot, Some(identity)) };
    *target = Slot {
        state: ThreadState::Runnable,
        ..FREE
    };
    let wake = idle::Wake::for_threads(&scheduler, ThreadSet::only(slot));
    drop(scheduler);
    wake.send();
    Ok(())
}

fn store(cells: &[AtomicU64; THREADS], index: usize, value: u64) {
    if let Some(cell) = cells.get(index) {
        cell.store(value, Ordering::Release);
    }
}

fn load(cells: &[AtomicU64; THREADS], index: usize) -> u64 {
    cells
        .get(index)
        .map_or(0, |cell| cell.load(Ordering::Acquire))
}

/// The thread that `cpu` would take now if it were idle.
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn next_on(cpu: cpu_state::CpuIndex) -> Option<usize> {
    use cpu_state::{Next, Old, Turn};

    let scheduler = SCHEDULER.lock();
    let turn = Turn {
        cpu,
        last: KERNEL_THREAD,
        old: Old::IsLeft,
    };
    let can_run = |slot| scheduler.slots.get(slot).is_some_and(Slot::can_run);
    match scheduler.claims.clone().choose(turn, can_run) {
        Next::Thread(slot) => Some(slot),
        Next::Same | Next::Idle => None,
    }
}

/// How many threads a CPU has claimed.
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn claimed_threads() -> usize {
    SCHEDULER.lock().claims.count()
}

/// State of a user thread slot.
#[cfg(feature = "qemu-test")]
pub(crate) fn state(slot: usize) -> ThreadState {
    SCHEDULER
        .lock()
        .slots
        .get(slot)
        .map_or(ThreadState::Free, |slot| slot.state)
}

/// User slots that the scheduler still owns, including stopped threads awaiting reaping.
#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-stop"
))]
pub(crate) fn user_slots_in_use() -> usize {
    SCHEDULER
        .lock()
        .slots
        .iter()
        .take(USER_THREADS)
        .filter(|slot| slot.state != ThreadState::Free)
        .count()
}

/// Whether a test waiter is parked on its set with no wake to take.
#[cfg(any(
    feature = "test-timers",
    feature = "test-udev-set",
    feature = "test-waitset"
))]
pub(crate) fn is_parked_on_set(slot: usize) -> bool {
    SCHEDULER.lock().slots.get(slot).is_some_and(|entry| {
        matches!(entry.state, ThreadState::Blocked(block @ Block::Set { .. }) if !entry.is_over(block))
    })
}

/// The CPU that claims this slot, including during the switch off its stack.
#[cfg(feature = "smp-user-hooks")]
pub(crate) fn claimed_on(slot: usize) -> Option<cpu_state::CpuIndex> {
    SCHEDULER.lock().claims.holder(slot)
}

/// Changes a test thread's placement between scheduling scans.
#[cfg(feature = "smp-user-hooks")]
pub(crate) fn place_test_thread(slot: usize, cpu: Option<cpu_state::CpuIndex>) {
    let mut scheduler = SCHEDULER.lock();
    let Some(target) = scheduler.placement.get_mut(slot) else {
        panic!("test placement needs a user thread slot");
    };
    *target = cpu;
}

/// A thread that has left its slot.
pub(crate) struct StoppedThread {
    pub thread: ObjectId,
    pub process: ObjectId,
    pub end: ThreadEnd,
}

/// Takes a stopped thread out of the scheduler and frees its slot.
pub(crate) fn take_stopped() -> Option<StoppedThread> {
    let mut scheduler = SCHEDULER.lock();
    let (slot, end) = scheduler.stopped()?;
    // SAFETY: stopped() found an unclaimed slot under the scheduler lock.
    let CallerIdentity {
        thread, process, ..
    } = unsafe { identity::at(slot) }?;
    // SAFETY: the slot remains unclaimed under the same lock.
    unsafe { identity::publish(slot, None) };
    *scheduler.slots.get_mut(slot)? = FREE;
    if let Some(copy) = scheduler.ports.get_mut(slot) {
        *copy = [None; 8];
    }
    if let Some(hint) = PORT_HINTS.get(slot) {
        hint.store(0, Ordering::Release);
    }
    Some(StoppedThread {
        thread,
        process,
        end,
    })
}

/// Whether [`take_stopped`] would find a thread.
pub(crate) fn has_stopped_thread() -> bool {
    SCHEDULER.lock().stopped().is_some()
}

/// Whether the reaper can take this test thread.
#[cfg(feature = "thread-hooks")]
pub(crate) fn is_reapable(slot: usize) -> bool {
    let scheduler = SCHEDULER.lock();
    scheduler
        .slots
        .get(slot)
        .is_some_and(|entry| scheduler.unclaimed_stop(slot, entry).is_some())
}

/// Counts a timer tick against the running user thread. Lock-free; called by
/// the timer interrupt handler.
pub(crate) fn charge_tick() {
    let current = current_slot();
    if current < USER_THREADS
        && let Some(cell) = TICKS_CHARGED.get(current)
    {
        cell.fetch_add(1, Ordering::Relaxed);
    }
}

/// Timer ticks the user thread in `slot` has used since it started.
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(dead_code, reason = "only the test kernels read the tick count")
)]
pub(crate) fn ticks_charged(slot: usize) -> u64 {
    load(&TICKS_CHARGED, slot)
}

/// How many times the thread in `slot` was switched in since it started.
#[cfg(feature = "qemu-test")]
pub(crate) fn switch_ins(slot: usize) -> u64 {
    load(&SWITCH_INS, slot)
}

/// The saved registers of the user thread in `slot`.
#[cfg(feature = "test-fpu-preempt")]
pub(crate) fn save_area(slot: usize) -> Option<&'static SaveArea> {
    SAVE_AREAS.get(slot)
}

/// The running thread's slot (a user thread's, in syscall context).
pub(crate) fn current_slot() -> usize {
    cpu::this().current()
}

/// The top of the kernel stack of the running user thread.
#[cfg(any(
    debug_assertions,
    feature = "test-exceptions",
    feature = "test-tickets",
    feature = "test-tickets-negative"
))]
pub(crate) fn current_kernel_stack() -> u64 {
    usermode::kernel_stack_top(current_slot())
}

/// The object of the running user thread.
pub(crate) fn current_thread() -> ObjectId {
    running_caller().map_or(ObjectId::from_raw(0), |caller| caller.thread)
}

/// `thread_set_pointer`: sets the thread pointer of the running thread. The next
/// instruction of the program sees it.
///
/// # Errors
///
/// `InvalidArgument` if `value` is at or above the caller's exclusive limit.
pub(crate) fn set_thread_pointer(value: u64) -> Result<(), AxiomError> {
    with_interrupts_masked(|| {
        let area = SAVE_AREAS.get(current_slot()).ok_or(AxiomError::Busy)?;
        // SAFETY: interrupts are masked, and this slot is claimed by the running
        // thread. No other CPU can switch or reuse its area while it is claimed.
        unsafe { area.set_thread_pointer(value) }
    })
}

/// The two stored bases of the current user thread.
pub(crate) fn segment_bases() -> (u64, u64) {
    SAVE_AREAS
        .get(current_slot())
        .unwrap_or_else(|| panic!("a user thread has no register save area"))
        .bases()
}

/// Loads the answered bases on the CPU of the resuming thread.
///
/// # Safety
///
/// Interrupts must be masked. Both bases must have been checked for the
/// current thread, or taken from its stored bases.
pub(crate) unsafe fn restore_segment_bases(bases: (u64, u64)) {
    let area = SAVE_AREAS
        .get(current_slot())
        .unwrap_or_else(|| panic!("a user thread has no register save area"));
    // SAFETY: the caller provides checked bases and a masked local CPU. The
    // current slot claims this area until the next switch.
    unsafe { area.restore_bases(bases) };
}

/// Whether the kernel thread runs, and not a user thread.
pub(crate) fn is_kernel_thread() -> bool {
    current_slot() == KERNEL_THREAD
}

/// Runs `f` on the running thread's slot.
fn with_current<R>(f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    let current = current_slot();
    SCHEDULER.lock().slots.get_mut(current).map(f)
}

/// Clears the running thread's wake flag, in the hold of `OBJECTS` in which it
/// checks what it waits for. A wake after that is kept (S6). It waits for no page
/// until [`expect_page`].
pub(crate) fn clear_wake() {
    with_current(|slot| {
        slot.is_woken = false;
        slot.page_wait = PageWait::None;
    });
}

/// The running thread is about to wait for an absent page until the tick count
/// `deadline`. Called in the hold in which it registers.
pub(crate) fn expect_page(space: ObjectId, deadline: u64) {
    with_current(|slot| slot.page_wait = PageWait::Until { space, deadline });
}

/// Wakes `threads`: something changed that they wait for. Each checks its call
/// again, so one wake too many does no harm.
pub(crate) fn wake(threads: ThreadSet) {
    if threads.is_empty() {
        return;
    }

    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::wakes(threads);

    let mut scheduler = SCHEDULER.lock();
    for (index, slot) in scheduler.slots.iter_mut().enumerate() {
        if threads.contains(index) {
            slot.is_woken = true;
        }
    }
    let wake = idle::Wake::for_threads(&scheduler, threads);
    drop(scheduler);

    wake.send();
}

/// A thread of a [`ThreadSet`].
#[derive(Clone, Copy)]
pub(crate) struct Member {
    pub(crate) thread: ObjectId,
    /// It has to stop.
    pub(crate) is_marked: bool,
}

/// The threads of `threads`, each at the place of its slot.
pub(crate) fn members(threads: ThreadSet) -> [Option<Member>; USER_THREADS] {
    let scheduler = SCHEDULER.lock();
    core::array::from_fn(|index| {
        let slot = scheduler
            .slots
            .get(index)
            .filter(|_| threads.contains(index))?;
        // SAFETY: the scheduler lock keeps this slot from being changed.
        let caller = unsafe { identity::at(index) }?;
        Some(Member {
            thread: caller.thread,
            is_marked: slot.mark.is_some(),
        })
    })
}

/// Wakes `threads` because a page of `space` could not be supplied. This
/// refuses the wait of a thread expecting a page of `space` within its
/// deadline. All other threads look again.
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
pub(crate) fn refuse_page(space: ObjectId, threads: ThreadSet) {
    let mut scheduler = SCHEDULER.lock();
    for (index, slot) in scheduler.slots.iter_mut().enumerate() {
        if threads.contains(index) {
            if matches!(slot.page_wait, PageWait::Until { space: waiting_for, deadline }
                if waiting_for == space && clock::ticks() < deadline)
            {
                slot.page_wait = PageWait::Refused;
            }
            slot.is_woken = true;
        }
    }
    let wake = idle::Wake::for_threads(&scheduler, threads);
    drop(scheduler);

    wake.send();
}

/// Whether the page the running thread waited for was refused.
pub(crate) fn is_page_refused() -> bool {
    with_current(|slot| slot.page_wait == PageWait::Refused).unwrap_or(false)
}

/// Tells the live thread in `slot` to stop. The first reason stays. A thread
/// that is parked goes on, so that it can unwind.
pub(crate) fn mark(slot: usize, end: ThreadEnd) {
    let (holder, wake) = {
        let mut scheduler = SCHEDULER.lock();
        let (Some(entry), Some(copy)) = (scheduler.slots.get_mut(slot), MARKS.get(slot)) else {
            return;
        };
        entry.mark.get_or_insert(end);
        copy.fetch_or(IS_MARKED, Ordering::Release);
        if matches!(
            entry.state,
            ThreadState::Stopped(_) | ThreadState::Blocked(Block::CleanupTurn { .. })
        ) {
            return;
        }
        let wake = idle::Wake::for_threads(&scheduler, ThreadSet::only(slot));
        (scheduler.claims.holder(slot), wake)
    };

    match holder {
        // It can be in user mode, where only an interrupt makes it look.
        Some(cpu) => idle::nudge(cpu),
        None => wake.send(),
    }
}

pub(crate) enum ReportTarget {
    AtPort,
    MayRun,
}

/// Publishes a request and reads the thread's claim in the same scheduler hold.
pub(crate) fn request_report(slot: usize, target: ReportTarget) -> Option<cpu_state::CpuIndex> {
    let mut scheduler = SCHEDULER.lock();
    let (Some(entry), Some(copy)) = (scheduler.slots.get_mut(slot), MARKS.get(slot)) else {
        panic!("a report request names a missing scheduler slot");
    };

    copy.fetch_or(REPORT_REQUESTED, Ordering::Release);
    if matches!(target, ReportTarget::AtPort) {
        return None;
    }

    // This also covers the window between registering a page wait and parking.
    entry.is_woken = true;
    let blocked = matches!(
        entry.state,
        ThreadState::Blocked(Block::Page | Block::PageUntil(_))
    );
    let holder = scheduler.claims.holder(slot);
    let wake = idle::Wake::for_threads(&scheduler, ThreadSet::only(slot));
    drop(scheduler);

    if blocked && holder.is_none() {
        wake.send();
    }
    holder
}

/// Clears the request once a new report has satisfied it, in the same object hold.
pub(crate) fn report_published(slot: usize) {
    if let Some(copy) = MARKS.get(slot) {
        copy.fetch_and(!REPORT_REQUESTED, Ordering::Release);
    }
}

/// Whether the running thread owes a new report. This takes no lock.
#[inline]
pub(crate) fn report_requested() -> bool {
    MARKS
        .get(current_slot())
        .is_some_and(|copy| copy.load(Ordering::Acquire) & REPORT_REQUESTED != 0)
}

/// Whether the running thread has to stop. This takes no lock.
pub(crate) fn is_marked() -> bool {
    is_slot_marked(current_slot())
}

/// Whether the thread in `slot` has been marked to stop. This takes no lock.
pub(crate) fn is_slot_marked(slot: usize) -> bool {
    MARKS
        .get(slot)
        .is_some_and(|copy| copy.load(Ordering::Acquire) & IS_MARKED != 0)
}

/// Whether the running user thread belongs to a foreign process. Checked before
/// reading any syscall number.
pub(crate) fn is_foreign_thread() -> bool {
    let slot = current_slot();
    FOREIGN
        .get(slot)
        .unwrap_or_else(|| panic!("no foreign mark for slot {slot} (U6)"))
        .load(Ordering::Acquire)
}

/// The first code of a new thread, on its own stack. The switch to it ends here, before
/// the thread can stop and leave the CPU again.
pub(crate) fn begin_first_turn() {
    switch::finish();
}

/// The only place where a thread stops. The backend calls it, with interrupts
/// masked, directly before every entry to user mode: the first one, and each
/// return from a call, an interrupt, or a fault. It also calls it when the CPU
/// has refused such an entry. The thread's calls have
/// unwound by then, so it holds nothing but its stack, which the reaper frees
/// from the kernel thread (S4).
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

/// Timer preemption of a user thread that was interrupted in user mode (S1).
/// Called with interrupts disabled from the timer entry.
pub(crate) fn preempt() {
    leave(Leave::Ready);
}

/// Gives up the CPU (the `yield` syscall); returns when scheduled again, with
/// interrupts as they were (I8).
pub(crate) fn yield_now() {
    with_interrupts_masked(|| leave(Leave::Ready));
}

/// Lets another thread run, if the running one does not go on at once. Interrupts must
/// be masked.
fn leave(how: Leave) {
    if let Some(switch) = switch::choose(how) {
        switch::perform(switch);
    }
}

/// Gives up the CPU until something wakes the running thread or the condition
/// of `block` holds. Returns at once if that is so already. This check and the
/// choice of the next thread are one hold of the scheduler lock, and what comes
/// after it is seen by the last step of the switch.
/// Interrupts are as they were on return (I8). The caller holds no lock (S2).
pub(crate) fn park(block: Block) {
    synchronization::assert_no_lock("a park");

    with_interrupts_masked(|| leave(Leave::Parks(block)));
}

/// Runs `f`, which needs interrupts masked, and puts their state back. If `f`
/// switches, that is when the thread is switched in again. The rest of a system
/// call can take long, so it must not run with interrupts masked.
fn with_interrupts_masked<R>(f: impl FnOnce() -> R) -> R {
    let were_enabled = arch::interrupts_enabled();
    arch::disable_interrupts();

    let result = f();

    if were_enabled {
        arch::enable_interrupts();
    }
    result
}

/// For the kernel thread in tests: lets the user threads and the reaper run, or halts
/// until the next interrupt if they have nothing to do. On the stack of a user thread,
/// from a hook, it only halts.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_yield() {
    if !is_kernel_thread() {
        arch::disable_interrupts();
        arch::enable_interrupts_and_wait();
        return;
    }

    // One look before the bit is set, one after it, and the third one after the halt.
    let mut looks = 0;
    kernel_wait(|| {
        looks += 1;
        looks > 2
    });
}
