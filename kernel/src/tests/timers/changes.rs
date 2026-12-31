//! Timers that change while threads wait for them.

use abi::AxiomError;
use alloc::vec::Vec;

use super::{NEVER, TICK, due, fired, fired_at_most, once_in, pass, timer};
use crate::arch::paging::PageChange;
use crate::scheduler::{self, clock};
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::{is_waiting, turns_until};
use crate::tests::mem_client::PAGE;
use crate::tests::msg::current;
use crate::tests::set_client::{ARRAYS, Waiter, add, change, new_set, remove, some_turns};

/// One thread waits without a deadline all the time.
pub(super) fn during_a_wait(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 8);
    let mut waiter = Waiter::new(&mut p, 1);
    let slot = waiter.thread.slot;
    let start = clock::ticks();
    waiter.park(set, 4);
    // Where it is parked now, in ticks after the start.
    let parked = |waiter: &Waiter| {
        assert!(waiter.rests(), "the thread waits");
        waiter.parked_until().saturating_sub(start)
    };

    let first = add(&mut p, set, once_in(1, 20));
    let ends = parked(&waiter);
    let second = add(&mut p, set, once_in(2, 10));
    c.check("a timer that is added earlier than the others wakes the thread")
        .equals([ends, parked(&waiter)], [20, 10]);
    let looks = scheduler::switch_ins(slot);
    let third = add(&mut p, set, once_in(3, 30));
    let end = parked(&waiter);
    c.check("a later one does not")
        .equals((end, scheduler::switch_ins(slot)), (10, looks));

    change(&mut p, (set, first), once_in(1, 5)).expect("change");
    c.check("a change to an earlier time wakes it")
        .equals(parked(&waiter), 5);
    let looks = scheduler::switch_ins(slot);
    change(&mut p, (set, first), once_in(1, 40)).expect("change");
    let end = parked(&waiter);
    c.check("one to a later time does not have to")
        .equals((end, scheduler::switch_ins(slot)), (5, looks));
    pass(5);
    c.check("because the thread then finds nothing, and waits for the next timer")
        .equals(parked(&waiter), 10);

    change(&mut p, (set, second), timer(2, NEVER, TICK)).expect("change");
    remove(&mut p, (set, third)).expect("remove");
    pass(30);
    c.check("a timer that was changed to never and one that was removed are not due")
        .equals(parked(&waiter), 40);
    pass(5);
    c.check("only the one that is left ends the wait")
        .equals(waiter.finish(&p), Ok(alloc::vec![due(1, first, 1)]));

    waiter.park(set, 4);
    change(&mut p, (set, second), timer(7, 0, 0)).expect("change");
    c.check("a change to a time that has passed ends a wait at once")
        .equals(waiter.finish(&p), Ok(alloc::vec![due(7, second, 1)]));
}

/// Timers that were due when they change or go.
pub(super) fn of_due_timers(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 8);
    // Before any wait has seen that they are due, and after one that had no room.
    for (is_seen, names) in [
        (
            false,
            [
                "a due timer that is removed or changed to a later time is not reported",
                "the later time is",
            ],
        ),
        (
            true,
            [
                "nor is one that a wait has found due and had no room for",
                "and its later time is",
            ],
        ),
    ] {
        let [seen, gone, later, never, stays] =
            [1, 2, 3, 4, 5].map(|key| add(&mut p, set, timer(key, deadline_in(key), TICK)));
        pass(9);
        let count = if is_seen {
            fired_at_most(&mut p, set, 1)
        } else {
            alloc::vec![(1, 9)]
        };
        remove(&mut p, (set, gone)).expect("remove");
        change(&mut p, (set, later), once_in(30, 2)).expect("change");
        change(&mut p, (set, never), timer(4, NEVER, 0)).expect("change");
        change(&mut p, (set, seen), timer(1, NEVER, 0)).expect("change");
        c.check(names[0]).equals(
            (count, fired(&mut p, set)),
            (alloc::vec![(1, 9)], alloc::vec![(5, 5)]),
        );
        change(&mut p, (set, stays), timer(5, NEVER, 0)).expect("change");
        pass(2);
        let late = fired(&mut p, set);
        pass(FAR);
        c.check(names[1]).equals(
            (late, fired(&mut p, set)),
            (alloc::vec![(30, 1)], Vec::new()),
        );
        for number in [seen, later, never, stays] {
            remove(&mut p, (set, number)).expect("remove");
        }
    }
}

/// The thread has a deadline of its own.
pub(super) fn with_a_deadline(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 4);
    let mut waiter = Waiter::new(&mut p, 1);
    let mut wait = |timer_in: u64, own: u64| {
        let start = clock::ticks();
        let number = add(&mut p, set, once_in(1, timer_in));
        waiter.park_before(set, (4, deadline_in(own)));
        let end = waiter.parked_until();
        clock::advance_to(end);
        let result = waiter.finish(&p).map(|events| events.len());
        remove(&mut p, (set, number)).expect("remove");
        (end - start, result)
    };

    c.check("the thread parks until the earlier one of a timer and its own deadline")
        .equals(
            [wait(3, 7), wait(7, 3)],
            [(3, Ok(1)), (3, Err(AxiomError::TimedOut))],
        );
    c.check("and a timer that is due at the deadline wins")
        .equals(wait(4, 4), (4, Ok(1)));
}

/// Three threads wait on one set with one timer.
pub(super) fn shared(c: &mut Checks) {
    const TIMES: u64 = 12;

    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 4);
    let number = add(&mut p, set, timer(1, deadline_in(2), 2 * TICK));
    let mut waiters = [1, 2, 3].map(|place| Waiter::new(&mut p, place));
    for waiter in &mut waiters {
        waiter.park(set, 4);
    }

    let mut next = clock::ticks() + 2;
    for _ in 0..TIMES {
        pass(2);
        some_turns();
        let done: Vec<_> = (0..3).filter(|&at| waiters[at].thread.is_done()).collect();
        assert_eq!(done.len(), 1, "one time of a timer is one event");
        let events = waiters[done[0]].finish(&p);
        assert_eq!(events, Ok(alloc::vec![due(1, number, 1)]));
        waiters[done[0]].park(set, 4);
        next += 2;
        for waiter in &waiters {
            assert!(waiter.rests(), "the others wait again");
            assert_eq!(waiter.parked_until(), next, "until the next time");
        }
    }
    c.check("each time of a timer is an event for one of three threads")
        .equals(clock::ticks() + 2, next);

    add(&mut p, set, once_in(2, 1));
    let ends = waiters.each_ref().map(|waiter| {
        assert!(waiter.rests(), "nothing is due");
        waiter.parked_until() - clock::ticks()
    });
    c.check("an earlier timer wakes all of them")
        .equals(ends, [1; 3]);
}

/// One of two threads finds a timer due and fails, because its page is refused.
pub(super) fn beside_a_failure(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 4);
    // The arrays 1 and 2 are on two pages.
    let mut waiters = [1, 2].map(|place| Waiter::new(&mut p, place));
    let space = p.space();
    // Whichever thread the scheduler takes first, it is once the one that fails.
    for absent in [0, 1] {
        let page = ARRAYS + absent as u64 * PAGE;
        let number = add(&mut p, set, once_in(1, 2));
        for waiter in &mut waiters {
            waiter.park(set, 1);
        }
        space.change(page, PageChange::Leave);
        pass(2);
        some_turns();
        let present = 1 - absent;
        c.check("the other thread gets the event").equals(
            waiters[present].finish(&p),
            Ok(alloc::vec![due(1, number, 1)]),
        );
        if is_waiting(waiters[absent].thread.slot) {
            space.refuse();
        } else {
            // It has found nothing, and waits for a timer again.
            change(&mut p, (set, number), timer(1, 0, 0)).expect("change");
            assert!(turns_until(|| is_waiting(waiters[absent].thread.slot)));
            space.refuse();
        }
        assert!(turns_until(|| waiters[absent].thread.is_done()));
        c.check("and the one without its page fails").equals(
            waiters[absent].thread.finish(),
            Err(AxiomError::PageUnavailable),
        );
        space.change(page, PageChange::Arrive);
        remove(&mut p, (set, number)).expect("remove");
    }
}
