//! `test-udev-set`: wait sets with a device and its interrupts (ADR 0061, W3).
//!
//! The first disk behind a port sends most messages. A hook sends those that have to come
//! at one point of a call from the CPU to itself.
//!
//! - **Reports:** a message is an event wherever it comes: before the add, between the bits
//!   and the count, between the look and the park, and in the acknowledgment.
//! - **Threads:** the one that takes the bit can fail, and the others get the event.
//! - **Sources:** each has a bit of its own, and a set can have several.
//! - **Changes** of a set on which a thread waits.
//! - **A device** that settles, or is stuck.
//! - **Ends:** no bit and no entry of one use shows up in the next one. See
//!   [`super::set_ends`].
//! - **Failures:** see [`super::set_rows`].
//! - **A program** that waits in one set for a channel, a timer, its disk, and the
//!   interrupt of the disk.
//!
//! No check depends on the speed of the host. A step that gives up fails the case.

#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::DeviceState;
use abi::process::ExitStatus;
use abi::wait_set::{ONCE, SetEntry};
use abi::{AxiomError, Handle, syscall, user};
use alloc::vec::Vec;

use super::disk::settled;
use super::interrupts::{Disk, ENTRY, LIMIT, Use, mapped_pages, run_devicetest};
use super::{Disks, Hooked, Root, assign, set_ends, set_rows, start, state, stop, wait};
use crate::arch::paging::PageChange;
use crate::arch::{self, InterruptSource, SourceSet};
use crate::devices::registry;
use crate::devices::reset::hooks::{HIDE_CONFIRMATION, HOLD, INTO_UNMASK};
use crate::scheduler::{self, Block, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    arm, arm_look, is_waiting, registrations, resources, settles, turns_until, warm_up,
};
use crate::tests::proxy::{Proxy, raw};
use crate::tests::set_client::{
    ALL_EVENTS, ARRAY, ARRAYS, Reported, Waiter, add, change, entry, new_set, paused, poll, quick,
    remove, reported, some_turns, wait_args,
};

pub(super) const READABLE: Conditions = Conditions::READABLE;
pub(super) const SETTLED: Conditions = Conditions::SETTLED;
pub(super) const LATE: AxiomError = AxiomError::TimedOut;

/// The key, the conditions, and the value of each event.
pub(super) type Found = Result<Vec<(u64, u32, u64)>, AxiomError>;

pub(in crate::tests) fn run() {
    let mut c = Checks::new("udev-set");
    warm_up();
    let disks = Disks::find();
    let mut disk = Disk::new(disks.modern);
    // The first assignment maps the table for good.
    drop(Use::begin(&Root::new(), &mut disk));
    assert!(disks.modern.settles_as(DeviceState::Free), "it ends");
    let baseline = resources();
    let kept = (arch::bound_vectors(), mapped_pages());

    for (name, group) in [
        (
            "reports leave nothing",
            reports as fn(&mut Checks, &mut Disk),
        ),
        ("nor do threads that share a set", threads),
        ("nor does a bit for each source", bits),
        ("nor do two sources in one set", two_sources),
        ("nor do changes beside a wait", changes),
        ("nor does a device in a set", device),
        ("nor does an interrupt that is closed", set_ends::closed),
        ("nor does a device that is stopped", set_ends::stopped),
        ("nor does a source with a new owner", set_ends::next_owner),
        (
            "nor does one that comes back to the set",
            set_ends::same_set,
        ),
        ("nor do ends beside a wait", set_ends::beside),
        ("nor do an entry and a wait together", set_rows::exclusion),
        ("nor do refused entries", set_rows::refusals),
        ("nor does the program", program),
    ] {
        group(&mut c, &mut disk);
        settled(&mut c, disks, &baseline, name);
        c.check("and every vector is back, and no page of a device was mapped again")
            .equals((arch::bound_vectors(), mapped_pages()), kept);
    }
    c.finish();
}

pub(super) fn once(entry: SetEntry) -> SetEntry {
    SetEntry {
        flags: ONCE,
        ..entry
    }
}

pub(super) fn found(reported: Reported) -> Found {
    let events = reported?;
    Ok(events
        .iter()
        .map(|event| (event.key, event.conditions, event.value))
        .collect())
}

/// The events that are there now.
pub(super) fn events(p: &mut Proxy, set: Handle) -> Found {
    found(poll(p, set, ALL_EVENTS))
}

/// One event of an interrupt.
#[expect(
    clippy::unnecessary_wraps,
    reason = "it is compared with what a call returns"
)]
pub(super) fn one(key: u64, count: u64) -> Found {
    Ok(alloc::vec![(key, READABLE.bits(), count)])
}

/// One event of a device.
#[expect(
    clippy::unnecessary_wraps,
    reason = "it is compared with what a call returns"
)]
pub(super) fn has_settled(key: u64) -> Found {
    Ok(alloc::vec![(key, SETTLED.bits(), 0)])
}

/// The sources for which the thread of `waiter` waits.
pub(super) fn sources(waiter: &Waiter) -> SourceSet {
    let state = scheduler::state(waiter.thread.slot);
    let ThreadState::Blocked(Block::Set { sources, .. }) = state else {
        panic!("the thread does not wait on a set: {state:?}");
    };
    sources
}

pub(super) fn only(source: InterruptSource) -> SourceSet {
    let mut sources = SourceSet::EMPTY;
    sources.insert(source);
    sources
}

/// Sends a message from the CPU to itself, and waits until it is counted.
pub(super) fn send(source: InterruptSource) {
    let count = source.deliveries() + 1;
    arch::testing::send_message(source);
    assert!(settles(|| source.deliveries() >= count), "a message comes");
}

/// A driver whose interrupt is in a set, with the key 1.
pub(super) fn watching(root: &Root, disk: &mut Disk) -> (Use, Handle, u64) {
    let mut user = Use::begin(root, disk);
    let set = new_set(&mut user.p, 4);
    let number = add(&mut user.p, set, entry(user.interrupt, 1, READABLE));
    (user, set, number)
}

/// Lets the first thread wait for an event, which has to come.
fn wait_for_event(user: &mut Use, set: Handle) -> Found {
    let args = wait_args(set, (0, ALL_EVENTS), FOREVER);
    user.p.post(syscall::WAIT_SET_WAIT, args);
    assert!(turns_until(|| user.p.is_done()), "a message is lost");
    let result = user.p.finish();
    found(reported(&user.p, 0, result))
}

fn reports(c: &mut Checks, disk: &mut Disk) {
    let (mut user, set, number) = watching(&Root::new(), disk);
    let source = user.source;
    c.check("an interrupt without a message has no event")
        .equals(events(&mut user.p, set), Err(LATE));

    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    c.check("a thread that waits on the set looks at its source")
        .equals((sources(&waiter), registrations()), (only(source), 1));
    disk.read_until(source, 1);
    c.check("a message of the disk ends the wait, with the count")
        .equals(found(waiter.finish(&user.p)), one(1, 1));
    let again = [(); 2].map(|()| events(&mut user.p, set));
    c.check("each wait reports it until it is acknowledged")
        .equals(again, [one(1, 1), one(1, 1)]);
    c.check("a wait for the interrupt with the deadline 0 acknowledges it")
        .equals(
            (user.wait(1, 0), events(&mut user.p, set)),
            (Err(LATE), Err(LATE)),
        );

    arm(1, move || arch::testing::send_message(source));
    c.check("a message between the round and the park is an event")
        .equals(wait_for_event(&mut user, set), one(1, 2));
    assert_eq!(user.wait(2, 0), Err(LATE), "it acknowledges");
    // The entry is on the ready list for one more look, which finds nothing.
    arm_look(move || {
        arch::testing::send_message(source);
        assert_eq!(source.deliveries(), 3, "it comes in the look");
    });
    c.check("and so is one directly after the look at the count")
        .equals(wait_for_event(&mut user, set), one(1, 3));

    disk.read_until(source, 4);
    c.check("two messages without an acknowledgment stop the source, as ever")
        .equals(disk.source().1, [true; 2]);
    c.check("an acknowledgment of the first ones returns the new count at once")
        .equals(user.wait(3, 0), Ok(4));
    let hook = Hooked::on(&INTO_UNMASK);
    let result = user.wait(4, 0);
    drop(hook);
    c.check("a message inside the acknowledgment of the last one is an event")
        .equals(
            (result, wait_for_event(&mut user, set)),
            (Err(LATE), one(1, 5)),
        );

    remove(&mut user.p, (set, number)).expect("remove");
    c.check("without its entry it is none")
        .equals(events(&mut user.p, set), Err(LATE));
    add(&mut user.p, set, entry(user.interrupt, 2, READABLE));
    c.check("one from before the add is reported after it")
        .equals(events(&mut user.p, set), one(2, 5));
}

/// The thread in the place `at` gets a page for its events only when the check says so.
fn threads(c: &mut Checks, disk: &mut Disk) {
    const MESSAGES: u64 = 12;
    let (mut user, set, number) = watching(&Root::new(), disk);
    let source = user.source;
    let space = user.p.space();
    let mut waiters = [1, 2].map(|place| Waiter::new(&mut user.p, place));
    // The two arrays are on different pages.
    let pages = [1, 2].map(|place| (ARRAYS + place * ARRAY) & !(user::PAGE_SIZE - 1));
    assert_ne!(pages[0], pages[1], "each has its own page");

    let mut seen = 0;
    for (failing, page) in pages.into_iter().enumerate() {
        for waiter in &mut waiters {
            waiter.park(set, 4);
        }
        space.change(page, PageChange::Leave);
        seen += 1;
        disk.read_until(source, seen);
        let slot = waiters[failing].thread.slot;
        let waits = turns_until(|| is_waiting(slot));
        let other = found(waiters[1 - failing].finish(&user.p));
        space.refuse();
        assert!(turns_until(|| waiters[failing].thread.is_done()), "it ends");
        let result = waiters[failing].thread.finish();
        space.change(page, PageChange::Arrive);
        c.check("two threads wait, one fails for its page, and the other one has the event")
            .equals(
                (waits, result, other),
                (true, Err(AxiomError::PageUnavailable), one(1, seen)),
            );
        c.check("the event is still there").equals(
            (events(&mut user.p, set), user.wait(seen, 0)),
            (one(1, seen), Err(LATE)),
        );
    }

    let entry = once(entry(user.interrupt, 1, READABLE));
    change(&mut user.p, (set, number), entry).expect("change");
    for waiter in &mut waiters {
        waiter.park(set, 4);
    }
    let mut handled = 0;
    for _ in 0..MESSAGES {
        seen += 1;
        disk.read_until(source, seen);
        some_turns();
        let done = waiters.each_ref().map(|waiter| waiter.thread.is_done());
        assert_ne!(done, [true; 2], "one message, and two threads got it");
        let who = done.iter().position(|&done| done).expect("a wake is lost");
        assert_eq!(found(waiters[who].finish(&user.p)), one(1, seen));
        assert!(waiters[1 - who].rests(), "the other one waits again");
        handled += 1;
        assert_eq!(user.wait(seen, 0), Err(LATE), "it acknowledges");
        waiters[who].park(set, 4);
        change(&mut user.p, (set, number), entry).expect("change");
    }
    c.check("with once, each message is an event for one of two threads")
        .equals(
            (handled, waiters.each_ref().map(Waiter::rests)),
            (MESSAGES, [true; 2]),
        );
}

/// Every free vector in turn, so also those in the last word of the bits.
fn bits(c: &mut Checks, _: &mut Disk) {
    let vectors: Vec<_> = core::iter::from_fn(|| arch::message_interrupt().ok()).collect();
    let mut all = SourceSet::EMPTY;
    let mut new = 0;
    for vector in &vectors {
        new += usize::from(all.insert(vector.source()));
        new -= usize::from(all.insert(vector.source()));
    }
    all.take_signals();

    let mut right = 0;
    for vector in &vectors {
        arch::testing::count_message(vector.source());
        let with_signal = vectors
            .iter()
            .filter(|other| only(other.source()).has_signal());
        let is_own = with_signal.count() == 1 && only(vector.source()).has_signal();
        let taken: Vec<_> = all.take_signals().iter().collect();
        right += usize::from(is_own && taken == [vector.source()] && !all.has_signal());
    }
    c.check("each source has a bit of its own, which one take clears")
        .equals((new, right), (vectors.len(), vectors.len()));

    for vector in &vectors {
        arch::testing::count_message(vector.source());
    }
    let first = vectors.first().expect("a free vector").source();
    let was_there = [(); 2].map(|()| all.remove(first));
    let rest = all.take_signals().iter().count();
    c.check("a take leaves the bits of other sources alone")
        .equals(
            (
                was_there,
                rest,
                all.has_signal(),
                only(first).take_signals(),
            ),
            ([true, false], vectors.len() - 1, false, only(first)),
        );
    for vector in vectors {
        vector.undo();
    }
}

/// A second interrupt of the disk, of an entry that the disk itself does not use.
fn second(user: &mut Use, disk: &Disk) -> (Handle, InterruptSource) {
    const OTHER: u16 = ENTRY + 1;
    let args = [raw(user.device), OTHER.into(), 0, 0, 0];
    let interrupt = user
        .p
        .call(syscall::INTERRUPT_CREATE, args)
        .map(super::handle);
    let source = registry::interrupt_entry(disk.place.address, OTHER);
    let (source, _) = source.expect("an entry with a vector");
    (interrupt.expect("interrupt_create"), source)
}

fn two_sources(c: &mut Checks, disk: &mut Disk) {
    let (mut user, set, _) = watching(&Root::new(), disk);
    let (interrupt, source) = second(&mut user, disk);
    add(&mut user.p, set, entry(interrupt, 2, READABLE));
    let mut waiter = Waiter::new(&mut user.p, 1);

    waiter.park(set, 4);
    let mut both = only(user.source);
    both.insert(source);
    c.check("a thread looks at both sources of its set")
        .equals(sources(&waiter), both);
    send(source);
    c.check("a message of the second one is an event of that entry alone")
        .equals(found(waiter.finish(&user.p)), one(2, 1));

    disk.read_until(user.source, 1);
    let mut found = events(&mut user.p, set).expect("two events");
    found.sort_unstable();
    c.check("both have an event").equals(
        found,
        alloc::vec![(1, READABLE.bits(), 1), (2, READABLE.bits(), 1)],
    );
    assert_eq!(user.wait(1, 0), Err(LATE), "it acknowledges");
    c.check("the acknowledgment of one leaves the other")
        .equals(events(&mut user.p, set), one(2, 1));
}

fn changes(c: &mut Checks, disk: &mut Disk) {
    let mut user = Use::begin(&Root::new(), disk);
    let source = user.source;
    let set = new_set(&mut user.p, 4);
    let watched = entry(user.interrupt, 1, READABLE);
    let mut waiter = Waiter::new(&mut user.p, 1);

    waiter.park(set, 4);
    let before = sources(&waiter);
    let number = add(&mut user.p, set, watched);
    let rests = waiter.rests();
    disk.read_until(source, 1);
    c.check("an interrupt that is added beside a wait ends it with its message")
        .equals(
            (before, rests, found(waiter.finish(&user.p))),
            (SourceSet::EMPTY, true, one(1, 1)),
        );
    assert_eq!(user.wait(1, 0), Err(LATE), "it acknowledges");

    waiter.park(set, 4);
    change(&mut user.p, (set, number), paused(watched)).expect("change");
    disk.read_until(source, 2);
    let rests = waiter.rests();
    change(&mut user.p, (set, number), watched).expect("change");
    c.check("a message for a paused entry is an event once a change arms it")
        .equals((rests, found(waiter.finish(&user.p))), (true, one(1, 2)));

    change(&mut user.p, (set, number), once(watched)).expect("change");
    let first = events(&mut user.p, set);
    assert_eq!(user.wait(2, 0), Err(LATE), "it acknowledges");
    disk.read_until(source, 3);
    let after = events(&mut user.p, set);
    change(&mut user.p, (set, number), once(watched)).expect("change");
    c.check("with once, a message after the report waits for a change")
        .equals(
            (first, after, events(&mut user.p, set)),
            (one(1, 2), Err(LATE), one(1, 3)),
        );
    assert_eq!(user.wait(3, 0), Err(LATE), "it acknowledges");

    waiter.park(set, 4);
    remove(&mut user.p, (set, number)).expect("remove");
    let rests = waiter.rests();
    c.check("a thread that waits forgets a source that is removed")
        .equals((rests, sources(&waiter)), (true, SourceSet::EMPTY));
    let other = new_set(&mut user.p, 1);
    add(&mut user.p, other, watched);
    disk.read_until(source, 4);
    c.check("the interrupt can go to another set, which gets the next message")
        .equals(
            (waiter.rests(), events(&mut user.p, other)),
            (true, one(1, 4)),
        );
}

fn device(c: &mut Checks, disk: &mut Disk) {
    let place = disk.place;
    let root = Root::new();
    let (mut p, list) = root.program();
    let set = new_set(&mut p, 4);
    let mut waiter = Waiter::new(&mut p, 1);

    let held = Hooked::on(&HOLD);
    let device = assign(&mut p, list, place.number()).expect("device_assign");
    let watched = once(entry(device, 9, SETTLED));
    let number = add(&mut p, set, watched);
    waiter.park(set, 4);
    c.check("a device in its first reset has no event").equals(
        (waiter.rests(), place.state()),
        (true, DeviceState::Preparing),
    );
    drop(held);
    assert!(place.settles_as(DeviceState::Ready), "the reset ends");
    c.check("one that is ready has")
        .equals(found(waiter.finish(&p)), has_settled(9));

    start(&mut p, device).expect("device_start");
    change(&mut p, (set, number), watched).expect("change");
    c.check("and so has one that is running")
        .equals(events(&mut p, set), has_settled(9));

    let held = Hooked::on(&HOLD);
    stop(&mut p, device).expect("device_stop");
    change(&mut p, (set, number), watched).expect("change");
    waiter.park(set, 4);
    c.check("one that stops has none").equals(
        (waiter.rests(), place.state()),
        (true, DeviceState::Stopping),
    );
    let hidden = Hooked::on(&HIDE_CONFIRMATION);
    drop(held);
    assert!(place.settles_as(DeviceState::Stuck), "the reset fails");
    c.check("one that is stuck has settled").equals(
        (found(waiter.finish(&p)), wait(&mut p, device, 0)),
        (has_settled(9), Ok(DeviceState::Stuck)),
    );
    drop(hidden);

    // The next use takes the disk out of that state, and ends in the usual way.
    let mut user = Use::begin(&root, disk);
    let set = new_set(&mut user.p, 4);
    add(&mut user.p, set, once(entry(user.device, 1, SETTLED)));
    let running = events(&mut user.p, set);
    let args = [raw(user.device), 0, 0, 0, 0];
    quick(&mut user.p, syscall::DEVICE_STOP, args).expect("device_stop");
    add(&mut user.p, set, entry(user.device, 2, SETTLED));
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    assert!(place.settles_as(DeviceState::Free), "it ends");
    let result = found(waiter.finish(&user.p));
    c.check("the end of a use is an event too").equals(
        (running, result, state(&mut user.p, user.device)),
        (has_settled(1), has_settled(2), DeviceState::Ended),
    );
}

fn program(c: &mut Checks, disk: &mut Disk) {
    c.check("a program waits in one set for a channel, a timer, its disk, and its interrupt")
        .equals(run_devicetest(disk, " set"), Ok(ExitStatus::Exited(0)));
    assert_eq!(LIMIT, 2, "the program relies on it");
}
