//! Jobs that check the lifetime of detached threads and their results.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::hint::black_box;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use user_runtime::abi::{AxiomError, Handle};
use user_runtime::thread::{self, JoinHandle};
use user_runtime::{
    Deadline, Mutex, OwnedHandle, close_quietly, thread_exit, thread_self, thread_wait, yield_now,
};

use crate::jobs::{Outcome, expect, step, wait_until, word_at_pointer};
use crate::{THREAD_BYTES, fill_handles, held, own_space};

// Sync even for a result that can move between threads but cannot be shared.
const _: fn() = || {
    fn require_sync<T: Sync>() {}
    require_sync::<JoinHandle<Cell<u64>>>();
};

static OBSERVER: Mutex<Option<Result<OwnedHandle, AxiomError>>> = Mutex::new(None);

/// Only one worker at a time is allowed to publish an observation handle.
pub(crate) fn publish_observer() {
    *OBSERVER.lock() = Some(thread_self());
}

pub(crate) fn take_observer() -> Result<OwnedHandle, String> {
    loop {
        let observer = OBSERVER.lock().take();
        if let Some(observer) = observer {
            return step("observe", observer);
        }
        yield_now();
    }
}

/// An observation handle tells the fixture exactly when a worker stopped.
/// Dropping it does not act on the runtime's detached list.
pub(crate) fn observed<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<(JoinHandle<T>, OwnedHandle), String> {
    let thread = step(
        "spawn",
        thread::spawn(move || {
            publish_observer();
            work()
        }),
    )?;
    Ok((thread, take_observer()?))
}

pub(crate) fn stopped(observer: OwnedHandle) -> Outcome {
    step(
        "wait for the thread",
        thread_wait(&observer, Deadline::NEVER),
    )?;
    Ok(())
}

/// Gives the runtime one more operation after the threads have stopped.
pub(crate) fn reap() -> Outcome {
    step(
        "join a last thread",
        step("spawn a last thread", thread::spawn(|| ()))?.join(),
    )
}

pub(crate) fn in_batches(count: usize) -> Outcome {
    const BATCH: usize = 8;
    static TURN: AtomicUsize = AtomicUsize::new(0);

    let before = held()?;
    for first in (0..count).step_by(BATCH) {
        let batch = BATCH.min(count - first);
        // Zero keeps every worker in this batch live until all are detached.
        TURN.store(0, Ordering::Relaxed);
        for index in 1..=batch {
            let handle = step(
                "spawn a worker in the batch",
                thread::spawn(move || {
                    // This gate only controls when the worker can exit.
                    wait_until(|| TURN.load(Ordering::Relaxed) == index);
                    publish_observer();
                }),
            )?;
            drop(handle);
        }
        for index in 1..=batch {
            // Use one observation handle at a time, beside the detached handles.
            TURN.store(index, Ordering::Relaxed);
            stopped(take_observer()?)?;
        }
    }
    reap()?;
    expect("what is held after the detach batches", held()?, before)
}

/// A sweep must pass a live item even when a stopped item follows it.
pub(crate) fn mixed() -> Outcome {
    static EARLY: AtomicBool = AtomicBool::new(false);
    static LATE: AtomicBool = AtomicBool::new(false);

    let (mapped, slots) = held()?;
    for early_first in [true, false] {
        // Reset both gates after waiting for the preceding workers to stop.
        EARLY.store(false, Ordering::Relaxed);
        LATE.store(false, Ordering::Relaxed);
        let (early, early_stop) = observed(|| wait_until(|| EARLY.load(Ordering::Relaxed)))?;
        let (late, late_stop) = observed(|| wait_until(|| LATE.load(Ordering::Relaxed)))?;
        let order = if early_first {
            [early, late]
        } else {
            [late, early]
        };
        for handle in order {
            drop(handle);
        }

        // End one worker after both entries are on the list.
        EARLY.store(true, Ordering::Relaxed);
        stopped(early_stop)?;
        let collector = step("spawn to scan the mixed list", thread::spawn(|| ()))?;
        let during = held()?;
        // The late worker stays on the list until this gate opens.
        LATE.store(true, Ordering::Relaxed);
        stopped(late_stop)?;
        step("join the collector", collector.join())?;
        expect(
            "one sweep passes the live entry",
            during,
            (mapped + 2 * THREAD_BYTES, slots - 3),
        )?;
        expect("both entries are gone", held()?, (mapped, slots))?;
    }
    Ok(())
}

pub(crate) fn itself() -> Outcome {
    static OWN: AtomicPtr<JoinHandle<()>> = AtomicPtr::new(ptr::null_mut());
    let before = held()?;
    let (thread, observer) = observed(|| {
        // Acquire sees the published Box before the closure takes ownership.
        wait_until(|| !OWN.load(Ordering::Acquire).is_null());
        // The only receiver takes the pointer once. The prior load acquired it.
        let own = OWN.swap(ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: the pointer came from Box::into_raw and is owned by this thread.
        drop(unsafe { Box::from_raw(own) });
    })?;

    // Release publishes the Box to the thread that owns the handle.
    OWN.store(Box::into_raw(Box::new(thread)), Ordering::Release);
    stopped(observer)?;
    reap()?;
    expect("what is held after self detach", held()?, before)
}

static NESTED_DROPS: AtomicUsize = AtomicUsize::new(0);
static NESTED_IN_PLACE: AtomicBool = AtomicBool::new(true);
static LAST_FRAME: AtomicUsize = AtomicUsize::new(0);
static LEVEL_BYTES: AtomicUsize = AtomicUsize::new(0);

struct Nested {
    bytes: [u8; 8192],
    next: Option<JoinHandle<Self>>,
}

impl Drop for Nested {
    fn drop(&mut self) {
        black_box(&self.bytes);
        let local = black_box(0u8);
        let local = black_box(&local);
        let address = ptr::from_ref(local).addr();
        // Sample the same point in each destructor, on this one thread.
        let previous = LAST_FRAME.swap(address, Ordering::Relaxed);
        if previous != 0 {
            LEVEL_BYTES.fetch_max(previous.abs_diff(address), Ordering::Relaxed);
        }
        let on_heap = own_space().is_ok_and(|space| {
            let stack = space.query(address as u64);
            let result = space.query(ptr::from_ref(self).addr() as u64);
            matches!((stack, result), (Ok(stack), Ok(result)) if stack.start != result.start)
        });

        // These atomics record the outcome only. This test drops the chain
        // synchronously after each worker has stopped.
        NESTED_IN_PLACE.fetch_and(on_heap, Ordering::Relaxed);
        NESTED_DROPS.fetch_add(1, Ordering::Relaxed);
        drop(self.next.take());
    }
}

pub(crate) fn nested(console: Option<Handle>) -> Outcome {
    let before = held()?;
    let mut chain = None;
    for byte in 0..8 {
        let next = chain;
        let (handle, observer) = observed(move || Nested {
            bytes: [byte; 8192],
            next,
        })?;
        stopped(observer)?;
        chain = Some(handle);
    }

    drop(chain);
    if let Some(console) = console {
        // Read the measurement after the entire synchronous chain has dropped.
        let bytes = LEVEL_BYTES.load(Ordering::Relaxed);
        user_runtime::println!(
            user_runtime::Out(console),
            "threadtest: nested result drop uses {} stack bytes per level",
            bytes
        );
    }
    expect(
        "every nested result dropped",
        NESTED_DROPS.load(Ordering::Relaxed),
        8,
    )?;
    expect(
        "each result stayed off the dropping stack",
        NESTED_IN_PLACE.load(Ordering::Relaxed),
        true,
    )?;
    expect(
        "what is held after dropping nested results",
        held()?,
        before,
    )
}

pub(crate) fn destructor_lock() -> Outcome {
    static LOCK: Mutex<()> = Mutex::new(());
    static CAN_RETURN: AtomicBool = AtomicBool::new(false);
    static DROPPED: AtomicBool = AtomicBool::new(false);

    struct NeedsLock;
    impl Drop for NeedsLock {
        fn drop(&mut self) {
            let _lock = LOCK.lock();
            // Only records that the destructor ran.
            DROPPED.store(true, Ordering::Relaxed);
        }
    }

    let (handle, observer) = observed(|| {
        // Make the handle drop release its reference before the result exists.
        wait_until(|| CAN_RETURN.load(Ordering::Relaxed));
        NeedsLock
    })?;
    drop(handle);
    CAN_RETURN.store(true, Ordering::Relaxed);
    stopped(observer)?;

    // A reaper that runs the stopped worker's destructor deadlocks here.
    let lock = LOCK.lock();
    let collector = step(
        "spawn while holding the result's lock",
        thread::spawn(|| ()),
    )?;
    drop(lock);
    step("join the collector", collector.join())?;
    expect(
        "the unused result was destroyed",
        DROPPED.load(Ordering::Relaxed),
        true,
    )
}

pub(crate) fn destructor_exit() -> Outcome {
    static CAN_RETURN: AtomicBool = AtomicBool::new(false);

    struct Exits;
    impl Drop for Exits {
        fn drop(&mut self) {
            thread_exit(7);
        }
    }

    let (mapped, slots) = held()?;
    let (handle, observer) = observed(|| {
        // Make the worker the last owner before it can return.
        wait_until(|| CAN_RETURN.load(Ordering::Relaxed));
        Exits
    })?;
    drop(handle);
    CAN_RETURN.store(true, Ordering::Relaxed);
    stopped(observer)?;
    reap()?;
    expect(
        "a worker stopped in its destructor keeps its range",
        held()?,
        (mapped + THREAD_BYTES, slots),
    )?;

    let (handle, observer) = observed(|| Exits)?;
    stopped(observer)?;
    let (dropper, observer) = observed(move || drop(handle))?;
    stopped(observer)?;
    drop(dropper);
    reap()?;
    expect(
        "a destructor that exits while dropping loses no list entry",
        held()?,
        (mapped + 2 * THREAD_BYTES, slots),
    )
}

/// Fills the handle table right before a spawn that can reclaim two slots.
pub(crate) fn spawn_at_limit() -> Outcome {
    static OPEN: AtomicBool = AtomicBool::new(false);
    let before = held()?;
    let work = || {
        // Prevent reclamation until both handles are on the detached list.
        wait_until(|| OPEN.load(Ordering::Relaxed));
    };
    let (first, first_stop) = observed(work)?;
    let (second, second_stop) = observed(work)?;
    drop(first);
    drop(second);
    // Once detached, both threads can finish and their observers can close.
    OPEN.store(true, Ordering::Relaxed);
    stopped(first_stop)?;
    stopped(second_stop)?;

    // The new thread needs one slot for its handle and one to map its stack.
    let fillers = fill_handles();
    let refused = thread_self().err();
    let spawned = thread::spawn(|| ());
    fillers.into_iter().for_each(close_quietly);
    expect(
        "a full handle table",
        refused,
        Some(AxiomError::OutOfMemory),
    )?;
    step(
        "join the new thread",
        step("spawn at the limit", spawned)?.join(),
    )?;
    expect("what is held after spawning at the limit", held()?, before)
}

pub(crate) fn early() -> Outcome {
    let (mapped, slots) = held()?;
    let (thread, observer) = observed(|| -> () { thread_exit(5) })?;
    drop(thread);
    stopped(observer)?;
    reap()?;
    expect(
        "the early exit kept only its range",
        held()?,
        (mapped + THREAD_BYTES, slots),
    )
}

pub(crate) fn no_heap() -> Outcome {
    static CONTINUE: AtomicBool = AtomicBool::new(false);
    let before = held()?;
    let (thread, observer) = observed(|| {
        // Only controls whether the worker can return.
        wait_until(|| CONTINUE.load(Ordering::Relaxed));
    })?;

    // Fill the handle table so no new segment can be mapped. Use stack space
    // for the bookkeeping and take progressively smaller pieces of the heap.
    let handles = fill_handles();
    let mut pieces = [const { Vec::<u8>::new() }; 128];
    let mut bytes = 64 * 1024;
    for piece in &mut pieces {
        while bytes > 0 && piece.try_reserve_exact(bytes).is_err() {
            bytes /= 2;
        }
        if bytes == 0 {
            break;
        }
    }
    let empty = Vec::<u8>::new().try_reserve_exact(1).is_err();
    drop(thread);

    handles.into_iter().for_each(close_quietly);
    drop(pieces);
    // Let the worker finish after testing the drop under pressure.
    CONTINUE.store(true, Ordering::Relaxed);
    stopped(observer)?;
    reap()?;
    expect("a heap allocation was refused", empty, true)?;
    expect(
        "what is held after a drop on an empty heap",
        held()?,
        before,
    )
}

/// Drops one handle to a running thread and one to a thread that has stopped.
pub(crate) fn dropped() -> Outcome {
    static DROPPER: AtomicU64 = AtomicU64::new(0);
    static WORKER: AtomicU64 = AtomicU64::new(0);
    static OPEN: AtomicBool = AtomicBool::new(false);

    struct WhereDropped;
    impl Drop for WhereDropped {
        fn drop(&mut self) {
            // The thread pointer identifies the calling thread. The observer's
            // wait, or drop returning on this thread, orders the read.
            DROPPER.store(word_at_pointer(0), Ordering::Relaxed);
        }
    }

    let (mapped, slots) = held()?;
    let collector = step("spawn a later join", thread::spawn(|| ()))?;
    let (thread, observer) = observed(|| {
        // The worker cannot return before the test checks the live counts.
        wait_until(|| OPEN.load(Ordering::Relaxed));
        WORKER.store(word_at_pointer(0), Ordering::Relaxed);
        WhereDropped
    })?;
    drop(thread);
    let (during, remaining) = held()?;
    expect(
        "the live detached thread still holds its stack",
        during,
        mapped + 2 * THREAD_BYTES,
    )?;
    expect("the live handles remain", remaining, slots - 3)?;
    expect(
        "the result is still live",
        DROPPER.load(Ordering::Relaxed),
        0,
    )?;

    // The worker has the final reference to its result.
    OPEN.store(true, Ordering::Relaxed);
    stopped(observer)?;
    let dropper = DROPPER.load(Ordering::Relaxed);
    expect(
        "the live worker drops its result",
        dropper,
        WORKER.load(Ordering::Relaxed),
    )?;
    expect("the destructor ran before collection", dropper != 0, true)?;
    step("join a later thread", collector.join())?;
    expect("what is held after the join", held()?, (mapped, slots))?;

    let (thread, observer) = observed(|| WhereDropped)?;
    stopped(observer)?;
    drop(thread);
    expect(
        "the caller drops an already stopped worker's result",
        DROPPER.load(Ordering::Relaxed),
        word_at_pointer(0),
    )?;
    expect("what is held after both", held()?, (mapped, slots))
}
