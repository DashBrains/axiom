//! What the calls refuse about timers, and in which order.

use abi::conditions::Conditions;
use abi::wait_set::{ONCE, SetEntry, TIMER};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

use super::{NEVER, due, once_in, pass, timer};
use crate::tests::checks::Checks;
use crate::tests::msg::{READ, WRITE, current, handle, query, wait_args};
use crate::tests::processes::Link;
use crate::tests::proxy::{Proxy, raw};
use crate::tests::set_client::{
    Waiter, add, change, close, entry, links, new_set, paused, quick, remove, try_add,
};

type Outcome = Result<u64, AxiomError>;

const INVALID: Outcome = Err(AxiomError::InvalidArgument);
const NOT_FOUND: Outcome = Err(AxiomError::NotFound);
const FULL: Outcome = Err(AxiomError::OutOfMemory);
const DENIED: Outcome = Err(AxiomError::AccessDenied);
const READABLE: Conditions = Conditions::READABLE;

/// A program with a timer and a channel in a full set, for both of which a thread
/// waits.
struct Bench {
    p: Proxy,
    _other: Proxy,
    links: Vec<Link>,
    set: Handle,
    timer: u64,
    channel: u64,
    waiter: Waiter,
}

impl Bench {
    fn new() -> Self {
        let (mut p, _) = current(&[]);
        let (other, _) = current(&[]);
        let links = links(&p, &other, 1);
        let set = new_set(&mut p, 2);
        let timer = add(&mut p, set, once_in(1, 5));
        let channel = add(&mut p, set, entry(links[0].near, 2, READABLE));
        let mut waiter = Waiter::new(&mut p, 1);
        waiter.park(set, 4);
        Self {
            p,
            _other: other,
            links,
            set,
            timer,
            channel,
            waiter,
        }
    }

    fn change(&mut self, number: u64, entry: SetEntry) -> Outcome {
        change(&mut self.p, (self.set, number), entry)
    }

    /// Checks that no refusal had an effect.
    fn finish(mut self, c: &mut Checks) {
        let rests = self.waiter.rests();
        pass(5);
        c.check("no refusal changes the timer or reaches a thread that waits")
            .equals(
                (rests, self.waiter.finish(&self.p)),
                (true, Ok(alloc::vec![due(1, self.timer, 1)])),
            );
    }
}

/// Records with a value that no timer has.
fn wrong_records(good: SetEntry, near: Handle) -> [SetEntry; 8] {
    [
        SetEntry {
            handle: raw(near),
            ..good
        },
        SetEntry { handle: 1, ..good },
        SetEntry {
            flags: ONCE,
            ..good
        },
        SetEntry { flags: 2, ..good },
        SetEntry {
            conditions: TIMER | READABLE.bits(),
            ..good
        },
        SetEntry {
            conditions: TIMER << 1,
            ..good
        },
        SetEntry {
            conditions: 0,
            ..good
        },
        SetEntry {
            reserved: 1,
            ..good
        },
    ]
}

pub(super) fn calls(c: &mut Checks) {
    let mut b = Bench::new();
    let near = b.links[0].near;
    let spare = new_set(&mut b.p, 2);
    let wrong = wrong_records(once_in(1, 2), near);
    c.check("no timer has a handle, a flag, or another condition")
        .equals(
            wrong.map(|record| try_add(&mut b.p, spare, record)),
            [INVALID; 8],
        );
    let number = b.timer;
    c.check("a change has the values of an add")
        .equals(wrong.map(|record| b.change(number, record)), [INVALID; 8]);

    let channel = b.channel;
    let object = entry(near, 1, READABLE);
    c.check("a change makes no object of a timer").equals(
        [object, paused(object), entry(b.set, 1, READABLE)].map(|record| b.change(number, record)),
        [INVALID; 3],
    );
    c.check("and no timer of an object").equals(
        [once_in(2, 1), timer(2, NEVER, 0)].map(|record| b.change(channel, record)),
        [INVALID; 2],
    );
    let alone = Conditions::from_bits(TIMER);
    let [object, _, deadline, ..] = wait_args(near, READABLE, 0);
    let waits = [TIMER, TIMER | READABLE.bits()].map(|bits| {
        let args = [object, bits.into(), deadline, 0, 0];
        quick(&mut b.p, syscall::OBJECT_WAIT, args)
    });
    c.check("object_wait knows no timer")
        .equals((alone, waits), (None, [INVALID; 2]));

    let copy = [raw(spare), READ.bits().into(), 0, 0, 0];
    let copy = quick(&mut b.p, syscall::DUPLICATE, copy).expect("duplicate");
    let read_only = handle(copy);
    c.check("a timer needs WRITE on the set")
        .equals(try_add(&mut b.p, read_only, once_in(1, 1)), DENIED);
    close(&mut b.p, read_only);

    // Every value of a time is one.
    let numbers = [(0, 0), (0, 1), (NEVER, NEVER)]
        .map(|(deadline, period)| try_add(&mut b.p, spare, timer(1, deadline, period)));
    c.check("a timer takes a slot of the set")
        .equals(numbers.map(|number| number.is_ok()), [true, true, false]);
    remove(&mut b.p, (spare, numbers[0].expect("an entry"))).expect("remove");
    let gone = [
        remove(&mut b.p, (spare, numbers[0].expect("an entry"))),
        change(
            &mut b.p,
            (spare, numbers[0].expect("an entry")),
            once_in(1, 1),
        ),
    ];
    c.check("a removed one is not found")
        .equals(gone, [NOT_FOUND; 2]);
    let object = add(&mut b.p, spare, entry(near, 3, Conditions::WRITABLE));
    c.check("and its slot is free for an object")
        .equals(object > 0, true);
    b.finish(c);
}

/// Two reasons at once. The first one of the table counts.
pub(super) fn pairs(c: &mut Checks) {
    let mut b = Bench::new();
    let near = b.links[0].near;
    let (set, number, channel) = (b.set, b.timer, b.channel);
    let copy = [raw(near), WRITE.bits().into(), 0, 0, 0];
    let stale = handle(quick(&mut b.p, syscall::DUPLICATE, copy).expect("duplicate"));
    close(&mut b.p, stale);
    assert_eq!(
        query(&mut b.p, stale).err(),
        Some(AxiomError::InvalidHandle)
    );

    let good = once_in(1, 2);
    let wrong = SetEntry {
        flags: ONCE,
        ..good
    };
    c.check("the values of a timer come before a missing entry, and before a full set")
        .equals(
            [b.change(0, wrong), try_add(&mut b.p, set, wrong)],
            [INVALID; 2],
        );
    c.check("a full set has no room for a timer")
        .equals(try_add(&mut b.p, set, good), FULL);
    c.check("a missing entry comes before its form").equals(
        [
            b.change(number + 1024, entry(near, 1, READABLE)),
            b.change(channel + 1024, good),
        ],
        [NOT_FOUND; 2],
    );
    c.check("the form comes before what is wrong with the handle")
        .equals(
            [entry(stale, 1, READABLE), entry(set, 1, READABLE)]
                .map(|record| b.change(number, record)),
            [INVALID; 2],
        );
    b.finish(c);
}
