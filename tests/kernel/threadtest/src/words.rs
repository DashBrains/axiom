//! Threads that wait for a word in memory, with the two calls of the runtime
//! (ADR 0061). The kernel test looks at each step of these calls. The jobs here
//! show that an ordinary program can use them. One job does the same for the
//! wait for conditions of an object.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use user_runtime::WordScope::{self, Private, Shared};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Handle, Rights, user};
use user_runtime::memory::{self, Afterward};
use user_runtime::{Deadline, WordWait, atomic_wait, atomic_wake, object_wait, thread};

use crate::gate;
use crate::jobs::{Outcome, expect, step, wait_until};
use crate::own_space;

/// Waits until `word` no longer holds `old`, and returns what it holds then.
fn wait_for_change(word: &AtomicU32, old: u32, scope: WordScope) -> Result<u32, AxiomError> {
    loop {
        let now = word.load(Ordering::SeqCst);
        if now != old {
            return Ok(now);
        }
        atomic_wait(word, old, (scope, Deadline::NEVER))?;
    }
}

/// Two threads take turns. A lost wake would leave both waiting.
pub(crate) fn turns(channel: Handle) -> Outcome {
    const TURNS: u32 = 200;
    static TURN: AtomicU32 = AtomicU32::new(0);

    fn take(own: u32) -> Result<u32, AxiomError> {
        let mut woken = 0;
        for turn in (own..TURNS).step_by(2) {
            while TURN.load(Ordering::SeqCst) != turn {
                let seen = TURN.load(Ordering::SeqCst);
                if seen != turn {
                    atomic_wait(&TURN, seen, (Private, Deadline::NEVER))?;
                }
            }
            TURN.store(turn + 1, Ordering::SeqCst);
            woken += atomic_wake(&raw const TURN, 1, Private)?;
        }
        Ok(woken)
    }

    TURN.store(0, Ordering::SeqCst);
    let other = step("spawn", thread::spawn(|| take(1)))?;
    gate(channel)?;
    let own = step("the even turns", take(0))?;
    let odd = step("the odd turns", step("join", other.join())?)?;
    expect("the turns", TURN.load(Ordering::SeqCst), TURNS)?;
    expect("a wake that found the other thread", own + odd > 0, true)
}

/// A wake for all reaches three threads that have waited.
pub(crate) fn everyone() -> Outcome {
    static GATE: AtomicU32 = AtomicU32::new(0);
    static ARRIVED: AtomicU32 = AtomicU32::new(0);

    GATE.store(0, Ordering::SeqCst);
    ARRIVED.store(0, Ordering::SeqCst);
    let threads: Vec<_> = (0..3)
        .map(|_| {
            thread::spawn(|| {
                ARRIVED.fetch_add(1, Ordering::SeqCst);
                wait_for_change(&GATE, 0, Private)
            })
        })
        .collect();
    wait_until(|| ARRIVED.load(Ordering::SeqCst) == 3);
    GATE.store(5, Ordering::SeqCst);
    let woken = step("wake", atomic_wake(&raw const GATE, u32::MAX, Private))?;
    expect("no more than three", woken <= 3, true)?;

    for thread in threads {
        let seen = step("join", step("spawn", thread)?.join())?;
        expect("what a thread sees", seen, Ok(5))?;
    }
    let again = atomic_wake(&raw const GATE, u32::MAX, Private);
    expect("a wake that finds nobody", again, Ok(0))
}

/// A word that the program has mapped at two addresses, and the results without a
/// wake.
pub(crate) fn scopes() -> Outcome {
    let space = own_space()?;
    let object = step(
        "memory",
        memory::create(user::PAGE_SIZE, Rights::READ.union(Rights::WRITE)),
    )?;
    let request = MapRequest {
        object: u64::from(object.to_raw()),
        length: user::PAGE_SIZE,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    let [one, two] = [space.map(&request), space.map(&request)];
    let (one, two) = (step("map", one)?, step("map", two)?);
    user_runtime::close_quietly(object);
    let outcome = at_two_addresses(word_at(one)?, word_at(two)?);

    for start in [one, two] {
        // SAFETY: the job mapped the pages itself. The threads that used them have
        // been joined, and the references end with the call above.
        let unmapped = unsafe { space.unmap(start, user::PAGE_SIZE, Afterward::Free) };
        step("unmap", unmapped)?;
    }
    outcome
}

fn word_at(address: u64) -> Result<&'static AtomicU32, String> {
    let address = usize::try_from(address).map_err(|_| "a wide address")?;
    // SAFETY: a page of this program starts at `address`, and it stays mapped as
    // long as the job uses the word. All its users see an atomic.
    Ok(unsafe { &*core::ptr::with_exposed_provenance(address) })
}

fn at_two_addresses(one: &'static AtomicU32, two: &'static AtomicU32) -> Outcome {
    let waiter = step(
        "spawn",
        thread::spawn(move || {
            two.store(1, Ordering::SeqCst);
            atomic_wait(two, 1, (Shared, Deadline::NEVER))
        }),
    )?;
    let mut woken = 0;
    wait_until(|| one.load(Ordering::SeqCst) == 1);
    while woken == 0 {
        woken = step("wake", atomic_wake(one, 1, Shared))?;
        user_runtime::yield_now();
    }
    expect("the threads that a wake finds", woken, 1)?;
    expect(
        "a wait that a wake ends",
        step("join", waiter.join())?,
        Ok(WordWait::Woken),
    )?;

    for scope in [Private, Shared] {
        let changed = atomic_wait(one, 0, (scope, Deadline::NEVER));
        expect("another value", changed, Ok(WordWait::Changed))?;
        let soon = Deadline::after(core::time::Duration::from_millis(20));
        let late = atomic_wait(one, 1, (scope, soon));
        expect("a deadline", late, Err(AxiomError::TimedOut))?;
        let nobody = atomic_wake(one, 0, scope);
        expect("a count of 0", nobody, Err(AxiomError::InvalidArgument))?;
    }
    Ok(())
}

/// One end of a channel has a message and room, and the other one only room.
pub(crate) fn conditions() -> Outcome {
    let both = Conditions::READABLE | Conditions::WRITABLE;
    let (left, right) = step("channel", user_runtime::channel())?;
    step("send", user_runtime::send(left, b"x", &[]))?;

    let found = [right, left].map(|end| object_wait(end, both, Deadline::NEVER));
    for end in [left, right] {
        user_runtime::close_quietly(end);
    }
    expect("what holds", found, [Ok(both), Ok(Conditions::WRITABLE)])
}
