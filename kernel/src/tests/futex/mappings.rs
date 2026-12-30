//! What a change of the mappings, a page that is absent, and the other waits of a
//! program mean for a thread that waits for a word.

use abi::channel::{FOREVER, WaitCondition};
use abi::memory::{Permissions, UNMAP_TO_RESERVED};
use abi::{AxiomError, syscall};
use alloc::format;
use alloc::vec::Vec;

use super::{
    CHANGED, Checks, Client, ELSEWHERE, FIRST, FREE, INVALID, NEW, OLD, PLACE, PRIVATE, Pair,
    RIGHTS, SECOND, SHARED, TIMED_OUT, WAIT, WAKE, WOKEN, WORDS, Waiter, is_word, map_request,
    process_of, program_with_words, scope, set, some_turns, wait_args, wake_now,
};
use crate::arch::paging::PageChange;
use crate::objects::wait::CallError;
use crate::process::UserReturn;
use crate::scheduler::{self, Block, ThreadSet, ThreadState, clock};
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::{arm, exit_beside, is_waiting, registrations, turns_until, waits_in};
use crate::tests::mem_client::PAGE;
use crate::tests::msg;
use crate::tests::proxy::{DATA, PATH_B, Sibling, raw};

/// The page with the words in the first program, and the one after it.
const PAGE_OF_WORDS: u64 = FREE + WORDS;
const PAGE_AFTER: u64 = PAGE_OF_WORDS + PAGE;
/// The words at the edges of that page, outside and inside.
const OUTSIDE: [u64; 2] = [PAGE_OF_WORDS - 4, PAGE_AFTER];
const INSIDE: [u64; 2] = [PAGE_OF_WORDS, PAGE_AFTER - 4];

/// In how many sets a thread is while it waits.
fn sets(flags: u64) -> u32 {
    if flags == PRIVATE { 1 } else { 2 }
}

/// The program that wakes in a check, and the address of the word in it: another
/// program if the word is shared.
fn waker(pair: &Pair, flags: u64) -> (&Client, u64) {
    if flags == PRIVATE {
        (&pair.first, FIRST)
    } else {
        (&pair.second, SECOND)
    }
}

/// Wakes at most one thread that waits for the common word.
fn wake_one(pair: &Pair, flags: u64) -> Result<u64, CallError> {
    let (client, address) = waker(pair, flags);
    wake_now(client, (address, 1, flags))
}

/// A wait ends with its mapping, and with the last access to it.
pub(super) fn ends(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        for (name, permissions) in [("an unmap", None), ("a protect", Some(Permissions::NONE))] {
            let mut pair = Pair::new();
            let mut outside = OUTSIDE.map(|at| Waiter::parked(&mut pair.first, at, flags));
            let mut inside = INSIDE.map(|at| Waiter::parked(&mut pair.first, at, flags));
            let mut chosen = Waiter::parked(&mut pair.first, FIRST, flags);
            let mut stranger = program_with_words();
            stranger.map_new(PAGE_OF_WORDS, PAGE).expect("map a page");
            super::fill(&mut stranger, PAGE_OF_WORDS);
            let beside = Waiter::parked(&mut stranger, INSIDE[0], flags);
            let before = (outside.each_ref().map(Waiter::rest), beside.rest());
            let woken = wake_one(&pair, flags);

            // No program runs before the count.
            let space = pair.first.hooks();
            match permissions {
                None => space.unmap(PAGE_OF_WORDS),
                Some(none) => space
                    .begin_protect((PAGE_OF_WORDS, PAGE), none)
                    .complete(|| ())
                    .expect("protect"),
            }
            c.check(&format!(
                "the last step of {name} takes the {scope} waits for its words out"
            ))
            .equals((woken, registrations()), (Ok(1), 3 * sets(flags)));

            some_turns();
            c.check("the waits next to it go on, and one at the same address in another program")
                .equals(
                    (outside.each_ref().map(Waiter::rest), beside.rest()),
                    before,
                );
            let woken = OUTSIDE.map(|at| wake_now(&pair.first, (at, 1, flags)));
            c.check("and still get their wakes").equals(
                (woken, outside.each_mut().map(Waiter::result)),
                ([Ok(1); 2], [WOKEN; 2]),
            );
            c.check("those inside end with InvalidArgument")
                .equals(inside.each_mut().map(Waiter::result), [INVALID; 2]);
            c.check("but a thread that was chosen before returns 1")
                .equals(chosen.result(), WOKEN);
        }

        let mut client = program_with_words();
        let mut waiter = Waiter::parked(&mut client, FREE, flags);
        client.hooks().unmap(FREE);
        c.check("an unmap that takes the last reference to the object ends the wait")
            .equals((registrations(), waiter.result()), (0, INVALID));

        let mut client = program_with_words();
        let mut waiter = Waiter::parked(&mut client, FREE, flags);
        let (number, mut args) = client.unmap_args(FREE, PAGE);
        args[3] = UNMAP_TO_RESERVED.into();
        let unmapped = client.proxy.call(number, args);
        c.check("so does one that keeps the range reserved").equals(
            (unmapped, registrations(), waiter.result()),
            (Ok(0), 0, INVALID),
        );

        let mut client = program_with_words();
        let space = client.hooks();
        let mut waiter = Waiter::new(&mut client);
        arm(1, move || space.unmap(FREE));
        waiter.post(wait_args(FREE, flags));
        c.check("and one between the check and the park")
            .equals(waiter.result(), INVALID);
    }
}

/// The address of a wait that has ended gets a new use before its thread runs.
pub(super) fn reuse(c: &mut Checks) {
    let new_words: Vec<u8> = (0..PLACE).flat_map(|_| NEW.to_le_bytes()).collect();

    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut pair = Pair::new();
        let mut old = Waiter::parked(&mut pair.first, FIRST, flags);
        let ran = old.rest().1;
        let space = pair.first.hooks();
        space.unmap(PAGE_OF_WORDS);
        let gone = wake_one(&pair, flags);
        space.map(PAGE_OF_WORDS, &new_words);
        let replaced = wake_now(&pair.first, (FIRST, 1, flags));
        c.check(&format!(
            "no {scope} wake finds a thread whose mapping is gone, before it runs"
        ))
        .equals((gone, replaced, old.rest().1 - ran), (Ok(0), Ok(0), 0));

        let mut new = Waiter::new(&mut pair.first);
        new.post([FIRST, NEW.into(), flags, deadline_in(FAR), 0]);
        assert!(new.parks(), "the new thread parks");
        let woken = [1, 1].map(|count| wake_now(&pair.first, (FIRST, count, flags)));
        c.check("the one wake goes to the thread that waits for the new word")
            .equals(
                (woken, new.result(), old.result()),
                ([Ok(1), Ok(0)], WOKEN, INVALID),
            );
        if flags == SHARED {
            new.post([FIRST, NEW.into(), flags, deadline_in(FAR), 0]);
            assert!(new.parks(), "the new thread parks");
            c.check("a wake for the old object is not one for the new one")
                .equals((wake_one(&pair, flags), new.result()), (Ok(0), TIMED_OUT));
        }

        // The same place of the same object, so the key is the old one.
        pair.first
            .unmap(PAGE_OF_WORDS, PAGE)
            .expect("unmap the new page");
        let same = map_request(pair.handles[0], (PAGE_OF_WORDS, WORDS, PAGE));
        pair.first.map(same).expect("map the old page");
        old.park(FIRST, flags);
        pair.first.hooks().unmap(PAGE_OF_WORDS);
        pair.first.map(same).expect("map it again");
        new.park(FIRST, flags);
        let woken = [wake_one(&pair, flags), wake_one(&pair, flags)];
        c.check("nor does the old wait come back with the same object")
            .equals(
                (woken, new.result(), old.result()),
                ([Ok(1), Ok(0)], WOKEN, INVALID),
            );
    }
}

/// Changes that a wait for a word does not notice. Another wait of the program
/// shows that the kernel has told the program of them.
pub(super) fn ignored(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut pair = Pair::new();
        let mut waiter = Waiter::parked(&mut pair.first, FIRST, flags);
        let client = &mut pair.first;
        let (near, far) = msg::pair(&mut client.proxy, 16, 1);
        let mut other = client.proxy.sibling();
        client.proxy.close(other.thread).expect("close");
        let args = msg::wait_args(&mut client.proxy, near, WaitCondition::Receive, FOREVER);
        other.post(syscall::CHANNEL_WAIT, args);
        assert!(waits_for_message(other.slot), "the other thread waits");
        let (before, looks) = (waiter.rest(), scheduler::switch_ins(other.slot));

        client.map_new(ELSEWHERE, PAGE).expect("map");
        client
            .protect((ELSEWHERE, PAGE), Permissions::READ)
            .expect("protect");
        client.unmap(ELSEWHERE, PAGE).expect("unmap");
        client.hooks().wake();
        some_turns();
        c.check(&format!(
            "a mapping that comes, changes, and goes wakes no {scope} wait for a word"
        ))
        .equals(waiter.rest(), before);
        client
            .protect((FREE, PAGE), Permissions::NONE)
            .expect("protect");
        client.unmap(PAGE_AFTER, PAGE).expect("unmap");
        some_turns();
        c.check("nor do changes of the pages next to it")
            .equals(waiter.rest(), before);

        let closed = client.create(PAGE, RIGHTS).expect("create");
        client.proxy.close(closed).expect("close");
        some_turns();
        let after_close = scheduler::switch_ins(other.slot);
        c.check("nor does a handle that closes, which another wait looks at")
            .equals((waiter.rest(), after_close > looks), (before, true));
        assert!(waits_for_message(other.slot), "the other thread waits");
        let moved = client.create(PAGE, RIGHTS).expect("create");
        let looks = scheduler::switch_ins(other.slot);
        msg::send(&mut client.proxy, far, b"", &[msg::moving(moved, RIGHTS)]).expect("send");
        some_turns();
        let after_move = scheduler::switch_ins(other.slot);
        c.check("nor does one that moves")
            .equals((waiter.rest(), after_move > looks), (before, true));

        client
            .protect((PAGE_OF_WORDS, PAGE), Permissions::READ)
            .expect("protect");
        some_turns();
        c.check("a word that becomes read-only does not end the wait")
            .equals(waiter.rest(), before);
        c.check("and a wake still finds it")
            .equals((wake_one(&pair, flags), waiter.result()), (Ok(1), WOKEN));
    }
}

fn waits_for_message(slot: usize) -> bool {
    waits_in(slot, |block| matches!(block, Block::Message { .. }))
}

/// Calls for a word whose range has a change that is not finished.
pub(super) fn changing(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut pair = Pair::new();
        let mut waiter = Waiter::parked(&mut pair.first, FIRST, flags);
        let mut late = Waiter::new(&mut pair.first);
        let space = pair.first.hooks();

        let change = space.begin_unmap(PAGE_OF_WORDS, PAGE);
        let is_registered = registrations() == sets(flags);
        late.post(wait_args(FIRST, flags));
        let is_late = turns_until(|| is_waiting(late.thread.slot));
        let woken = wake_one(&pair, flags);
        change.complete(|| ()).expect("unmap");
        c.check(&format!(
            "a {scope} wait goes on until the last step of an unmap, and can get a wake"
        ))
        .equals(
            (is_registered, woken, waiter.result()),
            (true, Ok(1), WOKEN),
        );
        c.check("a new one waits for that step and is refused")
            .equals((is_late, late.finish()), (true, INVALID));

        let mut pair = Pair::new();
        let mut waiter = Waiter::new(&mut pair.first);
        let space = pair.first.hooks();
        let change = space.begin_protect((PAGE_OF_WORDS, PAGE), Permissions::READ);
        waiter.post(wait_args(FIRST, flags));
        let is_late = turns_until(|| is_waiting(waiter.thread.slot));
        let args = [FIRST, 1, flags, 0, 0];
        let mut other = super::sibling(&mut pair.first);
        other.post(WAKE, args);
        let waits = turns_until(|| other.is_done() || is_waiting(other.slot)) && !other.is_done();
        change.complete(|| ()).expect("protect");
        let parks = waiter.parks();
        c.check("a protect that leaves READ lets it go on")
            .equals((is_late, parks), (true, true));
        let expected = if flags == PRIVATE {
            // It needs no mapping, and it came before the wait.
            (false, Ok(0))
        } else {
            (true, INVALID)
        };
        c.check("a wake waits for the change only if it needs the mapping")
            .equals((waits, other.finish()), expected);
        c.check("the thread gets the next wake")
            .equals((wake_one(&pair, flags), waiter.result()), (Ok(1), WOKEN));
    }
}

/// The page of the word is absent when the call starts, or leaves during the wait.
pub(super) fn absent(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut pair = Pair::new();
        let mut waiter = Waiter::new(&mut pair.first);
        let space = pair.first.hooks();
        let slot = waiter.thread.slot;
        let leave = || space.change(PAGE_OF_WORDS, PageChange::Leave);
        let arrive = || space.change(PAGE_OF_WORDS, PageChange::Arrive);

        leave();
        waiter.post(wait_args(FIRST, flags));
        let waits = turns_until(|| is_waiting(slot));
        let woken = wake_one(&pair, flags);
        arrive();
        c.check(&format!(
            "a {scope} wait waits for the page first, and no wake meets it"
        ))
        .equals((waits, woken, waiter.parks()), (true, Ok(0), true));

        // The other program keeps the page.
        leave();
        some_turns();
        let has_parked = waiter.rest().0;
        let woken = wake_now(&pair.first, (FIRST, 1, flags));
        c.check("a wake needs no page, not even in its own program")
            .equals((has_parked, woken, waiter.result()), (true, Ok(1), WOKEN));
        arrive();
        waiter.park(FIRST, flags);
        leave();
        c.check("nor in the one that waits")
            .equals((wake_one(&pair, flags), waiter.result()), (Ok(1), WOKEN));

        waiter.post(wait_args(FIRST, flags));
        let waits = turns_until(|| is_waiting(slot));
        set(&mut pair.second, SECOND, NEW);
        arrive();
        c.check("a page that arrives with another value ends the call")
            .equals((waits, waiter.result()), (true, CHANGED));
        set(&mut pair.second, SECOND, OLD);

        // The thread looks again, and only then notices.
        waiter.park(FIRST, flags);
        leave();
        scheduler::wake(ThreadSet::only(slot));
        let waits = turns_until(|| is_waiting(slot));
        let woken = wake_one(&pair, flags);
        arrive();
        c.check("a page that leaves during the wait comes back with the next look")
            .equals((waits, woken, waiter.parks()), (true, Ok(0), true));
        leave();
        scheduler::wake(ThreadSet::only(slot));
        let waits = turns_until(|| is_waiting(slot));
        set(&mut pair.second, SECOND, NEW);
        arrive();
        c.check("and then the value counts")
            .equals((waits, waiter.result()), (true, CHANGED));
        set(&mut pair.second, SECOND, OLD);

        leave();
        waiter.post(wait_args(FIRST, flags));
        let waits = turns_until(|| is_waiting(slot));
        space.refuse();
        c.check("a page that nobody can supply is PageUnavailable")
            .equals(
                (waits, waiter.result()),
                (true, Err(AxiomError::PageUnavailable)),
            );

        late_pages(c, (&mut pair, &mut waiter), flags);
    }
}

/// The page of the word is absent, and the deadline comes first.
fn late_pages(c: &mut Checks, (pair, waiter): (&mut Pair, &mut Waiter), flags: u64) {
    let space = pair.first.hooks();
    let slot = waiter.thread.slot;

    waiter.post(wait_args(FIRST, flags));
    let waits = turns_until(|| is_waiting(slot));
    c.check("a page that has not come by the deadline is TimedOut")
        .equals((waits, waiter.result()), (true, TIMED_OUT));
    waiter.post([FIRST, OLD.into(), flags, 0, 0]);
    c.check("also with a deadline of long ago")
        .equals(waiter.finish(), TIMED_OUT);

    for (name, value, wanted) in [
        (
            "one that comes with the deadline and another value is 0",
            NEW,
            CHANGED,
        ),
        ("and with the same value TimedOut", OLD, TIMED_OUT),
    ] {
        waiter.post(wait_args(FIRST, flags));
        let waits = turns_until(|| is_waiting(slot));
        set(&mut pair.second, SECOND, value);
        clock::advance_to(clock::ticks() + FAR);
        space.change(PAGE_OF_WORDS, PageChange::Arrive);
        c.check(name)
            .equals((waits, waiter.finish()), (true, wanted));
        space.change(PAGE_OF_WORDS, PageChange::Leave);
    }
    space.change(PAGE_OF_WORDS, PageChange::Arrive);
}

/// The mapping keeps the object while threads wait, and the end of a program takes
/// only its own waits.
pub(super) fn last_handle(c: &mut Checks) {
    let mut pair = Pair::with(Permissions::READ);
    let mut waiter = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let mut other = Waiter::parked(&mut pair.first, FIRST, PRIVATE);
    let before = waiter.rest();
    let own_wake = pair.second.proxy.call(WAKE, [SECOND, 1, SHARED, 0, 0]);
    c.check("a program that can only read waits, and wakes nobody through the object")
        .equals((before.0, own_wake), (true, INVALID));

    let [one, two] = pair.handles;
    pair.first.proxy.close(one).expect("close");
    pair.second.proxy.close(two).expect("close");
    some_turns();
    c.check("the last handle to the object closes, and the wait goes on")
        .equals(waiter.rest(), before);
    let woken = pair.first.proxy.call(WAKE, [FIRST, 1, SHARED, 0, 0]);
    c.check("the mapping of another program still wakes it")
        .equals((woken, waiter.result()), (WOKEN, WOKEN));
    assert_eq!(other.result(), TIMED_OUT, "the private wait has no wake");

    waiter.park(SECOND, SHARED);
    other.park(FIRST, SHARED);
    let (before, registered) = (waiter.rest(), registrations());
    exit_beside(process_of(&pair.first), 3);
    let end = pair.first.proxy.end();
    c.check("the end of one program takes its waits, and no other")
        .equals(
            (end, registered, registrations(), waiter.rest()),
            (UserReturn::Exited(3), 4, 2, before),
        );
    exit_beside(process_of(&pair.second), 4);
    c.check("and the end of the other one the last").equals(
        (pair.second.proxy.end(), registrations()),
        (UserReturn::Exited(4), 0),
    );
}

/// A call that waits: its number, its arguments, and what it is blocked for.
type WaitingCall = (u64, [u64; 5], fn(Block) -> bool);

/// A program has threads in the other kinds of wait beside two for a word.
pub(super) fn beside(c: &mut Checks) {
    let mut client = program_with_words();
    client.map_new(ELSEWHERE, PAGE).expect("map");
    let created = client.proxy.create_thread().expect("thread_create");
    let (near, _far) = msg::pair(&mut client.proxy, 64, 0);
    let (_, old) = client.proxy.channel().expect("channel");
    client.hooks().change(ELSEWHERE, PageChange::Leave);
    client.proxy.write(PATH_B, &raw(old).to_le_bytes());
    let is_message: fn(Block) -> bool = |block| matches!(block, Block::Message { .. });
    let channel_wait = msg::wait_args(&mut client.proxy, near, WaitCondition::Receive, FOREVER);
    let calls: [WaitingCall; 9] = [
        (WAIT, [FREE, OLD.into(), PRIVATE, FOREVER, 0], is_word),
        (WAIT, [FREE, OLD.into(), SHARED, FOREVER, 0], is_word),
        (syscall::RANDOM, [ELSEWHERE, 8, 0, 0, 0], |block| {
            block == Block::Page
        }),
        (
            WAIT,
            [ELSEWHERE, OLD.into(), PRIVATE, deadline_in(FAR), 0],
            |block| matches!(block, Block::PageUntil(_)),
        ),
        (syscall::RECEIVE, [raw(old), DATA, 8, 0, 0], is_message),
        (syscall::WAIT_ANY, [PATH_B, 1, 1 << 20, 0, 0], is_message),
        (syscall::CHANNEL_WAIT, channel_wait, is_message),
        (syscall::SLEEP, [1 << 20, 0, 0, 0, 0], |block| {
            matches!(block, Block::Until(_))
        }),
        (
            syscall::THREAD_WAIT,
            [raw(created), FOREVER, DATA, 0, 0],
            |block| matches!(block, Block::Thread { .. }),
        ),
    ];
    let mut siblings: Vec<Sibling> = Vec::new();
    for (number, args, is_wait) in calls {
        let mut sibling = super::sibling(&mut client);
        sibling.post(number, args);
        assert!(waits_in(sibling.slot, is_wait), "call {number} waits");
        siblings.push(sibling);
    }
    let rest = |siblings: &[Sibling]| -> Vec<(ThreadState, u64)> {
        siblings
            .iter()
            .map(|sibling| {
                (
                    scheduler::state(sibling.slot),
                    scheduler::switch_ins(sibling.slot),
                )
            })
            .collect()
    };
    let before = rest(&siblings);
    let registered = registrations();

    let woken = [PRIVATE, SHARED].map(|flags| {
        let woken = wake_now(&client, (FREE, 5, flags));
        some_turns();
        woken
    });
    c.check("a wake for a word wakes no other wait of the program")
        .equals(
            (woken, &rest(&siblings)[2..], registrations()),
            ([Ok(1); 2], &before[2..], registered - 3),
        );
    c.check("the two that wait for it get theirs")
        .equals([siblings[0].finish(), siblings[1].finish()], [WOKEN; 2]);

    siblings[0].post(WAIT, [FREE, OLD.into(), PRIVATE, FOREVER, 0]);
    siblings[1].post(WAIT, [FREE, OLD.into(), SHARED, FOREVER, 0]);
    let parked = [0, 1].map(|index: usize| waits_in(siblings[index].slot, is_word));
    let again = registrations();
    client.proxy.post(syscall::EXIT, [9, 0, 0, 0, 0]);
    let end = client.proxy.end();
    let has_left = siblings
        .iter()
        .all(|sibling| scheduler::state(sibling.slot) == ThreadState::Free);
    c.check("exit ends all of them, and no registration stays")
        .equals(
            (parked, again, end, has_left, registrations()),
            ([true; 2], registered, UserReturn::Exited(9), true, 0),
        );
}
