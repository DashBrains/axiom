//! What `udev-set` checks about failures: an entry for an interrupt beside
//! `interrupt_wait`, and each row for a device or an interrupt in a set.

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::device::RIGHTS;
use abi::wait_set::{OBJECT_ENTRIES, SetEntry};
use abi::{AxiomError, Handle, Rights, syscall};

use super::interrupts::{Disk, LIMIT, Use};
use super::sets::{LATE, READABLE, SETTLED, events, one, watching};
use super::{Root, device_rights_without, share};
use crate::tests::checks::Checks;
use crate::tests::proxy::{Proxy, raw};
use crate::tests::set_client::{
    RECORD, add, change, entry, new_set, paused, quick, remove, try_add,
};

const BUSY: AxiomError = AxiomError::Busy;
const FULL: AxiomError = AxiomError::OutOfMemory;
const DENIED: AxiomError = AxiomError::AccessDenied;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;

/// Adds an entry that has to be refused, or removes it again.
fn attempt(p: &mut Proxy, set: Handle, entry: SetEntry) -> Result<(), AxiomError> {
    let number = try_add(p, set, entry)?;
    remove(p, (set, number)).map(|_| ())
}

pub(super) fn exclusion(c: &mut Checks, disk: &mut Disk) {
    let mut user = Use::begin(&Root::new(), disk);
    let watched = entry(user.interrupt, 1, READABLE);
    let sets = [1, 2].map(|capacity| new_set(&mut user.p, capacity));
    let [set, other] = sets;

    let mut sibling = user.p.sibling();
    user.park(0);
    let refused = [watched, paused(watched)].map(|entry| {
        user.p.write(RECORD, &entry.encode());
        sibling.call(syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0])
    });
    c.check("an interrupt for which a thread waits gets no entry, also none that is paused")
        .equals(refused, [Err(BUSY); 2]);
    disk.read();
    c.check("which leaves the wait alone")
        .equals(user.woken(), Ok(1));

    let number = add(&mut user.p, set, watched);
    c.check("after the wait it gets one")
        .equals(events(&mut user.p, set), one(1, 1));
    let second =
        sets.map(|set| [watched, paused(watched)].map(|entry| attempt(&mut user.p, set, entry)));
    c.check("and no second one, in this set, which is full, and in another one")
        .equals(second, [[Err(BUSY); 2]; 2]);

    // The first message is not acknowledged, so this one stops the source.
    disk.read_until(user.source, LIMIT);
    let results = [1, FOREVER - 1, FOREVER].map(|deadline| user.wait(LIMIT, deadline));
    c.check("a wait with a deadline beside the entry is refused, and acknowledges nothing")
        .equals(
            (results, disk.source().1, events(&mut user.p, set)),
            ([Err(BUSY); 3], [true; 2], one(1, LIMIT)),
        );
    c.check("a count that is too high comes before the entry")
        .equals(
            user.wait(LIMIT + 1, FOREVER),
            Err(AxiomError::InvalidArgument),
        );
    c.check("the deadline 0 works").equals(
        (user.wait(LIMIT, 0), disk.source().1),
        (Err(LATE), [false; 2]),
    );
    change(&mut user.p, (set, number), paused(watched)).expect("change");
    c.check("a paused entry excludes the wait as well")
        .equals(user.wait(LIMIT, FOREVER), Err(BUSY));

    remove(&mut user.p, (set, number)).expect("remove");
    user.park(LIMIT);
    disk.read();
    c.check("without the entry a thread can wait again")
        .equals(user.woken(), Ok(LIMIT + 1));
    c.check("and then the other set can have it")
        .equals(attempt(&mut user.p, other, watched), Ok(()));
}

fn object_wait(p: &mut Proxy, handle: Handle, conditions: Conditions) -> Result<u64, AxiomError> {
    let args = [raw(handle), conditions.bits().into(), 0, 0, 0];
    quick(p, syscall::OBJECT_WAIT, args)
}

pub(super) fn refusals(c: &mut Checks, disk: &mut Disk) {
    let root = Root::new();
    let (mut user, set, number) = watching(&root, disk);
    let (device, interrupt) = (user.device, user.interrupt);
    let p = &mut user.p;
    let small = new_set(p, 1);

    let others = [
        Conditions::WRITABLE,
        Conditions::CLOSED,
        SETTLED,
        READABLE | SETTLED,
    ];
    c.check("an interrupt has no other condition than readable")
        .equals(
            others.map(|conditions| attempt(p, small, entry(interrupt, 1, conditions))),
            [Err(UNSUPPORTED); 4],
        );
    c.check("which a change refuses too, and the entry stays")
        .equals(
            (
                others.map(|conditions| change(p, (set, number), entry(interrupt, 1, conditions))),
                events(p, set),
            ),
            ([Err(UNSUPPORTED); 4], Err(LATE)),
        );
    let others = [
        READABLE,
        Conditions::WRITABLE,
        Conditions::CLOSED,
        READABLE | SETTLED,
    ];
    c.check("a device has no other condition than settled")
        .equals(
            others.map(|conditions| attempt(p, small, entry(device, 1, conditions))),
            [Err(UNSUPPORTED); 4],
        );
    c.check("an interrupt is only for sets, and a device also for object_wait")
        .equals(
            (
                [READABLE, SETTLED].map(|conditions| object_wait(p, interrupt, conditions)),
                object_wait(p, device, SETTLED),
            ),
            ([Err(AxiomError::WrongKind); 2], Ok(SETTLED.bits().into())),
        );
    c.check("the devices root is in no set").equals(
        attempt(p, small, entry(user.list, 1, READABLE)),
        Err(AxiomError::WrongKind),
    );

    let (mut other, _) = root.program();
    let without = device_rights_without(Rights::READ);
    let blind = share(p, (device, without), &other);
    let seeing = share(p, (device, RIGHTS), &other);
    let theirs = new_set(&mut other, 8);
    c.check("a device needs READ, which a paused entry does not, after the conditions")
        .equals(
            [
                attempt(&mut other, theirs, entry(blind, 1, SETTLED)),
                attempt(&mut other, theirs, entry(blind, 1, READABLE)),
                attempt(&mut other, theirs, paused(entry(blind, 1, SETTLED))),
                attempt(&mut other, theirs, entry(seeing, 1, SETTLED)),
            ],
            [Err(DENIED), Err(UNSUPPORTED), Ok(()), Ok(())],
        );
    let more = [(); OBJECT_ENTRIES + 1]
        .map(|()| try_add(&mut other, theirs, entry(seeing, 1, SETTLED)).map(|_| ()));
    c.check("a process has 4 entries for a device")
        .equals(more, [Ok(()), Ok(()), Ok(()), Ok(()), Err(FULL)]);

    add(p, small, entry(device, 1, SETTLED));
    c.check("a full set")
        .equals(attempt(p, small, entry(device, 1, SETTLED)), Err(FULL));
    c.check("a second entry of an interrupt comes before a full set, and a condition before both")
        .equals(
            [
                attempt(p, small, entry(interrupt, 1, READABLE)),
                attempt(p, small, entry(interrupt, 1, SETTLED)),
            ],
            [Err(BUSY), Err(UNSUPPORTED)],
        );
}
