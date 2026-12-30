//! A thread waits on a set, and a condition of an object becomes true (W3).
//!
//! Each condition comes by a call, by a `close`, and by the end of a process, with new
//! channels and with old ones. Some of these do not exist. An old channel has no loss
//! of its reader. A `close` settles no process or thread that somebody watches,
//! because the watcher has a handle to it.

use abi::channel::QUEUE_MESSAGES;
use abi::conditions::Conditions;
use abi::{Handle, ObjectKind, Rights, syscall, user};
use alloc::format;
use handle_table::Access;

use super::{
    CLOSED, Checks, READABLE, SETTLED, WRITABLE, Waiter, add, close, entry, found, new_set, ready,
};
use crate::ipc;
use crate::process;
use crate::tests::hooks::settles;
use crate::tests::msg::{READ, WRITE, current, moving, pair, receive, send};
use crate::tests::processes::link;
use crate::tests::proxy::Proxy;

const RW: Rights = Rights::READ.union(Rights::WRITE);
const KEY: u64 = 7;

/// Which calls made a channel.
#[derive(Clone, Copy, PartialEq)]
enum Age {
    New,
    Old,
}

/// The two programs of a channel, and the end of each.
struct Pair {
    watcher: Proxy,
    near: Handle,
    other: Proxy,
    far: Handle,
    age: Age,
}

impl Pair {
    fn new(age: Age) -> Self {
        let (watcher, _) = current(&[]);
        let (other, _) = current(&[]);
        let (near, far) = if age == Age::New {
            let link = link(watcher.process(), other.process());
            (link.near, link.far)
        } else {
            let (one, two) = ipc::kernel_pair().expect("an old channel");
            let near = process::delegate_into(watcher.process(), one, RW).expect("delegate");
            let far = process::delegate_into(other.process(), two, RW).expect("delegate");
            for end in [one, two] {
                process::close(end).expect("close");
            }
            (near, far)
        };
        Self {
            watcher,
            near,
            other,
            far,
            age,
        }
    }

    fn send(age: Age, (p, end): (&mut Proxy, Handle)) {
        if age == Age::New {
            send(p, end, b"x", &[]).expect("send");
        } else {
            p.send(end, b"x", &[]).expect("send");
        }
    }

    /// Leaves no room for what the watcher sends.
    fn fill(&mut self) {
        for _ in 0..QUEUE_MESSAGES {
            Self::send(self.age, (&mut self.watcher, self.near));
        }
    }
}

/// How a condition comes true: its name, whether the queue is full before, and what
/// the other program does.
type Cause = (&'static str, bool, fn(&mut Pair));

fn exit(p: &mut Pair) {
    p.other.post(syscall::EXIT, [0; 5]);
}

fn close_end(p: &mut Pair) {
    close(&mut p.other, p.far);
}

/// The reader goes, and a writer stays.
fn close_reader(p: &mut Pair) {
    p.other.duplicate(p.far, WRITE).expect("a writer");
    close(&mut p.other, p.far);
}

/// The same in a call: the end is moved without `READ`.
fn move_writer(p: &mut Pair) {
    let (carrier, _inbox) = pair(&mut p.other, 1, 1);
    send(&mut p.other, carrier, b"x", &[moving(p.far, WRITE)]).expect("move");
}

/// The last writer goes, and the reader stays.
fn move_reader(p: &mut Pair) {
    let (carrier, _inbox) = pair(&mut p.other, 1, 1);
    send(&mut p.other, carrier, b"x", &[moving(p.far, READ)]).expect("move");
}

const READABLE_NEW: [Cause; 4] = [
    ("by a send", false, |p| {
        Pair::send(p.age, (&mut p.other, p.far));
    }),
    ("by a move of the last writer", false, move_reader),
    ("by a close", false, close_end),
    ("by the end of a process", false, exit),
];
const WRITABLE_NEW: [Cause; 4] = [
    ("by a receive", true, |p| {
        receive(&mut p.other, p.far, 1, 0).expect("receive");
    }),
    ("by a move without the reader", true, move_writer),
    ("by a close", true, close_end),
    ("by the end of a process", true, exit),
];
const CLOSED_NEW: [Cause; 4] = [
    ("by a move without the reader", false, move_writer),
    ("by a close of the reader alone", false, close_reader),
    ("by a close", false, close_end),
    ("by the end of a process", false, exit),
];
const READABLE_OLD: [Cause; 3] = [READABLE_NEW[0], READABLE_NEW[2], READABLE_NEW[3]];
const WRITABLE_OLD: [Cause; 3] = [
    ("by a receive", true, |p| {
        p.other.receive(p.far, 1, 0).expect("receive");
    }),
    WRITABLE_NEW[2],
    WRITABLE_NEW[3],
];

pub(super) fn each(c: &mut Checks) {
    for (age, name, condition, causes) in [
        (
            Age::New,
            "a new channel is readable",
            READABLE,
            &READABLE_NEW[..],
        ),
        (
            Age::New,
            "a new channel is writable",
            WRITABLE,
            &WRITABLE_NEW,
        ),
        (Age::New, "a new channel is closed", CLOSED, &CLOSED_NEW),
        (
            Age::Old,
            "an old channel is readable",
            READABLE,
            &READABLE_OLD,
        ),
        (
            Age::Old,
            "an old channel is writable",
            WRITABLE,
            &WRITABLE_OLD,
        ),
    ] {
        for &(how, is_full, cause) in causes {
            let mut pair = Pair::new(age);
            if is_full {
                pair.fill();
            }
            let event = woken((&mut pair, condition), cause);
            c.check(&format!("{name} {how}")).equals(event, true);
        }
    }

    settled(c);
}

/// Parks a thread on a set with an entry for the end, and lets `cause` happen. Whether
/// the wait then returns the one event, which the next wait finds again.
fn woken((pair, condition): (&mut Pair, Conditions), cause: fn(&mut Pair)) -> bool {
    let set = new_set(&mut pair.watcher, 1);
    let near = pair.near;
    add(&mut pair.watcher, set, entry(near, KEY, condition));
    let mut waiter = Waiter::new(&mut pair.watcher, 1);
    waiter.park(set, 4);
    cause(pair);
    is_reported((&mut pair.watcher, set), waiter, condition)
}

fn is_reported((p, set): (&mut Proxy, Handle), mut waiter: Waiter, condition: Conditions) -> bool {
    let expected = [(KEY, condition.bits())];
    settles(|| waiter.thread.is_done())
        && waiter
            .finish(p)
            .is_ok_and(|events| found(&events) == expected)
        && ready(p, set) == expected
}

/// A name, and how a program ends.
type End = (&'static str, fn(&mut Proxy));

/// A process and a thread settle.
fn settled(c: &mut Checks) {
    let ends: [End; 3] = [
        ("by an exit", |target| {
            target.post(syscall::EXIT, [3, 0, 0, 0, 0]);
        }),
        ("by the exit of the last thread", |target| {
            target.post(syscall::THREAD_EXIT, [0; 5]);
        }),
        ("by a fault", |target| {
            target.read_around(0, user::WINDOW_START);
            target.post(syscall::TICKS, [0; 5]);
        }),
    ];
    for (how, end) in ends {
        for kind in [ObjectKind::Process, ObjectKind::Thread] {
            let (mut p, _) = current(&[]);
            let (mut target, _) = current(&[]);
            let access = Access::new(kind, READ);
            let object = if kind == ObjectKind::Process {
                process::grant_in(p.process(), access, target.process())
            } else {
                // No program can give a thread away, so the test does.
                let thread = process::thread_handle(target.process()).expect("its thread");
                let granted = process::grant_in(p.process(), access, thread);
                process::close(thread).expect("close");
                granted
            };
            let set = new_set(&mut p, 1);
            add(&mut p, set, entry(object.expect("grant"), KEY, SETTLED));
            let mut waiter = Waiter::new(&mut p, 1);
            waiter.park(set, 1);
            end(&mut target);
            c.check(&format!("a {kind:?} is settled {how}"))
                .equals(is_reported((&mut p, set), waiter, SETTLED), true);
        }
    }

    // A thread that ends alone, in the program of the one that waits.
    let (mut p, _) = current(&[]);
    let mut target = p.sibling();
    let set = new_set(&mut p, 2);
    add(&mut p, set, entry(target.thread, KEY, SETTLED));
    let mut waiter = Waiter::new(&mut p, 1);
    waiter.park(set, 1);
    target.post(syscall::THREAD_EXIT, [0; 5]);
    c.check("a thread is settled beside the one that waits")
        .equals(is_reported((&mut p, set), waiter, SETTLED), true);
}
