//! Jobs that exercise the runtime locks. The kernel test can hold a gate until
//! it has counted the blocked workers, so a notification needs to wake real waiters.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use user_runtime::abi::Handle;
use user_runtime::{Condvar, Deadline, Mutex, Once, WaitOutcome, thread, yield_now};

use crate::jobs::{Outcome, expect, step, wait_until};

pub(crate) fn uncontended() -> Outcome {
    let mut mutex = Mutex::new(3);
    *mutex.get_mut() += 1;
    let mut guard = mutex.lock();
    *guard += 1;
    expect("a held mutex is busy", mutex.try_lock().is_none(), true)?;
    drop(guard);
    *mutex.try_lock().ok_or("the mutex stays locked")? += 1;
    expect("the value under the mutex", mutex.into_inner(), 6)
}

/// Tells the kernel the workers are set up, and waits for its permission.
fn gate(channel: Handle) -> Outcome {
    step("ready", user_runtime::send(channel, b"ready", &[]))?;
    let mut command = [0];
    step(
        "permission",
        user_runtime::receive(channel, &mut command, &mut []),
    )?;
    expect("the command", command, *b"g")
}

pub(crate) fn mutex(channel: Handle) -> Outcome {
    static COUNTER: Mutex<u32> = Mutex::new(0);
    const PER_THREAD: u32 = 1_000;

    let first = COUNTER.lock();
    let workers = [(); 4].map(|()| {
        thread::spawn(|| {
            for _ in 0..PER_THREAD {
                let mut counter = COUNTER.lock();
                let previous = *counter;
                yield_now();
                *counter = previous + 1;
            }
        })
    });

    gate(channel)?;
    drop(first);
    for worker in workers {
        step(
            "join counter worker",
            step("spawn counter worker", worker)?.join(),
        )?;
    }
    expect("the protected sum", *COUNTER.lock(), PER_THREAD * 4)
}

pub(crate) fn condition() -> Outcome {
    static SLOT: Mutex<Option<u32>> = Mutex::new(None);
    static FULL: Condvar = Condvar::new();
    static EMPTY: Condvar = Condvar::new();
    const ITEMS: u32 = 500;

    let producer = step(
        "spawn producer",
        thread::spawn(|| {
            for item in 0..ITEMS {
                let mut slot = SLOT.lock();
                while slot.is_some() {
                    slot = EMPTY.wait(slot);
                }
                *slot = Some(item);
                FULL.notify_one();
            }
        }),
    )?;
    for item in 0..ITEMS {
        let mut slot = SLOT.lock();
        while slot.is_none() {
            slot = FULL.wait(slot);
        }
        let found = slot.take();
        EMPTY.notify_one();
        expect("the next item", found, Some(item))?;
    }
    step("join producer", producer.join())
}

pub(crate) fn condition_deadline() -> Outcome {
    let mutex = Mutex::new(5);
    let condition = Condvar::new();
    let deadline = Deadline::after(Duration::from_millis(30));
    let (guard, outcome) = condition.wait_deadline(mutex.lock(), deadline);
    expect(
        "the condition wait times out",
        outcome,
        WaitOutcome::TimedOut,
    )?;
    expect("the mutex is again held", mutex.try_lock().is_none(), true)?;
    expect("the protected value", *guard, 5)
}

pub(crate) fn notify_all(channel: Handle) -> Outcome {
    static READY: Mutex<bool> = Mutex::new(false);
    static CHANGED: Condvar = Condvar::new();

    let workers = [(); 3].map(|()| {
        thread::spawn(|| {
            let mut ready = READY.lock();
            while !*ready {
                ready = CHANGED.wait(ready);
            }
        })
    });

    gate(channel)?;
    *READY.lock() = true;
    CHANGED.notify_all();
    for worker in workers {
        step(
            "join condition waiter",
            step("spawn condition waiter", worker)?.join(),
        )?;
    }
    Ok(())
}

pub(crate) fn once(channel: Handle) -> Outcome {
    static CELL: Once<[u32; 2]> = Once::new();
    static RUNS: AtomicU32 = AtomicU32::new(0);
    static MAY_FINISH: AtomicBool = AtomicBool::new(false);

    let first = step(
        "spawn initializer",
        thread::spawn(|| {
            *CELL.call_once(|| {
                // The attempt count also tells the test the initializer can wait.
                RUNS.fetch_add(1, Ordering::Relaxed);
                yield_now();
                // The gate orders the schedule. CELL publishes the value itself.
                wait_until(|| MAY_FINISH.load(Ordering::Relaxed));
                [4, 9]
            })
        }),
    )?;
    // We need the first closure to claim CELL before starting the other three.
    wait_until(|| RUNS.load(Ordering::Relaxed) != 0);
    let others = [(); 3].map(|()| {
        thread::spawn(|| {
            *CELL.call_once(|| {
                // This closure runs only if the cell incorrectly grants ownership.
                RUNS.fetch_add(1, Ordering::Relaxed);
                [1, 2]
            })
        })
    });

    gate(channel)?;
    // This flag lets the initializer finish. CELL publishes the value.
    MAY_FINISH.store(true, Ordering::Relaxed);
    expect(
        "the initializer's value",
        step("join initializer", first.join())?,
        [4, 9],
    )?;
    for worker in others {
        let worker = step("spawn reader", worker)?;
        expect(
            "a reader's value",
            step("join reader", worker.join())?,
            [4, 9],
        )?;
    }
    // These joined threads can no longer change the count.
    expect("one initializer", RUNS.load(Ordering::Relaxed), 1)?;
    expect("the completed value", CELL.get(), Some(&[4, 9]))
}
