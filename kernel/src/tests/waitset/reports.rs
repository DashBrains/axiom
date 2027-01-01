//! What a wait returns: which events, in which order, and when it waits instead.

use abi::channel::{FOREVER, QUEUE_MESSAGES};
use abi::memory::Permissions;
use abi::wait_set::{SetEntry, SetEvent, TIMER};
use abi::{AxiomError, Rights, syscall};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::{
    ALL_EVENTS, ARRAYS, LOOKS, READABLE, RECORD, Reported, SETTLED, WRITABLE, Waiter, add, change,
    close, entry, found, is_set, links, new_set, once, paused, poll, quick, ready, remove,
    reported, some_turns, try_add, wait_args,
};
use crate::arch::paging::PageChange;
use crate::devices::net;
use crate::objects;
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, TimedCall, deadline_in};
use crate::tests::hooks::{arm, is_waiting, rounds, turns_until, waits_in};
use crate::tests::mem_client::PAGE;
use crate::tests::msg::{current, receive, send};
use crate::tests::processes::{Link, id};
use crate::tests::proxy::{PATH_A, Proxy, raw};

const NOTHING: Reported = Err(AxiomError::TimedOut);
const HAS_MESSAGE: u32 = READABLE.bits();

fn say(other: &mut Proxy, link: &Link) {
    send(other, link.far, b"x", &[]).expect("a message");
}

fn hear(p: &mut Proxy, link: &Link) {
    receive(p, link.near, 1, 0).expect("the message");
}

fn sorted(mut events: Vec<(u64, u32)>) -> Vec<(u64, u32)> {
    events.sort_unstable();
    events
}

/// A set with 64 channels: each gets a message in turn, and then all of them.
pub(super) fn each(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, ALL_EVENTS);
    let set = new_set(&mut p, 64);
    let numbers: Vec<u64> = (0..)
        .zip(&links)
        .map(|(key, link)| add(&mut p, set, entry(link.near, key, READABLE)))
        .collect();

    let mut waiter = Waiter::new(&mut p, 1);
    let mut is_exact = true;
    for ((key, link), &number) in (0..).zip(&links).zip(&numbers) {
        waiter.park(set, ALL_EVENTS);
        say(&mut other, link);
        let event = SetEvent {
            key,
            entry: number,
            conditions: HAS_MESSAGE,
            ..SetEvent::default()
        };
        is_exact &= waiter.finish(&p) == Ok(alloc::vec![event]);
        hear(&mut p, link);
    }
    c.check("each of 64 channels alone ends a wait with its key and its entry")
        .equals(is_exact, true);

    for link in &links {
        say(&mut other, link);
    }
    let all: Vec<_> = (0..64).map(|key| (key, HAS_MESSAGE)).collect();
    c.check("all of them together are 64 events of one wait")
        .equals(sorted(ready(&mut p, set)), all.clone());
    let mut one_by_one = Vec::new();
    for _ in 0..64 {
        one_by_one.extend(found(&poll(&mut p, set, 1).expect("an event")));
    }
    c.check("or one event of each of 64 waits")
        .equals(sorted(one_by_one), all);
    for link in &links {
        hear(&mut p, link);
    }
    c.check("and nothing is left without a message")
        .equals(poll(&mut p, set, ALL_EVENTS), NOTHING);
}

/// The looks and rounds of one wait that a message ends.
fn cost_of_a_message(entries: usize) -> (usize, usize, Vec<(u64, u32)>) {
    // Four entries for each channel but the last one, which gets the message.
    let channels = (entries - 1).div_ceil(4) + 1;
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, channels);
    let set = new_set(&mut p, 1024);
    let last = links.last().expect("a channel");
    for key in 0..entries - 1 {
        let link = &links[key / 4];
        add(&mut p, set, entry(link.near, 0, READABLE));
    }
    add(&mut p, set, entry(last.near, 1, READABLE));

    let mut waiter = Waiter::new(&mut p, 1);
    let looks = LOOKS.load(Ordering::Relaxed);
    let before = rounds();
    waiter.park(set, ALL_EVENTS);
    send(&mut other, last.far, b"x", &[]).expect("a message");
    let events = waiter.finish(&p).expect("an event");
    let looks = LOOKS.load(Ordering::Relaxed) - looks;
    (looks, rounds() - before, found(&events))
}

/// What a wait costs does not depend on the entries that are not ready.
pub(super) fn work(c: &mut Checks) {
    let costs = [8, 64, 900].map(cost_of_a_message);
    c.check("for one message, a wait looks at one entry of 8")
        .equals(
            (costs[0].0, &costs[0].2),
            (1, &alloc::vec![(1, HAS_MESSAGE)]),
        );
    c.check("and it costs the same with 64 entries and with 900")
        .equals([&costs[1], &costs[2]], [&costs[0]; 2]);
}

/// Entries that stay ready take turns.
pub(super) fn order(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 5);
    let set = new_set(&mut p, 8);
    for (key, link) in (0..).zip(&links[..3]) {
        add(&mut p, set, entry(link.near, key, READABLE));
        say(&mut other, link);
    }

    let mut keys = |count: usize, waits: usize| -> Vec<Vec<u64>> {
        (0..waits)
            .map(|_| {
                let events = poll(&mut p, set, count).expect("events");
                events.iter().map(|event| event.key).collect()
            })
            .collect()
    };
    let single = keys(1, 9);
    c.check("with room for one event, three ready channels take turns")
        .equals(
            single,
            [0, 1, 2]
                .repeat(3)
                .into_iter()
                .map(|key| alloc::vec![key])
                .collect(),
        );
    let pairs = keys(2, 3);
    c.check("with room for two, the wait goes on where the last one ended")
        .equals(
            pairs,
            alloc::vec![alloc::vec![0, 1], alloc::vec![2, 0], alloc::vec![1, 2]],
        );
    let whole = keys(ALL_EVENTS, 2);
    c.check("with room for 64, one wait reports each of them once")
        .equals(whole, alloc::vec![alloc::vec![0, 1, 2]; 2]);

    // A ready entry of a new channel comes behind the three.
    add(&mut p, set, entry(links[3].near, 3, READABLE));
    say(&mut other, &links[3]);
    let first = found(&poll(&mut p, set, 3).expect("events"));
    let second = found(&poll(&mut p, set, 1).expect("events"));
    c.check("one that becomes ready later comes behind them, and before their next turn")
        .equals(
            (first, second),
            (
                [0, 1, 2].map(|key| (key, HAS_MESSAGE)).to_vec(),
                alloc::vec![(3, HAS_MESSAGE)],
            ),
        );
    say(&mut other, &links[0]);
    c.check("another message does not cost a ready entry its turn")
        .equals(
            poll(&mut p, set, 1).map(|events| found(&events)),
            Ok(alloc::vec![(0, HAS_MESSAGE)]),
        );
}

/// A condition that becomes true at each point around an add, a wait, and a change.
pub(super) fn around_a_round(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 4);
    let set = new_set(&mut p, 8);
    let message = |key| alloc::vec![(key, HAS_MESSAGE)];

    say(&mut other, &links[0]);
    let number = add(&mut p, set, entry(links[0].near, 1, READABLE));
    c.check("a message from before the add is reported")
        .equals(ready(&mut p, set), message(1));
    hear(&mut p, &links[0]);

    // The hook runs after the check of the first round and before its park.
    let id = id(&other);
    let end = raw(links[1].far);
    add(&mut p, set, entry(links[1].near, 2, READABLE));
    arm(1, move || {
        crate::syscall::close_handle(id, end).expect("close");
    });
    p.post(syscall::WAIT_SET_WAIT, wait_args(set, (0, 4), FOREVER));
    let is_done = turns_until(|| p.is_done());
    let result = is_done.then(|| p.finish()).expect("a wake is lost");
    c.check("a change between the check and the park ends the wait")
        .equals(
            reported(&p, 0, result).map(|events| found(&events)),
            Ok(message(2)),
        );
    close(&mut p, links[1].near);

    change(
        &mut p,
        (set, number),
        once(entry(links[0].near, 1, READABLE)),
    )
    .expect("change");
    say(&mut other, &links[0]);
    let first = ready(&mut p, set);
    hear(&mut p, &links[0]);
    say(&mut other, &links[0]);
    let paused = ready(&mut p, set);
    change(
        &mut p,
        (set, number),
        once(entry(links[0].near, 1, READABLE)),
    )
    .expect("change");
    c.check("a message between the report and the change is reported after the change")
        .equals(
            (first, paused, ready(&mut p, set)),
            (message(1), Vec::new(), message(1)),
        );

    hear(&mut p, &links[0]);

    // A thread waits on an empty set.
    remove(&mut p, (set, number)).expect("remove");
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(set, 4);
    add(&mut p, set, entry(links[2].near, 3, READABLE));
    let rests = waiter.rests();
    say(&mut other, &links[2]);
    c.check("an entry that is added to an empty set ends a wait there with its message")
        .equals(
            (rests, waiter.finish(&p).map(|events| found(&events))),
            (true, Ok(message(3))),
        );
    hear(&mut p, &links[2]);
    waiter.park(set, 4);
    say(&mut other, &links[0]);
    add(&mut p, set, entry(links[0].near, 4, READABLE));
    c.check("one whose condition holds already ends it at once")
        .equals(
            waiter.finish(&p).map(|events| found(&events)),
            Ok(message(4)),
        );
    hear(&mut p, &links[0]);

    let number = add(&mut p, set, paused_for(&links[3]));
    say(&mut other, &links[3]);
    waiter.park(set, 4);
    let rests = waiter.rests();
    change(&mut p, (set, number), entry(links[3].near, 5, READABLE)).expect("change");
    c.check("and so does a change that arms one").equals(
        (rests, waiter.finish(&p).map(|events| found(&events))),
        (true, Ok(message(5))),
    );

    let before = ready(&mut p, set);
    remove(&mut p, (set, number)).expect("remove");
    c.check("a removed entry reports nothing, although it was ready")
        .equals((before, ready(&mut p, set)), (message(5), Vec::new()));
}

fn paused_for(link: &Link) -> SetEntry {
    paused(entry(link.near, 9, READABLE))
}

/// Two threads wait on one set.
pub(super) fn shared(c: &mut Checks) {
    const MESSAGES: usize = 20;

    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 2);
    let set = new_set(&mut p, 2);
    let watched = once(entry(links[0].near, 1, READABLE));
    let number = add(&mut p, set, watched);
    let mut waiters = [1, 2].map(|place| Waiter::new(&mut p, place));
    for waiter in &mut waiters {
        waiter.park(set, 4);
    }

    let mut handled = [0; 2];
    for _ in 0..MESSAGES {
        say(&mut other, &links[0]);
        assert!(
            turns_until(|| waiters.iter().any(|waiter| waiter.thread.is_done())),
            "a wake is lost"
        );
        let done = waiters.each_ref().map(|waiter| waiter.thread.is_done());
        assert_ne!(done, [true; 2], "one message, and two threads got it");
        let who = done
            .iter()
            .position(|&done| done)
            .expect("a waiter finished");
        assert!(waiters[1 - who].rests(), "the other one waits again");
        let events = waiters[who].finish(&p).expect("an event");
        assert_eq!(found(&events), [(1, HAS_MESSAGE)]);
        hear(&mut p, &links[0]);
        handled[who] += 1;
        waiters[who].park(set, 4);
        change(&mut p, (set, number), watched).expect("change");
    }
    c.check("with once, each message is an event for one of two threads")
        .equals(handled.iter().sum::<usize>(), MESSAGES);
    c.check("and no other one comes while both wait")
        .equals(waiters.each_ref().map(Waiter::rests), [true; 2]);

    // The number is known before an event can have it.
    say(&mut other, &links[1]);
    let number = add(&mut p, set, paused_for(&links[1]));
    let rest = waiters.each_ref().map(Waiter::rests);
    change(&mut p, (set, number), entry(links[1].near, 2, READABLE)).expect("change");
    let events = waiters
        .each_mut()
        .map(|waiter| waiter.finish(&p).expect("an event"));
    c.check("a paused entry has no event before it is armed")
        .equals(rest, [true; 2]);
    c.check("and its event then goes to both, with a number that is known")
        .equals(
            events
                .each_ref()
                .map(|events| (events.len(), events[0].entry)),
            [(1, number); 2],
        );
}

/// 300 entries were ready and are not any more, and the one behind them is.
pub(super) fn stale(c: &mut Checks) {
    const STALE: usize = 300;

    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, STALE / 4 + 1);
    let set = new_set(&mut p, 512);
    let (last, first) = links.split_last().expect("a channel");
    for link in first {
        for _ in 0..4 {
            add(&mut p, set, entry(link.near, 0, READABLE));
        }
    }
    add(&mut p, set, entry(last.near, 1, READABLE));

    for deadline in [0, FOREVER] {
        for link in first {
            say(&mut other, link);
        }
        say(&mut other, last);
        for link in first {
            hear(&mut p, link);
        }
        let looks = LOOKS.load(Ordering::Relaxed);
        let before = rounds();
        let args = wait_args(set, (0, ALL_EVENTS), deadline);
        p.post(syscall::WAIT_SET_WAIT, args);
        let is_done = turns_until(|| p.is_done());
        let result = is_done.then(|| p.finish()).expect("the wait goes on");
        let looks = LOOKS.load(Ordering::Relaxed) - looks;
        c.check("a wait goes past 300 entries that are not ready any more")
            .equals(
                reported(&p, 0, result).map(|events| found(&events)),
                Ok(alloc::vec![(1, HAS_MESSAGE)]),
            );
        c.check("with one look at each, in holds of 128 looks")
            .equals((looks, rounds() - before), (STALE + 1, 3));
        hear(&mut p, last);
        c.check("and then nothing is ready")
            .equals(poll(&mut p, set, 1), NOTHING);
    }
}

/// An event is ready, and a page of the array is absent.
pub(super) fn pages(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let set = new_set(&mut p, 4);
    add(&mut p, set, once(entry(links[0].near, 1, READABLE)));
    say(&mut other, &links[0]);
    let space = p.space();
    let slot = p.slot();
    let one = SetEvent::SIZE as u64;
    // An array over two pages. The event goes to the first one, and the second one
    // is absent. No other array is there.
    let array = [raw(set), ARRAYS + PAGE - one, 2, 0, 0];
    let written = |p: &Proxy| {
        let mut bytes = [0; SetEvent::SIZE];
        p.read(ARRAYS + PAGE - one, &mut bytes);
        SetEvent::decode(&bytes).key
    };

    space.change(ARRAYS + PAGE, PageChange::Leave);
    p.post(syscall::WAIT_SET_WAIT, array);
    let waits = turns_until(|| is_waiting(slot));
    space.refuse();
    let refused = turns_until(|| p.is_done()).then(|| p.finish());
    c.check("a page that cannot be supplied fails the wait")
        .equals(
            (waits, refused, written(&p)),
            (true, Some(Err(AxiomError::PageUnavailable)), 0),
        );

    p.post(syscall::WAIT_SET_WAIT, array);
    let waits = turns_until(|| is_waiting(slot));
    space.change(ARRAYS + PAGE, PageChange::Arrive);
    let result = turns_until(|| p.is_done()).then(|| p.finish());
    c.check("the event is still there, and comes with the page after the deadline")
        .equals((waits, result, written(&p)), (true, Some(Ok(1)), 1));

    hear(&mut p, &links[0]);
    space.change(ARRAYS + PAGE, PageChange::Leave);
    c.check("without an event, an absent page does not hold up the deadline")
        .equals(
            quick(&mut p, syscall::WAIT_SET_WAIT, array),
            Err(AxiomError::TimedOut),
        );
    space.change(ARRAYS + PAGE, PageChange::Arrive);

    // The deadline passes while the call waits for the page.
    add(&mut p, set, entry(links[0].near, 2, READABLE));
    say(&mut other, &links[0]);
    space.change(ARRAYS + PAGE, PageChange::Leave);
    let [set_arg, at, count, ..] = array;
    p.post(
        syscall::WAIT_SET_WAIT,
        [set_arg, at, count, deadline_in(FAR), 0],
    );
    let waits = turns_until(|| is_waiting(slot));
    clock::advance_to(clock::ticks() + FAR);
    some_turns();
    let still_waits = is_waiting(slot);
    space.change(ARRAYS + PAGE, PageChange::Arrive);
    let result = turns_until(|| p.is_done()).then(|| p.finish());
    c.check("a deadline that passes during that wait does not end it")
        .equals(
            (waits, still_waits, result, written(&p)),
            (true, true, Some(Ok(1)), 2),
        );

    // The entry stays on the list, so there is one to look at.
    hear(&mut p, &links[0]);
    let looks = LOOKS.load(Ordering::Relaxed);
    let change = space.begin_protect((ARRAYS + PAGE, PAGE), Permissions::READ);
    p.post(syscall::WAIT_SET_WAIT, array);
    let waits = turns_until(|| is_waiting(slot));
    change.complete(|| ()).expect("protect the array");
    let result = turns_until(|| p.is_done()).then(|| p.finish());
    let looks = LOOKS.load(Ordering::Relaxed) - looks;
    c.check("a change of the array that is not finished comes first, before any look")
        .equals(
            (waits, result, looks),
            (true, Some(Err(AxiomError::InvalidArgument)), 0),
        );

    say(&mut other, &links[0]);
    p.write(ARRAYS, &[0xaa; 2 * SetEvent::SIZE]);
    let read_only = quick(&mut p, syscall::WAIT_SET_WAIT, array);
    space.unmap(ARRAYS + PAGE);
    let unmapped = quick(&mut p, syscall::WAIT_SET_WAIT, array);
    c.check("an array of which only the start can be written gets no event")
        .equals(
            ([read_only, unmapped], written(&p)),
            ([Err(AxiomError::InvalidArgument); 2], 2),
        );
    let events = poll(&mut p, set, 2);
    let mut behind = [0; SetEvent::SIZE];
    p.read(ARRAYS + one, &mut behind);
    c.check("the event is there for the next wait, which writes nothing behind it")
        .equals(
            (events.map(|events| found(&events)), behind),
            (Ok(alloc::vec![(2, HAS_MESSAGE)]), [0xaa; SetEvent::SIZE]),
        );
}

/// The page with the record of an add and of a change is absent, or read-only.
pub(super) fn records(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let near = links[0].near;
    let mut second = p.sibling();
    close(&mut p, second.thread);
    let (space, slot) = (p.space(), p.slot());

    for (what, number) in [
        ("an add", syscall::WAIT_SET_ADD),
        ("a change", syscall::WAIT_SET_CHANGE),
    ] {
        let set = new_set(&mut p, 2);
        let resting = add(&mut p, set, entry(near, 1, READABLE));
        let args = if number == syscall::WAIT_SET_ADD {
            [raw(set), RECORD, 0, 0, 0]
        } else {
            [raw(set), resting, RECORD, 0, 0]
        };
        p.write(RECORD, &entry(near, 2, WRITABLE).encode());

        space.change(PATH_A, PageChange::Leave);
        p.post(number, args);
        let waits = turns_until(|| is_waiting(slot));
        space.refuse();
        let refused = turns_until(|| p.is_done()).then(|| p.finish());
        c.check(&alloc::format!(
            "{what} whose record cannot be supplied has no effect"
        ))
        .equals(
            (waits, refused, ready(&mut p, set)),
            (true, Some(Err(AxiomError::PageUnavailable)), Vec::new()),
        );

        p.post(number, args);
        let waits = turns_until(|| is_waiting(slot));
        space.change(PATH_A, PageChange::Arrive);
        let done = turns_until(|| p.is_done()).then(|| p.finish().is_ok());
        c.check(&alloc::format!("{what} goes on when the record is there"))
            .equals(
                (waits, done, ready(&mut p, set)),
                (true, Some(true), alloc::vec![(2, WRITABLE.bits())]),
            );

        space.change(PATH_A, PageChange::Leave);
        p.post(number, args);
        let waits = turns_until(|| is_waiting(slot));
        second.post(syscall::CLOSE, [raw(set), 0, 0, 0, 0]);
        let closed = turns_until(|| second.is_done()).then(|| second.finish());
        let ended = turns_until(|| p.is_done()).then(|| p.finish());
        space.change(PATH_A, PageChange::Arrive);
        c.check(&alloc::format!(
            "{what} ends when its set is closed meanwhile"
        ))
        .equals(
            (waits, closed, ended),
            (true, Some(Ok(0)), Some(Err(AxiomError::InvalidHandle))),
        );
    }

    let set = new_set(&mut p, 2);
    let itself = quick(&mut p, syscall::THREAD_SELF, [0; 5]).expect("thread_self");
    let itself = entry(crate::tests::msg::handle(itself), 3, SETTLED);
    p.write(RECORD, &itself.encode());
    second.post(syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0]);
    assert!(turns_until(|| second.is_done()), "the add of a sibling");
    let number = second.finish().expect("an entry for the first thread");
    c.check("a thread cannot change the entry with which another one watches it")
        .equals(
            change(&mut p, (set, number), itself),
            Err(AxiomError::InvalidArgument),
        );

    p.write(RECORD, &entry(near, 4, WRITABLE).encode());
    space
        .begin_protect((PATH_A, PAGE), Permissions::READ)
        .complete(|| ())
        .expect("protect the record");
    quick(&mut p, syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0]).expect("wait_set_add");
    c.check("a record can be in a page that the program only reads")
        .equals(ready(&mut p, set), alloc::vec![(4, WRITABLE.bits())]);
}

pub(super) fn deadlines(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let set = new_set(&mut p, 4);
    add(&mut p, set, entry(links[0].near, 1, READABLE));

    TimedCall {
        caller: &mut p,
        number: syscall::WAIT_SET_WAIT,
        args: wait_args(set, (0, 4), 0),
        deadline: 3,
        late: AxiomError::TimedOut,
        undo: &mut || {},
    }
    .check(c);
    say(&mut other, &links[0]);
    let done = turns_until(|| p.is_done());
    c.check("a message still ends the wait")
        .equals(done.then(|| p.finish()), Some(Ok(1)));
    c.check("an event that is there is returned after the deadline")
        .equals(ready(&mut p, set), alloc::vec![(1, HAS_MESSAGE)]);
    hear(&mut p, &links[0]);

    // The deadline passes after the message has come and before the next look.
    p.post(
        syscall::WAIT_SET_WAIT,
        wait_args(set, (0, 4), deadline_in(FAR)),
    );
    assert!(waits_in(p.slot(), is_set), "the wait parks");
    arm(1, || clock::advance_to(clock::ticks() + FAR));
    say(&mut other, &links[0]);
    let done = turns_until(|| p.is_done());
    c.check("a message that comes with the deadline wins over it")
        .equals(done.then(|| p.finish()), Some(Ok(1)));
}

/// A thread waits for room, and a message on a second channel cancels the wait.
pub(super) fn cancel(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 2);
    let set = new_set(&mut p, 2);
    let (work, cancel) = (&links[0], &links[1]);
    for _ in 0..QUEUE_MESSAGES {
        send(&mut p, work.near, b"x", &[]).expect("fill the queue");
    }
    add(&mut p, set, entry(work.near, 1, WRITABLE));
    add(&mut p, set, entry(cancel.near, 2, READABLE));
    let mut waiter = Waiter::new(&mut p, 1);

    waiter.park(set, 2);
    say(&mut other, cancel);
    c.check("a message on a second channel cancels a wait for room")
        .equals(
            waiter.finish(&p).map(|events| found(&events)),
            Ok(alloc::vec![(2, HAS_MESSAGE)]),
        );
    c.check("and the queue is still full")
        .equals(send(&mut p, work.near, b"x", &[]), Err(AxiomError::Busy));
    hear(&mut p, cancel);
    waiter.park(set, 2);
    receive(&mut other, work.far, 1, 0).expect("make room");
    c.check("the next wait ends with the room").equals(
        waiter.finish(&p).map(|events| found(&events)),
        Ok(alloc::vec![(1, WRITABLE.bits())]),
    );
}

/// A frame for the peer, which sends it back.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = alloc::vec![
        0x02, 0, 0, 0, 0, 0x01, 0x52, 0x54, 0, 0x12, 0x34, 0x56, 0x88, 0xb5
    ];
    out.extend_from_slice(payload);
    out
}

/// The network device gives no signal, so the wait looks at it again and again.
fn far_timer() -> SetEntry {
    SetEntry {
        conditions: TIMER,
        deadline: deadline_in(FAR),
        ..SetEntry::default()
    }
}

pub(super) fn network(c: &mut Checks) {
    let device = objects::net_device().expect("a network device is bound");
    let (mut p, handles) = current(&[(device, Rights::READ | Rights::WRITE)]);
    let (mut other, _) = current(&[]);
    let links = links(&p, &other, 1);
    let device = handles[0];
    let set = new_set(&mut p, 4);
    add(&mut p, set, entry(links[0].near, 1, READABLE));
    let mut received = [0; 64];

    // It does not keep a thread from its looks at the device.
    let far = add(&mut p, set, far_timer());
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(set, 4);
    // This thread waits without a deadline until it knows of the device.
    let number = add(&mut p, set, entry(device, 2, READABLE));
    let end = clock::ticks() + 4 * net::POLL_TICKS;
    let early =
        turns_until(|| waiter.thread.is_done() || clock::ticks() > end) && waiter.thread.is_done();
    c.check("the time to look at the device again does not end the wait")
        .equals(early, false);
    net::send(&frame(b"E-set")).expect("send");
    c.check("a frame ends a wait that began before the device was added")
        .equals(
            waiter.finish(&p).map(|events| found(&events)),
            Ok(alloc::vec![(2, HAS_MESSAGE)]),
        );
    remove(&mut p, (set, far)).expect("remove the timer");
    say(&mut other, &links[0]);
    c.check("it is reported beside a message, for as long as it is there")
        .equals(
            [ready(&mut p, set), ready(&mut p, set)].map(sorted),
            [
                [1, 2].map(|key| (key, HAS_MESSAGE)).to_vec(),
                [1, 2].map(|key| (key, HAS_MESSAGE)).to_vec(),
            ],
        );
    net::receive(&mut received).expect("receive");
    hear(&mut p, &links[0]);
    c.check("and not after that")
        .equals(ready(&mut p, set), Vec::new());

    p.post(
        syscall::WAIT_SET_WAIT,
        wait_args(set, (0, 4), deadline_in(FAR)),
    );
    assert!(waits_in(p.slot(), is_set), "the wait parks");
    clock::advance_to(clock::ticks() + FAR);
    let done = turns_until(|| p.is_done());
    c.check("without a frame, a wait that looks at the device ends at its deadline")
        .equals(done.then(|| p.finish()), Some(Err(AxiomError::TimedOut)));

    net::send(&frame(b"E-set")).expect("send");
    let end = clock::ticks() + FAR;
    while !net::ready() && clock::ticks() < end {}
    let once_only = once(entry(device, 3, READABLE));
    change(&mut p, (set, number), once_only).expect("change");
    let reports = [ready(&mut p, set), ready(&mut p, set)];
    c.check("a device entry can report once")
        .equals(reports, [alloc::vec![(3, HAS_MESSAGE)], Vec::new()]);
    net::receive(&mut received).expect("receive");

    c.check("a device has no other condition").equals(
        [WRITABLE, SETTLED].map(|other| try_add(&mut p, set, entry(device, 0, other))),
        [Err(AxiomError::Unsupported); 2],
    );
    waiter.park(set, 4);
    close(&mut p, device);
    c.check("a closed device handle takes its entry along")
        .equals(
            (waiter.rests(), remove(&mut p, (set, number))),
            (true, Err(AxiomError::NotFound)),
        );
    net::send(&frame(b"Q")).expect("quit");
}
