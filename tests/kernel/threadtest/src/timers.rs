//! Timers in wait sets, with the types of the runtime. The clock runs while these
//! jobs do, so they check nothing that depends on how fast.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use user_runtime::abi::AxiomError;
use user_runtime::abi::clock::TICK_NANOS;
use user_runtime::{Deadline, Event, Timer, TimerEntry, WaitSet, thread, ticks};

use crate::jobs::{Outcome, expect, step};
use crate::{handle, messages, pair, send, take};

const TICK: Duration = Duration::from_nanos(TICK_NANOS);

fn once(key: u64, first: Deadline) -> Timer {
    Timer {
        key,
        first,
        period: Duration::ZERO,
    }
}

/// The key and the times of the only event of a wait.
fn next(set: &WaitSet, deadline: Deadline) -> Result<(u64, Option<u64>), AxiomError> {
    let mut events = [Event::default(); 4];
    match set.wait(&mut events, deadline)? {
        [event] => Ok((event.key(), event.times_due())),
        _ => Err(AxiomError::InvalidArgument),
    }
}

/// A service that waits for a message, and does something else at an interval.
pub(crate) fn beside_a_channel() -> Outcome {
    let set = step("a set", WaitSet::new(4))?;
    let (near, far) = pair()?;
    step("add", set.add(handle(&near)?, messages(1)))?;
    let start = ticks();
    let every_two = Timer {
        key: 2,
        first: Deadline::after(2 * TICK),
        period: 2 * TICK,
    };
    let timer = step("add a timer", set.add_timer(every_two))?;

    let mut times = 0;
    while times < 5 {
        match step("wait", next(&set, Deadline::NEVER))? {
            (2, Some(more @ 1..)) => times += more,
            other => expect("an event of the timer", other, (2, Some(1)))?,
        }
    }
    let elapsed = ticks() - start;
    // The deadline is a tick later than the duration, and four periods follow.
    expect("the fifth time is not early", elapsed >= 10, true)?;

    step("remove", set.remove_timer(timer))?;
    send(&far, 1)?;
    let event = next(&set, Deadline::NEVER);
    expect("a message is no timer", event, Ok((1, None)))?;
    step("take the message", take(&near)).map(|_| ())
}

/// What the runtime makes of a timer: due, changed, never, and removed.
pub(crate) fn changes() -> Outcome {
    let set = step("a set", WaitSet::new(2))?;
    let poll = || next(&set, Deadline::PASSED);
    let nothing = Err(AxiomError::TimedOut);

    let timer = step("add", set.add_timer(once(1, Deadline::NEVER)))?;
    expect("a timer that is never due", poll(), nothing)?;
    step("start", set.change_timer(timer, once(2, Deadline::PASSED)))?;
    expect("one that is due at once", poll(), Ok((2, Some(1))))?;
    expect("and only once", poll(), nothing)?;

    step("again", set.change_timer(timer, once(3, Deadline::PASSED)))?;
    step("cancel", set.change_timer(timer, once(4, Deadline::NEVER)))?;
    expect("a cancelled timer", poll(), nothing)?;
    step("again", set.change_timer(timer, once(5, Deadline::PASSED)))?;
    step("remove", set.remove_timer(timer))?;
    expect("a removed timer", poll(), nothing)?;

    // No second time fits the clock. The low 64 bits of the period are a short time.
    let long = Timer {
        period: Duration::from_secs(u64::MAX / 1_000_000_000 + 1),
        ..once(6, Deadline::PASSED)
    };
    step("a long period", set.add_timer(long))?;
    expect("the first time", poll(), Ok((6, Some(1))))?;
    expect("no second time", poll(), nothing)?;

    let short = Timer {
        period: Duration::from_nanos(1),
        ..once(7, Deadline::PASSED)
    };
    step("a short period", set.add_timer(short))?;
    let many = poll().map(|(key, times)| (key, times > Some(1)));
    expect("all times since the start", many, Ok((7, true)))
}

/// Three threads share a timer. Each time is an event for one of them.
pub(crate) fn threads() -> Outcome {
    static EVENTS: AtomicU64 = AtomicU64::new(0);
    static TIMES: AtomicU64 = AtomicU64::new(0);

    for count in [&EVENTS, &TIMES] {
        count.store(0, Ordering::SeqCst);
    }
    let set = Arc::new(step("a set", WaitSet::new(2))?);
    let stop = step("add", set.add_timer(once(STOP, Deadline::NEVER)))?;
    let start = ticks();
    let timer = step("add", set.add_timer(once(1, Deadline::PASSED)))?;

    let workers = [(); 3].map(|()| {
        let set = Arc::clone(&set);
        thread::spawn(move || work(&set, (timer, stop), [&EVENTS, &TIMES]))
    });
    for worker in workers {
        step("a worker", step("join", step("spawn", worker)?.join())?)?;
    }
    let [events, times] = [&EVENTS, &TIMES].map(|count| count.load(Ordering::SeqCst));
    expect("each start is one event", (events, times), (ROUNDS, ROUNDS))?;
    expect("and a tick apart", ticks() - start >= ROUNDS - 1, true)
}

/// How often the threads start their timer.
const ROUNDS: u64 = 20;
/// The key of the timer that ends them.
const STOP: u64 = 9;

/// Whoever gets the event starts the timer again, and the last one stops all threads.
fn work(
    set: &WaitSet,
    (timer, stop): (TimerEntry, TimerEntry),
    [events, times]: [&AtomicU64; 2],
) -> Result<(), AxiomError> {
    loop {
        match next(set, Deadline::NEVER)? {
            (1, Some(more)) => {
                times.fetch_add(more, Ordering::SeqCst);
                if events.fetch_add(1, Ordering::SeqCst) + 1 < ROUNDS {
                    set.change_timer(timer, once(1, Deadline::after(Duration::ZERO)))?;
                } else {
                    set.change_timer(stop, once(STOP, Deadline::PASSED))?;
                }
            }
            (STOP, Some(1)) => {
                // The next thread has to see it too.
                return set.change_timer(stop, once(STOP, Deadline::PASSED));
            }
            _ => return Err(AxiomError::InvalidArgument),
        }
    }
}

pub(crate) fn refusals() -> Outcome {
    let set = step("a set", WaitSet::new(1))?;
    let timer = step("add", set.add_timer(once(1, Deadline::NEVER)))?;
    let second = set.add_timer(once(2, Deadline::NEVER));
    expect("a full set", second, Err(AxiomError::OutOfMemory))?;

    let other = step("another set", WaitSet::new(1))?;
    let twin = step("add to it", other.add_timer(once(3, Deadline::NEVER)))?;
    expect("the same number", twin.number(), timer.number())?;
    let foreign = Err(AxiomError::InvalidArgument);
    let remove = other.remove_timer(timer);
    expect("remove from another set", remove, foreign)?;
    let change = other.change_timer(timer, once(1, Deadline::PASSED));
    expect("change in another set", change, foreign)?;
    let nothing = Err(AxiomError::TimedOut);
    expect("no change there", next(&other, Deadline::PASSED), nothing)?;
    step("the own timer is still there", other.remove_timer(twin))?;

    step("remove", set.remove_timer(timer))?;
    let gone = Err(AxiomError::NotFound);
    expect("remove again", set.remove_timer(timer), gone)?;
    let change = set.change_timer(timer, once(1, Deadline::PASSED));
    expect("change a removed timer", change, gone)
}
