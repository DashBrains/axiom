//! What `udev-set` checks about the end of a use: nothing of it shows up in the next one.
//!
//! A source can go to another interrupt, of the same device or of the next owner. The bit,
//! the entry, and a thread that waits can all be left from the use before.

use abi::AxiomError;
use abi::device::{DeviceState, RIGHTS};
use alloc::vec::Vec;

use super::interrupts::{Disk, LIMIT, create};
use super::sets::{
    LATE, SETTLED, events, found, has_settled, once, one, only, send, sources, watching,
};
use super::{Hooked, Root, drive, share, stop, wait};
use crate::arch::{self, InterruptSource, MessageInterrupt, SourceSet};
use crate::devices::reset::hooks::HOLD;
use crate::process;
use crate::tests::checks::Checks;
use crate::tests::hooks::{exit_beside, registrations};
use crate::tests::set_client::{
    Waiter, add, change, close, entry, new_set, paused, remove, try_add,
};

const READABLE: abi::conditions::Conditions = super::sets::READABLE;
const GONE: AxiomError = AxiomError::NotFound;

pub(super) fn closed(c: &mut Checks, disk: &mut Disk) {
    let (mut user, set, _) = watching(&Root::new(), disk);
    let source = user.source;
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    close(&mut user.p, user.interrupt);
    c.check("a close takes the entry and the source out of the set, without an event")
        .equals((waiter.rests(), sources(&waiter)), (true, SourceSet::EMPTY));

    user.interrupt = create(&mut user.p, user.device).expect("interrupt_create");
    assert_eq!(disk.source().0, source, "an entry keeps its vector");
    add(&mut user.p, set, entry(user.interrupt, 2, READABLE));
    disk.read_until(source, 1);
    c.check("the next interrupt with the source has its own entry in the set")
        .equals(found(waiter.finish(&user.p)), one(2, 1));

    // Nobody has looked at this message.
    disk.read_until(source, 2);
    let had_signal = only(source).has_signal();
    close(&mut user.p, user.interrupt);
    user.interrupt = create(&mut user.p, user.device).expect("interrupt_create");
    c.check("a bit that nobody has taken goes with the count")
        .equals(
            (had_signal, only(source).has_signal(), source.deliveries()),
            (true, false, 0),
        );
    add(&mut user.p, set, entry(user.interrupt, 3, READABLE));
    let before = events(&mut user.p, set);
    disk.read_until(source, 1);
    c.check("so the next one starts without an event")
        .equals((before, events(&mut user.p, set)), (Err(LATE), one(3, 1)));

    close(&mut user.p, set);
    c.check("a set that is closed gives up the interrupt")
        .equals(user.wait(1, 0), Err(LATE));
    user.park(1);
    disk.read();
    c.check("for which a thread can wait again")
        .equals(user.woken(), Ok(2));
}

pub(super) fn stopped(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let (mut user, set, number) = watching(&root, disk);
    let device = once(entry(user.device, 9, SETTLED));
    let of_device = add(&mut user.p, set, paused(device));
    let (mut other, _) = root.program();
    let copy = share(&user.p, (user.device, RIGHTS), &other);
    let mut waiter = Waiter::new(&mut user.p, 1);
    disk.read_until(user.source, 1);
    assert_eq!(events(&mut user.p, set), one(1, 1));
    assert_eq!(user.wait(1, 0), Err(LATE), "it acknowledges");

    waiter.park(set, 4);
    let held = Hooked::on(&HOLD);
    stop(&mut other, copy).expect("device_stop");
    c.check("a stop by another process is an event of the interrupt, without a count")
        .equals(
            (found(waiter.finish(&user.p)), disk.place.state()),
            (one(1, 0), DeviceState::Stopping),
        );
    c.check("each wait has it, and an acknowledgment says why")
        .equals(
            (
                events(&mut user.p, set),
                user.wait(1, 0),
                events(&mut user.p, set),
            ),
            (one(1, 0), Err(GONE), one(1, 0)),
        );

    change(&mut user.p, (set, of_device), device).expect("change");
    let again = entry(user.interrupt, 1, READABLE);
    change(&mut user.p, (set, number), paused(again)).expect("change");
    waiter.park(set, 4);
    send(user.source);
    c.check("a thread that waits after the stop does not look at the source")
        .equals((waiter.rests(), sources(&waiter)), (true, SourceSet::EMPTY));
    drop(held);
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");
    c.check("the end of the reset is an event of the device")
        .equals(
            (
                found(waiter.finish(&user.p)),
                wait(&mut user.p, user.device, 0),
            ),
            (has_settled(9), Ok(DeviceState::Ended)),
        );

    remove(&mut user.p, (set, number)).expect("remove");
    let again = entry(user.interrupt, 4, READABLE);
    let late = add(&mut user.p, set, again);
    c.check("an interrupt that is added after the end has its event at once")
        .equals(events(&mut user.p, set), one(4, 0));
    change(&mut user.p, (set, late), paused(again)).expect("change");
    waiter.park(set, 4);
    let watched = sources(&waiter);
    change(&mut user.p, (set, late), again).expect("change");
    c.check("and it does not bring its source, which can have a new owner")
        .equals(
            (watched, found(waiter.finish(&user.p))),
            (SourceSet::EMPTY, one(4, 0)),
        );
    remove(&mut user.p, (set, late)).expect("remove");
}

/// Every free vector but one, which is therefore the next that the kernel gives out.
struct Others(Vec<MessageInterrupt>);

impl Others {
    fn than(source: InterruptSource) -> Self {
        let mut vectors: Vec<_> = core::iter::from_fn(|| arch::message_interrupt().ok()).collect();
        let at = vectors.iter().position(|vector| vector.source() == source);
        vectors.swap_remove(at.expect("it is free")).undo();
        Self(vectors)
    }
}

impl Drop for Others {
    fn drop(&mut self) {
        for vector in self.0.drain(..) {
            vector.undo();
        }
    }
}

/// The first driver has stopped its device, and still has the interrupt and the entry.
pub(super) fn next_owner(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let (mut old, old_set, number) = watching(&root, disk);
    let mut old_waiter = Waiter::new(&mut old.p, 1);
    old_waiter.park(old_set, 4);
    stop(&mut old.p, old.device).expect("device_stop");
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");
    assert_eq!(found(old_waiter.finish(&old.p)), one(1, 0));
    send(old.source);

    let others = Others::than(old.source);
    let (mut next, set, _) = watching(&root, disk);
    assert_eq!(next.source, old.source, "the source goes on");
    drop(others);
    c.check("the next owner of a source has no event of the one before")
        .equals(
            (only(next.source).has_signal(), events(&mut next.p, set)),
            (false, Err(LATE)),
        );

    let mut waiter = Waiter::new(&mut next.p, 1);
    waiter.park(set, 4);
    disk.read_until(next.source, 1);
    c.check("its message is an event of its own set")
        .equals(found(waiter.finish(&next.p)), one(1, 1));
    c.check("and the entry of the old driver does not show the new count")
        .equals(events(&mut old.p, old_set), one(1, 0));

    let entry = entry(old.interrupt, 1, READABLE);
    change(&mut old.p, (old_set, number), paused(entry)).expect("change");
    old_waiter.park(old_set, 4);
    let seen = sources(&old_waiter);
    remove(&mut old.p, (old_set, number)).expect("remove");
    old.p.close(old.interrupt).expect("close");
    assert_eq!(next.wait(1, 0), Err(LATE), "it acknowledges");
    waiter.park(set, 4);
    disk.read_until(next.source, 2);
    c.check("a thread of the old driver looks at no source, and its handles take none away")
        .equals(
            (seen, old_waiter.rests(), found(waiter.finish(&next.p))),
            (SourceSet::EMPTY, true, one(1, 2)),
        );
}

/// One driver has the device twice, and both interrupts are in one set.
pub(super) fn same_set(c: &mut Checks, disk: &mut Disk) {
    for is_closed in [false, true] {
        let (mut user, set, number) = watching(&Root::new(), disk);
        let source = user.source;
        stop(&mut user.p, user.device).expect("device_stop");
        assert!(disk.place.settles_as(DeviceState::Free), "it ends");

        let others = Others::than(source);
        let device = drive(&mut user.p, user.list, disk.place);
        let interrupt = create(&mut user.p, device).expect("interrupt_create");
        drop(others);
        disk.set_up();
        assert_eq!(disk.source().0, source, "the source comes back");
        add(&mut user.p, set, entry(interrupt, 2, READABLE));
        if is_closed {
            close(&mut user.p, user.interrupt);
        } else {
            remove(&mut user.p, (set, number)).expect("remove");
        }

        let mut waiter = Waiter::new(&mut user.p, 1);
        waiter.park(set, 4);
        let seen = sources(&waiter);
        disk.read_until(source, 1);
        c.check("an old entry that goes leaves the source to the new one in the same set")
            .equals(
                (seen, found(waiter.finish(&user.p))),
                (only(source), one(2, 1)),
            );
        drop(user);
        assert!(disk.place.settles_as(DeviceState::Free), "it ends");
    }
}

pub(super) fn beside(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let (mut other, _) = root.program();

    // Nobody else wakes the driver, because the close is one of another process.
    let (mut user, set, _) = watching(&root, disk);
    let last = share(&user.p, (user.device, RIGHTS), &other);
    user.p.close(user.device).expect("close");
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    other.close(last).expect("close");
    c.check("the last device handle goes in another process, which is an event")
        .equals(
            (found(waiter.finish(&user.p)), registrations()),
            (one(1, 0), 0),
        );
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    let (mut user, set, _) = watching(&root, disk);
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    disk.stop_source(user.source);
    assert_eq!(found(waiter.finish(&user.p)), one(1, LIMIT));
    assert_eq!(user.wait(LIMIT, 0), Err(LATE), "it acknowledges");
    waiter.park(set, 4);
    let id = process::object_id(user.p.process()).expect("its process");
    exit_beside(id, 7);
    c.check("a driver can end while it waits on its set")
        .equals(disk.place.settles_as(DeviceState::Free), true);

    // A message wakes nobody for a paused entry, so only the end of its source does.
    let (mut user, set, number) = watching(&root, disk);
    let watched = paused(entry(user.interrupt, 1, READABLE));
    change(&mut user.p, (set, number), watched).expect("change");
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    let before = sources(&waiter);
    stop(&mut user.p, user.device).expect("device_stop");
    c.check("a stop takes the source of a paused entry away from a thread that waits")
        .equals(
            (before, waiter.rests(), sources(&waiter)),
            (only(user.source), true, SourceSet::EMPTY),
        );
    drop(user);
    assert!(disk.place.settles_as(DeviceState::Free), "it ends");

    // A set can end with the entry in it, while a thread waits there.
    let (mut user, set, _) = watching(&root, disk);
    let mut waiter = Waiter::new(&mut user.p, 1);
    waiter.park(set, 4);
    close(&mut user.p, set);
    let other_set = new_set(&mut user.p, 1);
    let added = try_add(&mut user.p, other_set, entry(user.interrupt, 5, READABLE)).is_ok();
    disk.read_until(user.source, 1);
    c.check("a set that is closed beside a wait gives its interrupt to the next one")
        .equals(
            (
                found(waiter.finish(&user.p)),
                added,
                events(&mut user.p, other_set),
            ),
            (Err(AxiomError::InvalidHandle), true, one(5, 1)),
        );
}
