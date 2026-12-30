//! When timers are due, and how a wait reports them.

use abi::AxiomError;
use abi::conditions::Conditions;
use abi::syscall;
use abi::wait_set::SetEvent;
use alloc::vec::Vec;

use super::{NEVER, TICK, drain, due, fired, fired_at_most, message, once_in, pass, say, timer};
use crate::arch::paging::PageChange;
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::{is_waiting, resources, rounds, turns_until};
use crate::tests::mem_client::PAGE;
use crate::tests::msg::current;
use crate::tests::proxy::raw;
use crate::tests::set_client::{
    ALL_EVENTS, ARRAYS, Waiter, add, change, entry, links, new_set, poll, remove,
};
use crate::tests::to_usize;

/// A timer that is due once, in a set with a channel.
pub(super) fn beside_a_channel(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let set = new_set(&mut p, 4);
    let channel = add(&mut p, set, entry(links[0].near, 1, Conditions::READABLE));
    let number = add(&mut p, set, once_in(2, 3));
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(set, 4);
    let end = clock::ticks() + 3;
    c.check("a thread parks until the first timer")
        .equals(waiter.parked_until(), end);
    pass(2);
    c.check("and not less").equals(waiter.rests(), true);
    pass(1);
    c.check("then it gets the event of the timer")
        .equals(waiter.finish(&p), Ok(alloc::vec![due(2, number, 1)]));
    pass(FAR);
    c.check("a timer without a period is due once")
        .equals(poll(&mut p, set, 4), Err(AxiomError::TimedOut));

    change(&mut p, (set, number), once_in(3, 1)).expect("change");
    say(&mut other, &links[0]);
    pass(5);
    c.check("a change starts it again, and one wait reports it beside a message")
        .equals(
            poll(&mut p, set, 4),
            Ok(alloc::vec![message(1, channel), due(3, number, 1)]),
        );
    c.check("the message stays, and the timer does not")
        .equals(poll(&mut p, set, 4), Ok(alloc::vec![message(1, channel)]));
}

/// One event for all that was missed, and a grid that stays.
pub(super) fn periods(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 1);
    let start = clock::ticks();
    let number = add(&mut p, set, timer(1, deadline_in(2), 2 * TICK));
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(set, 4);
    pass(2);
    c.check("a timer with a period is due at its deadline first")
        .equals(waiter.finish(&p), Ok(alloc::vec![due(1, number, 1)]));
    // Five and a half periods.
    pass(11);
    c.check("one event stands for the five times that were missed")
        .equals(poll(&mut p, set, 4), Ok(alloc::vec![due(1, number, 5)]));
    c.check("and there is no second one")
        .equals(fired(&mut p, set), Vec::new());
    waiter.park(set, 4);
    c.check("the next time is on the grid of the deadline")
        .equals(waiter.parked_until(), start + 14);
    pass(1);
    c.check("and is reported then")
        .equals(waiter.finish(&p), Ok(alloc::vec![due(1, number, 1)]));

    // Half a tick more than one.
    const TIMES: u64 = 100;
    let start = clock::ticks();
    change(
        &mut p,
        (set, number),
        timer(1, deadline_in(1) + TICK / 2, TICK * 3 / 2),
    )
    .expect("change");
    let mut found = Vec::new();
    while clock::ticks() < start + TIMES * 3 / 2 {
        pass(1);
        for (_, times) in fired(&mut p, set) {
            found.push((clock::ticks() - start, times));
        }
    }
    let expected: Vec<_> = (1..=TIMES).map(|n| ((n * 3).div_ceil(2), 1)).collect();
    c.check("a period of one and a half ticks stays on its grid for 100 periods")
        .equals(found, expected);
}

/// 200 timers that are due again at each tick.
pub(super) fn short_periods(c: &mut Checks) {
    const TIMERS: u64 = 200;

    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 256);
    let first = deadline_in(1);
    for key in 0..TIMERS {
        // The later ones have the earlier deadlines.
        add(&mut p, set, timer(key, first - key, key + 1));
    }
    let expected: Vec<_> = (0..TIMERS)
        .rev()
        .map(|key| (key, (TICK + key) / (key + 1) + 1))
        .collect();
    pass(2);
    let before = rounds();
    let begin = fired(&mut p, set);
    c.check("a wait that has 200 due timers returns, after two holds of 128 looks")
        .equals((begin.len(), rounds() - before), (56, 2));
    let (rest, lengths) = drain(&mut p, set);
    c.check("the next waits report the others")
        .equals(lengths, alloc::vec![64, 64, 16]);
    let all = [begin, rest].concat();
    c.check("each of them once, by deadline, with all its times")
        .equals(all, expected);
    pass(1);
    let (again, _) = drain(&mut p, set);
    c.check("and all are due again a tick later")
        .equals(again.len(), 200);
}

/// 1,000 timers in shuffled order, of which some go and some change.
pub(super) fn many(c: &mut Checks) {
    const TIMERS: u64 = 1000;

    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 1024);
    let start = deadline_in(0);
    // No factor in common with 1,000, so every number comes once.
    let place = |key: u64| key * 7919 % TIMERS;
    let mut numbers = Vec::with_capacity(to_usize(TIMERS));
    let before = resources();
    for key in 0..TIMERS {
        let deadline = start + (1 + place(key)) * TICK;
        numbers.push(add(&mut p, set, timer(key, deadline, 0)));
    }
    c.check("no add takes memory").equals(resources(), before);

    let mut expected = Vec::new();
    for (key, number) in (0..TIMERS).zip(numbers) {
        let mut deadline = start + (1 + place(key)) * TICK;
        match key % 6 {
            0 | 3 => {
                remove(&mut p, (set, number)).expect("remove");
                continue;
            }
            // Between two others, and far from where it was.
            1 => deadline = start + (TIMERS - place(key)) * TICK + TICK / 2,
            // Behind all others.
            4 => deadline += TIMERS * TICK * 2,
            _ => {}
        }
        if key % 3 == 1 {
            change(&mut p, (set, number), timer(key, deadline, 0)).expect("change");
        }
        expected.push((deadline, key));
    }
    expected.sort_unstable();

    let mut are_right = true;
    for ticks in [500, 700, 1000, 1000] {
        pass(ticks);
        let now = deadline_in(0);
        let count = expected.partition_point(|&(deadline, _)| deadline <= now);
        let wanted: Vec<_> = expected.drain(..count).map(|(_, key)| (key, 1)).collect();
        let (found, _) = drain(&mut p, set);
        are_right &= found == wanted && !found.is_empty();
    }
    c.check("exactly the others are reported, in the order of their deadlines")
        .equals((are_right, expected.len()), (true, 0));
}

/// A timer that is due at every tick, and a channel that is always ready.
pub(super) fn turns(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let set = new_set(&mut p, 4);
    let channel = add(&mut p, set, entry(links[0].near, 1, Conditions::READABLE));
    let number = add(&mut p, set, timer(2, deadline_in(1), TICK));
    say(&mut other, &links[0]);

    let mut events = Vec::new();
    for _ in 0..8 {
        pass(1);
        events.extend(poll(&mut p, set, 1).expect("an event"));
    }
    // The timer is due twice when its turn comes.
    let turn = [message(1, channel), due(2, number, 2)];
    c.check("with room for one event, a timer and a ready channel take turns")
        .equals(events, turn.repeat(4));
}

/// The first and the last deadlines, and those around a tick.
pub(super) fn edges(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 8);
    let mut waiter = Waiter::new(&mut p, 1);
    pass(5);

    let ends = [-1_i64, 0, 1].map(|offset| {
        let start = clock::ticks();
        let deadline = deadline_in(3).checked_add_signed(offset).expect("a time");
        let number = add(&mut p, set, timer(1, deadline, 0));
        waiter.park(set, 4);
        let end = waiter.parked_until();
        clock::advance_to(end - 1);
        let rests = waiter.rests();
        pass(1);
        let events = waiter.finish(&p);
        remove(&mut p, (set, number)).expect("remove");
        assert_eq!(events, Ok(alloc::vec![due(1, number, 1)]));
        (end - start, rests)
    });
    c.check("a timer is due at the first tick that is not before its deadline")
        .equals(ends, [(3, true), (3, true), (4, true)]);

    let start = clock::ticks();
    let numbers = [0, 1, deadline_in(0)].map(|time| add(&mut p, set, timer(time, time, 0)));
    c.check("a deadline of 0, one of long ago, and one of now are due at once")
        .equals(
            fired(&mut p, set),
            alloc::vec![(0, 1), (1, 1), (deadline_in(0), 1)],
        );
    for number in numbers {
        remove(&mut p, (set, number)).expect("remove");
    }
    let number = add(&mut p, set, timer(1, 0, TICK));
    c.check("one of 0 with a period counts every tick since the boot")
        .equals(fired(&mut p, set), alloc::vec![(1, start + 1)]);
    remove(&mut p, (set, number)).expect("remove");

    let never = [0, 1, NEVER].map(|period| add(&mut p, set, timer(1, NEVER, period)));
    waiter.park(set, 4);
    let end = waiter.parked_until();
    pass(FAR);
    c.check("one of all ones is never due")
        .equals((end, waiter.rests()), (NEVER, true));
    for number in never {
        remove(&mut p, (set, number)).expect("remove");
    }

    // The next time of the first two is behind the last one or that one itself.
    let now = deadline_in(0);
    for (key, period) in [(1, NEVER), (2, NEVER - now), (3, NEVER - now - 1)] {
        add(&mut p, set, timer(key, now, period));
    }
    // The first one ends the wait before the others are there.
    let first = waiter.finish(&p).map(|events| events.len());
    assert_eq!((first, fired(&mut p, set).len()), (Ok(1), 2));
    c.check("a timer whose next time does not fit was due once")
        .equals(waiter_end(&mut waiter, set), last_tick());
    pass(FAR);
    c.check("and never is again")
        .equals((waiter.rests(), fired(&mut p, set)), (true, Vec::new()));
}

/// The tick of the last deadline that can pass.
const fn last_tick() -> u64 {
    abi::clock::tick_of_deadline(NEVER - 1)
}

/// The tick until which a new wait of the thread parks.
fn waiter_end(waiter: &mut Waiter, set: abi::Handle) -> u64 {
    waiter.park(set, 4);
    waiter.parked_until()
}

/// A timer is due, and a page of the array is absent.
pub(super) fn pages(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 4);
    let number = add(&mut p, set, timer(1, deadline_in(1), TICK));
    let (space, slot) = (p.space(), p.slot());
    // An array over two pages, the second of which is absent.
    let at = ARRAYS + PAGE - SetEvent::SIZE as u64;
    let args = [raw(set), at, 2, 0, 0];

    space.change(ARRAYS + PAGE, PageChange::Leave);
    pass(1);
    p.post(syscall::WAIT_SET_WAIT, args);
    let waits = turns_until(|| is_waiting(slot));
    space.refuse();
    let refused = turns_until(|| p.is_done()).then(|| p.finish());
    c.check("a page that cannot be supplied fails the wait")
        .equals(
            (waits, refused),
            (true, Some(Err(AxiomError::PageUnavailable))),
        );

    pass(1);
    p.post(syscall::WAIT_SET_WAIT, args);
    let waits = turns_until(|| is_waiting(slot));
    pass(3);
    space.change(ARRAYS + PAGE, PageChange::Arrive);
    let result = turns_until(|| p.is_done()).then(|| p.finish());
    let mut bytes = [0; SetEvent::SIZE];
    p.read(at, &mut bytes);
    c.check("the timer is still due, and counts its times when it is reported")
        .equals(
            (waits, result, SetEvent::decode(&bytes)),
            (true, Some(Ok(1)), due(1, number, 5)),
        );
    pass(1);
    c.check("and its grid stays")
        .equals(fired_at_most(&mut p, set, ALL_EVENTS), alloc::vec![(1, 1)]);
}
