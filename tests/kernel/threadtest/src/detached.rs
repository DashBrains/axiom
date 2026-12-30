//! Jobs that check the lifetime of detached threads and their results.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use user_runtime::thread::{self, JoinHandle};
use user_runtime::{
    Deadline, Mutex, OwnedHandle, close_quietly, thread_exit, thread_self, thread_wait,
};

use crate::jobs::{Outcome, expect, step, wait_until};
use crate::{THREAD_BYTES, Witness, fill_handles, held};

/// A separate observation handle tells the fixture exactly when a worker has
/// stopped. Dropping it does not act on the runtime's detached list.
pub(crate) fn observed<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<(JoinHandle<T>, OwnedHandle), alloc::string::String> {
    static OBSERVER: Mutex<Option<Result<OwnedHandle, user_runtime::abi::AxiomError>>> =
        Mutex::new(None);

    let thread = step(
        "spawn",
        thread::spawn(move || {
            *OBSERVER.lock() = Some(thread_self());
            work()
        }),
    )?;
    loop {
        let observer = OBSERVER.lock().take();
        if let Some(observer) = observer {
            return Ok((thread, step("observe", observer)?));
        }
        user_runtime::yield_now();
    }
}

pub(crate) fn stopped(observer: OwnedHandle) -> Outcome {
    step(
        "wait for the thread",
        thread_wait(&observer, Deadline::NEVER),
    )?;
    Ok(())
}

/// Gives the runtime one more operation after the threads have stopped.
fn reap() -> Outcome {
    step(
        "join a last thread",
        step("spawn a last thread", thread::spawn(|| ()))?.join(),
    )
}

pub(crate) fn in_turn(count: usize) -> Outcome {
    let before = held()?;
    for _ in 0..count {
        let (thread, observer) = observed(|| ())?;
        drop(thread);
        stopped(observer)?;
    }
    reap()?;
    expect("what is held after serial detach", held()?, before)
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

pub(crate) fn nested() -> Outcome {
    let before = held()?;
    let (inner, inner_stop) = observed(|| 42)?;
    let (outer, outer_stop) = observed(move || inner)?;
    stopped(inner_stop)?;
    stopped(outer_stop)?;
    drop(outer);

    expect(
        "what is held after dropping the nested result",
        held()?,
        before,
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
        Some(user_runtime::abi::AxiomError::OutOfMemory),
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
    use core::sync::atomic::AtomicU64;

    static DROPS: AtomicU64 = AtomicU64::new(0);
    static OPEN: AtomicBool = AtomicBool::new(false);

    let (mapped, slots) = held()?;
    let collector = step("spawn a later join", thread::spawn(|| ()))?;
    let value = Witness::new(&DROPS, 10);
    let (thread, observer) = observed(move || {
        // The worker cannot stop before the test has checked the live counts.
        wait_until(|| OPEN.load(Ordering::Relaxed));
        value
    })?;
    drop(thread);
    let (during, remaining) = held()?;
    expect(
        "the live detached thread still holds its stack",
        during,
        mapped + 2 * THREAD_BYTES,
    )?;
    expect(
        "its handle, observer, and the collector's handle remain",
        remaining,
        slots - 3,
    )?;
    // The check only observes the destructor count.
    expect("the value is still live", DROPS.load(Ordering::Relaxed), 0)?;

    // The closure can now return. Its result stays until another operation.
    OPEN.store(true, Ordering::Relaxed);
    stopped(observer)?;
    // The stopped worker has left the result for the collector.
    expect(
        "the result awaits collection",
        DROPS.load(Ordering::Relaxed),
        0,
    )?;
    step("join a later thread", collector.join())?;
    // Collection ran on this thread and dropped the unused result.
    expect(
        "collection dropped the result",
        DROPS.load(Ordering::Relaxed),
        1,
    )?;
    expect("what is held after the join", held()?, (mapped, slots))?;

    let value = Witness::new(&DROPS, 10);
    let (thread, observer) = observed(move || value)?;
    stopped(observer)?;
    drop(thread);
    // Dropping an already stopped thread collects the result immediately.
    expect(
        "the drop collects the result",
        DROPS.load(Ordering::Relaxed),
        1,
    )?;
    expect("what is held after both", held()?, (mapped, slots))
}
