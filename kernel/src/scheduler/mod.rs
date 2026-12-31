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
//! - **The kernel thread:** it is always runnable, so every round-robin cycle
//!   reaches it. When it has nothing to do, it runs user threads before
//!   halting (S3).
//! - **Blocked threads:** they are never switched in until something wakes them,
//!   they are marked, or their condition holds: input or a time (S6).
//! - **Stops:** a mark tells a thread to stop, and is never cleared. The switch
//!   does not look at it. A thread stops only in [`stop_if_marked`], on its way
//!   to user mode, when its kernel stack is unwound (S4, S5).

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use abi::AxiomError;
use object_arena::ObjectId;

use crate::arch::SaveArea;
use crate::arch::user::{self, UserEntry};
use crate::objects::reaper;
use crate::process::usermode;
use crate::synchronization::{self, Lock, LockName};
use crate::{arch, console};

pub(crate) mod clock;
pub(crate) mod task;
mod thread_set;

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
    /// Until the reset of a device ends, or the tick count reaches `deadline`
    /// (`u64::MAX`: never).
    Device { deadline: u64 },
    /// Until an entry of a wait set is ready, or the tick count reaches `deadline`
    /// (`u64::MAX`: never).
    Set { deadline: u64 },
    /// Until a wake for a word chooses the thread or its mapping ends, or the
    /// tick count reaches `deadline` (`u64::MAX`: never).
    Word { deadline: u64 },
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

    /// Whether the condition of the wait holds. Input and time set no wake
    /// flag, so they are looked at here.
    fn holds(self) -> bool {
        match self {
            Self::Input => console::input_available(),
            Self::Until(deadline)
            | Self::Message { deadline }
            | Self::Process { deadline }
            | Self::PageUntil(deadline)
            | Self::Thread { deadline }
            | Self::Device { deadline }
            | Self::Set { deadline }
            | Self::Word { deadline } => clock::ticks() >= deadline,
            Self::Page => false,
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
    /// It waits until this tick count (`u64::MAX`: without end).
    Until(u64),
    /// The page cannot be supplied. That was known before the deadline.
    Refused,
}

#[derive(Clone, Copy)]
struct Slot {
    state: ThreadState,
    /// Raw `ObjectId` of the owning process (0 for the kernel thread).
    process: u32,
    /// Raw `ObjectId` of the thread (0 for the kernel thread).
    thread: u32,
    /// Address-space root to activate for this thread.
    root: u64,
    /// Something changed for the thread since [`clear_wake`].
    is_woken: bool,
    page_wait: PageWait,
    /// Set once the thread has to stop. Never cleared.
    mark: Option<ThreadEnd>,
}

const FREE: Slot = Slot {
    state: ThreadState::Free,
    process: 0,
    thread: 0,
    root: 0,
    is_woken: false,
    page_wait: PageWait::None,
    mark: None,
};

impl Slot {
    /// Whether the thread goes on after a wait: something woke it, it has to
    /// stop, or its condition holds.
    fn is_over(&self, block: Block) -> bool {
        self.is_woken || self.mark.is_some() || block.holds()
    }
}

struct Scheduler {
    slots: [Slot; THREADS],
    current: usize,
}

static SCHEDULER: Lock<Scheduler> = Lock::new(
    LockName::Scheduler,
    Scheduler {
        slots: [FREE; THREADS],
        current: KERNEL_THREAD,
    },
);

/// Saved kernel stack pointer of each thread that is not running.
static CONTEXTS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// The registers that only programs use, of each user thread that is not
/// running, and the thread pointer of each (I7). The kernel thread has none.
static SAVE_AREAS: [SaveArea; USER_THREADS] = [const { SaveArea::new() }; USER_THREADS];
/// The running thread, readable without the lock (from the timer).
static CURRENT: AtomicUsize = AtomicUsize::new(KERNEL_THREAD);
/// Timer ticks taken while each user thread was in user mode.
static TICKS_CHARGED: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// How many times each thread was switched in.
static SWITCH_INS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// Registers the running boot context as the kernel thread.
pub(crate) fn init(kernel_root: u64) {
    let mut scheduler = SCHEDULER.lock();
    if let Some(slot) = scheduler.slots.get_mut(KERNEL_THREAD) {
        *slot = Slot {
            state: ThreadState::Running,
            root: kernel_root,
            ..FREE
        };
    }
}

/// A user thread to make runnable.
pub(crate) struct NewThread<'a> {
    /// The thread's kernel stack slot, which is also its scheduler slot.
    pub slot: usize,
    pub process: ObjectId,
    pub thread: ObjectId,
    /// Root of the process's address space.
    pub root: u64,
    /// Where the thread enters user mode on its first switch-in.
    pub entry: &'a UserEntry,
}

/// Makes the thread runnable in its slot.
pub(crate) fn start(thread: NewThread<'_>) -> Result<(), AxiomError> {
    let NewThread {
        slot,
        process,
        thread,
        root,
        entry,
    } = thread;
    if slot >= USER_THREADS {
        return Err(AxiomError::InvalidArgument);
    }

    let mut scheduler = SCHEDULER.lock();
    let target = scheduler
        .slots
        .get_mut(slot)
        .ok_or(AxiomError::InvalidArgument)?;
    if target.state != ThreadState::Free {
        return Err(AxiomError::Busy);
    }

    // SAFETY: the slot is free, so its kernel stack (mapped by
    // `usermode::init` and owned by this thread's `Thread` object) is not in
    // use by any thread.
    let saved_stack = unsafe { user::prepare_user_stack(usermode::kernel_stack_top(slot), entry)? };
    store(&CONTEXTS, slot, saved_stack);
    if let Some(area) = SAVE_AREAS.get(slot) {
        area.reset(entry.thread_pointer);
    }
    store(&TICKS_CHARGED, slot, 0);
    store(&SWITCH_INS, slot, 0);
    *target = Slot {
        state: ThreadState::Runnable,
        process: process.to_raw(),
        thread: thread.to_raw(),
        root,
        ..FREE
    };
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

/// State of a user thread slot.
#[cfg(feature = "qemu-test")]
pub(crate) fn state(slot: usize) -> ThreadState {
    SCHEDULER
        .lock()
        .slots
        .get(slot)
        .map_or(ThreadState::Free, |slot| slot.state)
}

/// A thread that has left its slot.
pub(crate) struct StoppedThread {
    pub slot: usize,
    pub thread: ObjectId,
    pub process: ObjectId,
    pub end: ThreadEnd,
}

/// Takes a stopped thread out of the scheduler and frees its slot.
pub(crate) fn take_stopped() -> Option<StoppedThread> {
    let mut scheduler = SCHEDULER.lock();
    scheduler
        .slots
        .iter_mut()
        .enumerate()
        .find_map(|(slot, entry)| {
            let ThreadState::Stopped(end) = entry.state else {
                return None;
            };
            let Slot {
                thread, process, ..
            } = core::mem::replace(entry, FREE);
            Some(StoppedThread {
                slot,
                thread: ObjectId::from_raw(thread),
                process: ObjectId::from_raw(process),
                end,
            })
        })
}

/// Whether [`take_stopped`] would find a thread.
pub(crate) fn has_stopped_thread() -> bool {
    SCHEDULER
        .lock()
        .slots
        .iter()
        .any(|slot| matches!(slot.state, ThreadState::Stopped(_)))
}

/// Counts a timer tick against the running user thread. Lock-free; called by
/// the timer interrupt handler.
pub(crate) fn charge_tick() {
    let current = CURRENT.load(Ordering::Acquire);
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
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(dead_code, reason = "only the test kernels read the switch-in count")
)]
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
    CURRENT.load(Ordering::Acquire)
}

/// The object of the running user thread.
pub(crate) fn current_thread() -> ObjectId {
    ObjectId::from_raw(with_current(|slot| slot.thread).unwrap_or(0))
}

/// `thread_set_pointer`: sets the thread pointer of the running thread. The next
/// instruction of the program sees it.
///
/// # Errors
///
/// `InvalidArgument` for a value that no thread can have.
pub(crate) fn set_thread_pointer(value: u64) -> Result<(), AxiomError> {
    let area = SAVE_AREAS.get(current_slot()).ok_or(AxiomError::Busy)?;
    with_interrupts_masked(|| {
        // SAFETY: interrupts are masked, and this is the area of the running
        // thread, which no switch touches before the call returns.
        unsafe { area.set_thread_pointer(value) }
    })
}

/// Whether the kernel thread runs, and not a user thread.
pub(crate) fn is_kernel_thread() -> bool {
    current_slot() == KERNEL_THREAD
}

/// Runs `f` on the running thread's slot.
fn with_current<R>(f: impl FnOnce(&mut Slot) -> R) -> Option<R> {
    let mut scheduler = SCHEDULER.lock();
    let current = scheduler.current;
    scheduler.slots.get_mut(current).map(f)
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
pub(crate) fn expect_page(deadline: u64) {
    with_current(|slot| slot.page_wait = PageWait::Until(deadline));
}

/// Wakes `threads`: something changed that they wait for. Each checks its call
/// again, so one wake too many does no harm.
pub(crate) fn wake(threads: ThreadSet) {
    let mut scheduler = SCHEDULER.lock();
    for (index, slot) in scheduler.slots.iter_mut().enumerate() {
        if threads.contains(index) {
            slot.is_woken = true;
        }
    }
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
        Some(Member {
            thread: ObjectId::from_raw(slot.thread),
            is_marked: slot.mark.is_some(),
        })
    })
}

/// Wakes `threads`, because no page can be supplied. This ends the call of a
/// thread that waits for a page, unless its deadline has passed, whether it has
/// parked, has not parked yet, or can run again. A thread that waits for the
/// change of a mapping looks again.
#[cfg(any(
    feature = "test-futex",
    feature = "test-user-copy",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-timers",
    feature = "test-waitset"
))]
pub(crate) fn refuse_page(threads: ThreadSet) {
    let mut scheduler = SCHEDULER.lock();
    for (index, slot) in scheduler.slots.iter_mut().enumerate() {
        if threads.contains(index) {
            if matches!(slot.page_wait, PageWait::Until(deadline) if clock::ticks() < deadline) {
                slot.page_wait = PageWait::Refused;
            }
            slot.is_woken = true;
        }
    }
}

/// Whether the page the running thread waited for was refused.
pub(crate) fn is_page_refused() -> bool {
    with_current(|slot| slot.page_wait == PageWait::Refused).unwrap_or(false)
}

/// Tells the live thread in `slot` to stop. The first reason stays. A thread
/// that is parked goes on, so that it can unwind.
pub(crate) fn mark(slot: usize, end: ThreadEnd) {
    let mut scheduler = SCHEDULER.lock();
    if let Some(slot) = scheduler.slots.get_mut(slot) {
        slot.mark.get_or_insert(end);
    }
}

/// Whether the running thread has to stop.
pub(crate) fn is_marked() -> bool {
    with_current(|slot| slot.mark.is_some()).unwrap_or(false)
}

/// The only place where a thread stops. The backend calls it, with interrupts
/// masked, directly before every entry to user mode: the first one, and each
/// return from a call, an interrupt, or a fault. The thread's calls have
/// unwound by then, so it holds nothing but its stack, which the reaper frees
/// from the kernel thread (S4).
pub(crate) fn stop_if_marked() {
    synchronization::assert_no_lock("the return to user mode");

    let has_stopped = with_current(|slot| {
        let Some(end) = slot.mark else {
            return false;
        };
        slot.state = ThreadState::Stopped(end);
        true
    });
    if has_stopped != Some(true) {
        return;
    }

    switch_to_next();
    panic!("a stopped thread was resumed (S4)");
}

/// Timer preemption of a user thread that was interrupted in user mode (S1).
/// Called with interrupts disabled from the timer entry.
pub(crate) fn preempt() {
    switch_to_next();
}

/// Gives up the CPU (the `yield` syscall); returns when scheduled again, with
/// interrupts as they were (I8).
pub(crate) fn yield_now() {
    with_interrupts_masked(|| {
        switch_to_next();
    });
}

/// Gives up the CPU until something wakes the running thread or the condition
/// of `block` holds. Returns at once if that is so already. With interrupts
/// masked, no input and no tick can come between this check and the switch.
/// Interrupts are as they were on return (I8). The caller holds no lock (S2).
pub(crate) fn park(block: Block) {
    synchronization::assert_no_lock("a park");

    with_interrupts_masked(|| {
        let parks = with_current(|slot| {
            if slot.is_over(block) {
                return false;
            }
            slot.state = ThreadState::Blocked(block);
            true
        });
        if parks == Some(true) {
            switch_to_next();
        }
    });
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

/// Lets the kernel thread's turn go round: runs the user threads, and then the
/// reaper. Returns `false`, with interrupts still disabled, if there was
/// nothing to do. Called with interrupts disabled and no lock held.
pub(crate) fn run_user_threads() -> bool {
    if !is_kernel_thread() {
        return false;
    }
    if !switch_to_next() && !reaper::has_work() {
        return false;
    }

    arch::enable_interrupts();
    reaper::run();
    true
}

/// For the kernel thread: lets user threads run, or halts until the next
/// interrupt if none can. A kernel call that waits for a process uses it.
pub(crate) fn kernel_yield() {
    arch::disable_interrupts();
    if !run_user_threads() {
        arch::enable_interrupts_and_wait();
    }
}

/// Whether the thread in `index` can run now; wakes a blocked thread whose
/// wait is over.
fn ready(slot: &mut Slot, index: usize) -> bool {
    match slot.state {
        ThreadState::Runnable => true,
        ThreadState::Blocked(block) => {
            let is_over = slot.is_over(block);
            if is_over {
                slot.state = ThreadState::Runnable;
            }
            is_over
        }
        // The kernel thread is always runnable when it is not running.
        ThreadState::Running => index == KERNEL_THREAD,
        ThreadState::Free | ThreadState::Stopped(_) => false,
    }
}

/// Switches to the next ready thread after the current one, in round-robin
/// order. Returns `false` without switching if none is ready. Interrupts
/// must be disabled until the new thread is back in its own code. Only the
/// choice takes the scheduler lock, and it is released before the switch
/// (S2). The order of the steps is part of I7.
fn switch_to_next() -> bool {
    synchronization::assert_no_lock("a switch");

    let (from, to, has_stopped, process, root) = {
        let mut scheduler = SCHEDULER.lock();
        let from = scheduler.current;
        let next = (1..THREADS)
            .map(|step| (from + step) % THREADS)
            .find(|&index| {
                scheduler
                    .slots
                    .get_mut(index)
                    .is_some_and(|slot| ready(slot, index))
            });
        let Some(to) = next else {
            return false;
        };
        let mut has_stopped = false;
        if let Some(slot) = scheduler.slots.get_mut(from) {
            has_stopped = matches!(slot.state, ThreadState::Stopped(_));
            if slot.state == ThreadState::Running {
                slot.state = ThreadState::Runnable;
            }
        }
        let Some(target) = scheduler.slots.get_mut(to) else {
            return false;
        };
        target.state = ThreadState::Running;
        let (process, root) = (target.process, target.root);
        scheduler.current = to;
        (from, to, has_stopped, process, root)
    };

    if !has_stopped && let Some(area) = SAVE_AREAS.get(from) {
        // SAFETY: interrupts are disabled. The area belongs to the thread
        // that is switched out, which cannot run before the save is complete.
        unsafe { area.save() };
    }
    if let Some(area) = SAVE_AREAS.get(to) {
        // SAFETY: interrupts are disabled. The area belongs to the thread
        // that is switched in, and the registers of the last user thread are
        // saved: above, or when that thread was switched out.
        unsafe { area.load() };
        // SAFETY: the slot's kernel stack is mapped and belongs to the thread
        // being switched in; no user code runs until that thread resumes.
        unsafe { arch::set_kernel_entry_stack(usermode::kernel_stack_top(to)) };
    }
    // SAFETY: `root` is the kernel's table or the live address space of the
    // thread's process: a live thread keeps its process, and with it the
    // address space (S5), and every address space shares the
    // kernel half (P6), so this code stays mapped.
    unsafe { arch::switch_address_space(root) };

    CURRENT.store(to, Ordering::Release);
    if let Some(cell) = SWITCH_INS.get(to) {
        cell.fetch_add(1, Ordering::Relaxed);
    }
    crate::syscall::set_running(process);

    let (Some(save), Some(next)) = (CONTEXTS.get(from), CONTEXTS.get(to)) else {
        return false;
    };
    // SAFETY: interrupts are disabled; `save` is the current thread's cell,
    // and `next` holds a stack pointer saved by `switch_context` or prepared
    // by `prepare_user_stack` for a thread that is not running. The kernel
    // entry stack and address space are set for it above.
    unsafe { user::switch_context(save.as_ptr(), next.load(Ordering::Acquire)) };
    true
}
