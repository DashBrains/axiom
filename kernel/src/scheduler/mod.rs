//! Preemptive round-robin scheduling of user threads and the kernel thread
//! (invariants S1–S7).
//!
//! There are nine threads: one per kernel stack slot for user threads, plus
//! the kernel thread (the boot context, which runs the cooperative executor
//! and the idle loop).
//!
//! - **Preemption:** the timer preempts a user thread only when it
//!   interrupted user mode (S1). Kernel code, including every syscall, is never
//!   preempted; it gives up the CPU only at explicit points (`yield`, a
//!   blocking syscall, exit, or the idle loop), holding no lock (S2).
//! - **The kernel thread:** it is always runnable, so every round-robin cycle
//!   reaches it. When it has nothing to do, it runs user threads before
//!   halting (S3).
//! - **Blocked threads:** they are never switched in until their condition
//!   holds (input available, a deadline reached, a child's thread
//!   finished, a channel wake, or the end of a page wait) (S6).

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use abi::AxiomError;
use object_arena::ObjectId;
use spin::Mutex;

use crate::arch::SaveArea;
use crate::arch::user::{self, UserEntry};
use crate::process::UserReturn;
use crate::process::usermode;
use crate::{arch, console};

pub(crate) mod clock;
pub(crate) mod task;

const USER_THREADS: usize = usermode::KERNEL_STACK_SLOTS;
const KERNEL_THREAD: usize = USER_THREADS;
const THREADS: usize = USER_THREADS + 1;

/// Why a thread is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Block {
    /// Until console input is available.
    Input,
    /// Until the tick count reaches this value.
    Until(u64),
    /// Until the user thread in this slot has finished (`wait`).
    Child(usize),
    /// Until a watched queue gets a message, gains room, or loses its
    /// peer (`receive`, `wait_any`, `channel_wait`), or the tick count
    /// reaches `deadline` (`u64::MAX` means no deadline). The channel sets
    /// the slot's wake flag.
    Message { deadline: u64 },
    /// Until the page wait that the thread registered is over
    /// ([`wait_for_page`]).
    Page,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadState {
    Free,
    Runnable,
    Running,
    Blocked(Block),
    /// Exited or faulted; waits for `reap` and never runs again (S4).
    Finished(UserReturn),
}

#[derive(Clone, Copy)]
struct Slot {
    state: ThreadState,
    /// Raw `ObjectId` of the owning process (0 for the kernel thread).
    process: u32,
    /// Address-space root to activate for this thread.
    root: u64,
    /// Has blocked in a console `read`: the console input belongs to this
    /// thread until its slot is freed (reaped or killed).
    console_reader: bool,
}

const FREE: Slot = Slot {
    state: ThreadState::Free,
    process: 0,
    root: 0,
    console_reader: false,
};

struct Scheduler {
    slots: [Slot; THREADS],
    current: usize,
}

static SCHEDULER: Mutex<Scheduler> = Mutex::new(Scheduler {
    slots: [FREE; THREADS],
    current: KERNEL_THREAD,
});

/// Saved kernel stack pointer of each thread that is not running.
static CONTEXTS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// The registers that only programs use, of each user thread that is not
/// running (I7). The kernel thread has none.
static SAVE_AREAS: [SaveArea; USER_THREADS] = [const { SaveArea::new() }; USER_THREADS];
/// The running thread, readable without the lock (from the timer).
static CURRENT: AtomicUsize = AtomicUsize::new(KERNEL_THREAD);
/// Timer ticks taken while each user thread was in user mode.
static TICKS_CHARGED: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// How many times each thread was switched in.
static SWITCH_INS: [AtomicU64; THREADS] = [const { AtomicU64::new(0) }; THREADS];
/// A fault can end a process with interrupts masked. Remember its id here
/// so task context can close the channel handles with interrupts enabled.
static CHANNEL_CLEANUP: [AtomicU32; USER_THREADS] = [const { AtomicU32::new(0) }; USER_THREADS];

pub(crate) fn clean_faulted_channels() {
    for pending in &CHANNEL_CLEANUP {
        let raw = pending.swap(0, Ordering::AcqRel);
        if raw != 0 {
            crate::process::close_ended_channels(ObjectId::from_raw(raw));
        }
    }
}

/// Per thread: a channel woke it. Set by senders and by a peer's
/// destruction, under the `OBJECTS` lock; read and cleared here. The flag,
/// not the scheduler lock, carries the wakeup, so the scheduler never needs
/// `OBJECTS` (A6), and a wake that comes before the thread blocks is kept
/// (S6).
static MESSAGE_WAKE: [AtomicBool; THREADS] = [const { AtomicBool::new(false) }; THREADS];

/// Per thread: the root of the address space in which it waits for a page,
/// [`NO_PAGE_WAIT`] if it does not wait or was woken, [`PAGE_REFUSED`], or
/// [`PAGE_TIMED_OUT`]. A system call registers here in the hold in which it
/// finds the page absent, so an event between that and the sleep is not lost
/// (S6). Only a root is ever replaced by an outcome, so the first one stays.
static PAGE_WAIT: [AtomicU64; THREADS] = [const { AtomicU64::new(NO_PAGE_WAIT) }; THREADS];
/// No page wait. Physical frame 0 is never handed out, so it is no root.
const NO_PAGE_WAIT: u64 = 0;
/// The page a thread waited for cannot be supplied. Roots are page-aligned,
/// so this is none of them.
const PAGE_REFUSED: u64 = u64::MAX;
/// The deadline passed before the page arrived.
const PAGE_TIMED_OUT: u64 = u64::MAX - 1;
/// Per thread: the tick count at which its page wait times out.
static PAGE_DEADLINE: [AtomicU64; THREADS] = [const { AtomicU64::new(u64::MAX) }; THREADS];

/// Registers the running boot context as the kernel thread.
pub(crate) fn init(kernel_root: u64) {
    let mut scheduler = SCHEDULER.lock();
    if let Some(slot) = scheduler.slots.get_mut(KERNEL_THREAD) {
        *slot = Slot {
            state: ThreadState::Running,
            process: 0,
            root: kernel_root,
            console_reader: false,
        };
    }
}

/// A user thread to make runnable.
pub(crate) struct NewThread<'a> {
    /// The thread's kernel stack slot, which is also its scheduler slot.
    pub slot: usize,
    pub process: ObjectId,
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
        area.reset();
    }
    store(&TICKS_CHARGED, slot, 0);
    store(&SWITCH_INS, slot, 0);
    if let Some(flag) = MESSAGE_WAKE.get(slot) {
        flag.store(false, Ordering::Release);
    }
    store(&PAGE_WAIT, slot, NO_PAGE_WAIT);
    *target = Slot {
        state: ThreadState::Runnable,
        process: process.to_raw(),
        root,
        console_reader: false,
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
pub(crate) fn state(slot: usize) -> ThreadState {
    SCHEDULER
        .lock()
        .slots
        .get(slot)
        .map_or(ThreadState::Free, |slot| slot.state)
}

/// Takes a finished thread's result and frees its scheduler slot.
pub(crate) fn reap(slot: usize) -> Option<UserReturn> {
    let mut scheduler = SCHEDULER.lock();
    let target = scheduler.slots.get_mut(slot)?;
    let ThreadState::Finished(result) = target.state else {
        return None;
    };

    *target = FREE;
    Some(result)
}

/// Removes a thread that is not running (its process is being destroyed),
/// so it is never switched in again (S5).
pub(crate) fn remove(slot: usize) {
    let mut scheduler = SCHEDULER.lock();
    let current = scheduler.current;
    if slot < USER_THREADS
        && slot != current
        && let Some(target) = scheduler.slots.get_mut(slot)
    {
        *target = FREE;
        store(&PAGE_WAIT, slot, NO_PAGE_WAIT);
    }
}

/// Whether a user thread has claimed console input: it has blocked in a
/// console `read` and has not been reaped or killed yet. Between its reads
/// it may be runnable, running, or blocked on something else, and the input
/// is still its own, so the kernel shell leaves input alone throughout.
pub(crate) fn console_input_claimed() -> bool {
    SCHEDULER
        .lock()
        .slots
        .iter()
        .any(|slot| slot.console_reader)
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

/// Clears the running thread's channel wake flag before it registers as a
/// waiter and blocks (`Block::Message`); a wake after this is kept.
pub(crate) fn prepare_message_wait() {
    if let Some(flag) = MESSAGE_WAKE.get(current_slot()) {
        flag.store(false, Ordering::Release);
    }
}

/// Wakes the threads whose slots are set in `waiters` from a channel wait.
/// A slot that is not waiting just keeps the flag, which its next wait
/// clears first.
pub(crate) fn wake_message_waiters(waiters: u16) {
    for (index, flag) in MESSAGE_WAKE.iter().enumerate().take(USER_THREADS) {
        if waiters & (1 << index) != 0 {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Registers the running thread as waiting for a page of the address space
/// `root` until the tick count `deadline`, which has not passed (`u64::MAX`:
/// never). The caller found the page absent in this same hold, and calls
/// [`wait_for_page`] next, once it holds no lock.
pub(crate) fn register_page_wait(root: u64, deadline: u64) {
    store(&PAGE_DEADLINE, current_slot(), deadline);
    store(&PAGE_WAIT, current_slot(), root);
}

/// Ends the page wait of every thread that waits in the address space
/// `root`: a page arrived, a mapping changed, or a handle was closed. Each
/// thread then checks its call again, so one wake too many does no harm.
pub(crate) fn wake_page_waiters(root: u64) {
    end_page_waits(root, NO_PAGE_WAIT);
}

/// Ends the page wait of every thread that waits in the address space
/// `root`, because its page cannot be supplied (the copy tests).
#[cfg(any(feature = "test-user-copy", feature = "test-msg-negative"))]
pub(crate) fn refuse_page_waiters(root: u64) {
    end_page_waits(root, PAGE_REFUSED);
}

/// Gives `outcome` to every page wait in the address space `root` that has
/// none yet. A wait whose deadline has passed times out instead.
fn end_page_waits(root: u64, outcome: u64) {
    for index in 0..THREADS {
        if load(&PAGE_WAIT, index) == root {
            settle_page_wait(index, outcome);
        }
    }
}

/// Stores a timeout for the thread in `index`, whose page wait has no outcome
/// yet, if its deadline has passed, and otherwise `outcome`.
fn settle_page_wait(index: usize, outcome: u64) {
    let outcome = if clock::ticks() >= load(&PAGE_DEADLINE, index) {
        PAGE_TIMED_OUT
    } else {
        outcome
    };
    store(&PAGE_WAIT, index, outcome);
}

/// Whether the page wait of the thread in `index` is over. Times it out if its
/// deadline has passed.
fn page_wait_is_over(index: usize) -> bool {
    let root = match load(&PAGE_WAIT, index) {
        NO_PAGE_WAIT | PAGE_REFUSED | PAGE_TIMED_OUT => return true,
        root => root,
    };

    settle_page_wait(index, root);
    load(&PAGE_WAIT, index) == PAGE_TIMED_OUT
}

/// How many threads are registered as waiting for a page (the copy tests).
#[cfg(feature = "test-user-copy")]
pub(crate) fn page_waits() -> usize {
    PAGE_WAIT
        .iter()
        .filter(|cell| cell.load(Ordering::Acquire) != NO_PAGE_WAIT)
        .count()
}

/// Blocks the running thread until the page wait it registered is over, and
/// removes the registration. Holds no lock (S2). `Ok` says only that the
/// caller must check again.
///
/// # Errors
///
/// `PageUnavailable` if the page cannot be supplied, and `TimedOut` if the
/// deadline of the registration passed first. What comes after the first of
/// these events changes nothing. `TimedOut` also if a wake came first and the
/// deadline has passed by now: a wake does not say which page arrived.
pub(crate) fn wait_for_page() -> Result<(), AxiomError> {
    block_current(Block::Page);

    let outcome = PAGE_WAIT.get(current_slot()).map_or(NO_PAGE_WAIT, |cell| {
        cell.swap(NO_PAGE_WAIT, Ordering::AcqRel)
    });
    match outcome {
        PAGE_REFUSED => Err(AxiomError::PageUnavailable),
        PAGE_TIMED_OUT => Err(AxiomError::TimedOut),
        _woken if clock::ticks() >= load(&PAGE_DEADLINE, current_slot()) => {
            Err(AxiomError::TimedOut)
        }
        _woken => Ok(()),
    }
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

/// Blocks the running user thread until `block` is satisfied; returns when
/// it has been switched back in, with interrupts as they were (I8). Holds no
/// lock (S2).
pub(crate) fn block_current(block: Block) {
    with_interrupts_masked(|| {
        set_current_state(ThreadState::Blocked(block));
        switch_to_next();
    });
}

/// Runs `switch`, which needs interrupts masked, and puts their state back
/// when the thread is switched in again. The rest of a system call can take
/// long, so it must not run with interrupts masked.
fn with_interrupts_masked(switch: impl FnOnce()) {
    let were_enabled = arch::interrupts_enabled();
    arch::disable_interrupts();

    switch();

    if were_enabled {
        arch::enable_interrupts();
        clean_faulted_channels();
    }
}

/// Ends the running user thread with `result` and switches away for good.
/// Its stack is reclaimed later, from another thread (S4).
pub(crate) fn finish_current(result: UserReturn) -> ! {
    arch::disable_interrupts();
    if CURRENT.load(Ordering::Acquire) >= USER_THREADS {
        panic!("the kernel thread cannot finish");
    }
    set_current_state(ThreadState::Finished(result));
    switch_to_next();
    panic!("a finished thread was resumed");
}

/// For the kernel thread, with interrupts disabled: runs the next runnable
/// user thread, if there is one, and returns `true` once the kernel thread is
/// scheduled again. Returns `false` if no user thread can run.
pub(crate) fn run_user_threads() -> bool {
    if CURRENT.load(Ordering::Acquire) != KERNEL_THREAD {
        return false;
    }
    switch_to_next()
}

/// For the kernel thread: lets user threads run, or halts until the next
/// interrupt if none can. Used by blocking kernel waits (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_yield() {
    arch::disable_interrupts();
    if run_user_threads() {
        arch::enable_interrupts();
        clean_faulted_channels();
    } else {
        arch::enable_interrupts_and_wait();
    }
}

fn set_current_state(state: ThreadState) {
    let mut scheduler = SCHEDULER.lock();
    let current = scheduler.current;
    if let Some(slot) = scheduler.slots.get_mut(current) {
        slot.state = state;
        if matches!(state, ThreadState::Finished(UserReturn::Fault(_)))
            && let Some(pending) = CHANNEL_CLEANUP.get(current)
        {
            pending.store(slot.process, Ordering::Release);
        }
        if state == ThreadState::Blocked(Block::Input) {
            slot.console_reader = true;
        }
    }
}

/// Whether the thread in `index` can run now; wakes a blocked thread whose
/// condition holds. `ended[i]` says whether slot `i` has finished (or was
/// freed, which a waiter rechecks).
fn ready(slot: &mut Slot, index: usize, ended: &[bool; THREADS]) -> bool {
    match slot.state {
        ThreadState::Runnable => true,
        ThreadState::Blocked(Block::Input) if console::input_available() => {
            slot.state = ThreadState::Runnable;
            true
        }
        ThreadState::Blocked(Block::Until(deadline)) if clock::ticks() >= deadline => {
            slot.state = ThreadState::Runnable;
            true
        }
        ThreadState::Blocked(Block::Child(child)) if ended.get(child).copied().unwrap_or(true) => {
            slot.state = ThreadState::Runnable;
            true
        }
        ThreadState::Blocked(Block::Message { deadline })
            if MESSAGE_WAKE
                .get(index)
                .is_some_and(|flag| flag.swap(false, Ordering::AcqRel))
                || clock::ticks() >= deadline =>
        {
            slot.state = ThreadState::Runnable;
            true
        }
        ThreadState::Blocked(Block::Page) if page_wait_is_over(index) => {
            slot.state = ThreadState::Runnable;
            true
        }
        // The kernel thread is always runnable when it is not running.
        ThreadState::Running => index == KERNEL_THREAD,
        ThreadState::Free | ThreadState::Blocked(_) | ThreadState::Finished(_) => false,
    }
}

/// Switches to the next ready thread after the current one, in round-robin
/// order. Returns `false` without switching if none is ready. Interrupts
/// must be disabled until the new thread is back in its own code. Only the
/// choice takes the scheduler lock, and it is released before the switch
/// (S2). The order of the steps is part of I7.
fn switch_to_next() -> bool {
    let (from, to, has_ended, process, root) = {
        let mut scheduler = SCHEDULER.lock();
        let from = scheduler.current;
        let ended: [bool; THREADS] = core::array::from_fn(|index| {
            scheduler.slots.get(index).is_none_or(|slot| {
                matches!(slot.state, ThreadState::Finished(_) | ThreadState::Free)
            })
        });
        let next = (1..THREADS)
            .map(|step| (from + step) % THREADS)
            .find(|&index| {
                scheduler
                    .slots
                    .get_mut(index)
                    .is_some_and(|slot| ready(slot, index, &ended))
            });
        let Some(to) = next else {
            return false;
        };
        let mut has_ended = false;
        if let Some(slot) = scheduler.slots.get_mut(from) {
            has_ended = matches!(slot.state, ThreadState::Finished(_));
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
        (from, to, has_ended, process, root)
    };

    if !has_ended && let Some(area) = SAVE_AREAS.get(from) {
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
    // thread's process: a process is removed from the scheduler before its
    // address space is destroyed (S5), and every address space shares the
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
