//! What the five calls refuse, and in which order.
//!
//! A thread that waits on the set meanwhile shows that no refusal has an effect.

use abi::wait_set::{SetEntry, SetEvent};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use handle_table::Access;

use super::{
    ALL_EVENTS, ARRAYS, CLOSED, Checks, READABLE, RECORD, SETTLED, WRITABLE, Waiter, add, change,
    close, entry, links, new_set, once, paused, quick, ready, remove, try_add, wait_args,
};
use crate::ipc;
use crate::objects;
use crate::process;
use crate::process::usermode::CODE_BASE;
use crate::tests::mem_client::{FREE, PAGE};
use crate::tests::msg::{self, READ, WRITE, current, handle, moving, send};
use crate::tests::processes::{Link, hold};
use crate::tests::proxy::{DATA, Proxy, raw};

type Outcome = Result<u64, AxiomError>;

const INVALID: Outcome = Err(AxiomError::InvalidArgument);
const STALE: Outcome = Err(AxiomError::InvalidHandle);
const DENIED: Outcome = Err(AxiomError::AccessDenied);
const WRONG_KIND: Outcome = Err(AxiomError::WrongKind);
const UNSUPPORTED: Outcome = Err(AxiomError::Unsupported);
const NOT_FOUND: Outcome = Err(AxiomError::NotFound);
const FULL: Outcome = Err(AxiomError::OutOfMemory);

/// A program with a set of two entries, and handles of every sort.
struct Bench {
    p: Proxy,
    other: Proxy,
    links: Vec<Link>,
    set: Handle,
    /// The set without `WRITE`, and without `READ`.
    read_only: Handle,
    write_only: Handle,
    /// A closed handle.
    stale: Handle,
    /// An end that needs a message, and one without `READ`.
    end: Handle,
    writer: Handle,
    old: Handle,
    process: Handle,
    blind_process: Handle,
    own: Handle,
    blind_own: Handle,
    console: Handle,
    /// The entry in the set, which has room for one more.
    number: u64,
    waiter: Waiter,
}

fn copy(p: &mut Proxy, source: Handle, rights: Rights) -> Handle {
    let args = [raw(source), rights.bits().into(), 0, 0, 0];
    handle(quick(p, syscall::DUPLICATE, args).expect("duplicate"))
}

impl Bench {
    fn new() -> Self {
        let console = objects::boot_handles().expect("boot handles").console;
        let (mut p, handles) = current(&[(console, READ | WRITE)]);
        let (other, _) = current(&[]);
        let links = links(&p, &other, 2);
        let set = new_set(&mut p, 2);
        let (one, two) = ipc::kernel_pair().expect("an old channel");
        let old = process::delegate_into(p.process(), one, READ | WRITE).expect("delegate");
        for end in [one, two] {
            process::close(end).expect("close");
        }
        let own = handle(quick(&mut p, syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
        let process = hold(&p, &other);
        let thread = process::thread_handle(p.process()).expect("its thread");
        let [blind_process, blind_own] = [
            (ObjectKind::Process, other.process()),
            (ObjectKind::Thread, thread),
        ]
        .map(|(kind, object)| {
            let access = Access::new(kind, Rights::ADMIN);
            process::grant_in(p.process(), access, object).expect("grant")
        });
        process::close(thread).expect("close");
        let stale = copy(&mut p, links[0].near, WRITE);
        close(&mut p, stale);
        let end = links[0].near;
        let number = add(&mut p, set, entry(end, 1, READABLE));
        let mut waiter = Waiter::new(&mut p, 1);
        waiter.park(set, 4);
        Self {
            read_only: copy(&mut p, set, READ),
            write_only: copy(&mut p, set, WRITE),
            writer: copy(&mut p, end, WRITE),
            blind_process,
            blind_own,
            console: handles[0],
            p,
            other,
            links,
            set,
            stale,
            end,
            old,
            process,
            own,
            number,
            waiter,
        }
    }

    fn add(&mut self, entry: SetEntry) -> Outcome {
        try_add(&mut self.p, self.set, entry)
    }

    fn wait(&mut self, set: Handle, (at, count): (u64, u64)) -> Outcome {
        let args = [raw(set), at, count, 0, 0];
        quick(&mut self.p, syscall::WAIT_SET_WAIT, args)
    }

    /// Checks that the thread has noticed nothing, and that the set is as it was.
    fn finish(mut self, c: &mut Checks) {
        let rests = self.waiter.rests();
        let empty = ready(&mut self.p, self.set);
        send(&mut self.other, self.links[0].far, b"x", &[]).expect("a message");
        let event = SetEvent {
            key: 1,
            entry: self.number,
            conditions: READABLE.bits(),
            ..SetEvent::default()
        };
        c.check("no refusal reaches a thread that waits, or changes the set")
            .equals(
                (rests, empty, self.waiter.finish(&self.p)),
                (true, Vec::new(), Ok(alloc::vec![event])),
            );
        let more = [(); 2].map(|()| self.add(entry(self.end, 0, READABLE)).is_ok());
        c.check("and it still has room for one entry")
            .equals(more, [true, false]);
    }
}

/// Every value that the table of the ADR refuses, each alone.
pub(super) fn calls(c: &mut Checks) {
    let mut b = Bench::new();
    creates(c, &mut b);
    adds(c, &mut b);
    changes(c, &mut b);
    waits(c, &mut b);
    transfers(c, &mut b);
    b.finish(c);
}

fn creates(c: &mut Checks, b: &mut Bench) {
    let refused = [
        (0, 0),
        (1025, 0),
        (1 << 16 | 1, 0),
        (1 << 32 | 1, 0),
        (1, 1),
        (1, 1 << 32),
    ]
    .map(|(capacity, flags)| {
        quick(
            &mut b.p,
            syscall::WAIT_SET_CREATE,
            [capacity, flags, 0, 0, 0],
        )
    });
    c.check("a set has from 1 to 1,024 entries, and no flags")
        .equals(refused, [INVALID; 6]);
}

/// Records with a value that no entry for an object has.
fn wrong_records(good: SetEntry) -> [SetEntry; 10] {
    [
        SetEntry {
            conditions: 16,
            ..good
        },
        SetEntry {
            conditions: 32,
            ..good
        },
        SetEntry {
            conditions: 1 << 31 | 1,
            ..good
        },
        SetEntry { flags: 2, ..good },
        SetEntry {
            flags: 1 << 31 | 1,
            ..good
        },
        SetEntry {
            deadline: 1,
            ..good
        },
        SetEntry {
            deadline: u64::MAX,
            ..good
        },
        SetEntry { period: 1, ..good },
        SetEntry {
            reserved: 1,
            ..good
        },
        // A paused entry is no exception.
        SetEntry {
            conditions: 0,
            period: 1,
            ..good
        },
    ]
}

fn adds(c: &mut Checks, b: &mut Bench) {
    let good = entry(b.end, 0, READABLE);
    b.p.write(RECORD, &good.encode());
    let sets = [b.stale, b.console, b.read_only]
        .map(|set| quick(&mut b.p, syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0]));
    c.check("an add needs a set and WRITE")
        .equals(sets, [STALE, WRONG_KIND, DENIED]);
    let set = raw(b.set);
    let pointers = [0, FREE, FREE - 8, u64::MAX - 7]
        .map(|at| quick(&mut b.p, syscall::WAIT_SET_ADD, [set, at, 0, 0, 0]));
    c.check("and a record in its memory")
        .equals(pointers, [INVALID; 4]);
    c.check("no entry for an object has an unknown value, or one of a timer")
        .equals(
            wrong_records(good).map(|record| b.add(record)),
            [INVALID; 10],
        );

    let handles = [
        entry(b.stale, 0, READABLE),
        SetEntry { handle: 0, ..good },
        SetEntry {
            handle: 1 << 32 | good.handle,
            ..good
        },
    ];
    c.check("the object needs a live handle")
        .equals(handles.map(|record| b.add(record)), [STALE; 3]);
    let kinds = [b.console, b.set].map(|handle| b.add(entry(handle, 0, READABLE)));
    c.check("a console and a set have no conditions")
        .equals(kinds, [WRONG_KIND; 2]);
    let kinds = [b.console, b.set].map(|handle| b.add(paused(entry(handle, 0, READABLE))));
    c.check("so not even a paused entry can name one")
        .equals(kinds, [WRONG_KIND; 2]);
    let conditions = [
        (b.end, SETTLED),
        (b.end, READABLE | SETTLED),
        (b.old, CLOSED),
        (b.process, READABLE),
        (b.process, SETTLED | WRITABLE),
    ];
    c.check("an object has only its own conditions").equals(
        conditions.map(|(handle, conditions)| b.add(entry(handle, 0, conditions))),
        [UNSUPPORTED; 5],
    );
    let rights = [(b.writer, READABLE), (b.blind_process, SETTLED)];
    c.check("a condition needs its right").equals(
        rights.map(|(handle, conditions)| b.add(entry(handle, 0, conditions))),
        [DENIED; 2],
    );
    let resting = b.add(paused(entry(b.writer, 0, READABLE)));
    let removed = resting.and_then(|number| remove(&mut b.p, (b.set, number)));
    c.check("and a paused entry needs none")
        .equals(removed, Ok(0));
    let own = b.own;
    let itself = entry(own, 0, SETTLED);
    let refused = [itself, once(itself), paused(itself)].map(|record| b.add(record));
    c.check("no thread watches itself")
        .equals(refused, [INVALID; 3]);
}

fn changes(c: &mut Checks, b: &mut Bench) {
    let good = entry(b.end, 1, READABLE);
    let number = b.number;
    let sets = [b.stale, b.console, b.read_only].map(|set| {
        [
            change(&mut b.p, (set, number), good),
            remove(&mut b.p, (set, number)),
        ]
    });
    c.check("a change and a remove need a set and WRITE")
        .equals(sets, [[STALE; 2], [WRONG_KIND; 2], [DENIED; 2]]);
    let foreign = new_set(&mut b.p, 4);
    let mut elsewhere = 0;
    for _ in 0..3 {
        elsewhere = add(&mut b.p, foreign, entry(b.process, 0, SETTLED));
    }
    let set = b.set;
    let unknown = [0, number + 1, number + 1024, elsewhere, u64::MAX].map(|number| {
        [
            change(&mut b.p, (set, number), good),
            remove(&mut b.p, (set, number)),
        ]
    });
    c.check("and the number of an entry in it")
        .equals(unknown, [[NOT_FOUND; 2]; 5]);
    close(&mut b.p, foreign);
    let records = wrong_records(good).map(|record| change(&mut b.p, (set, number), record));
    c.check("a change has the values of an add")
        .equals(records, [INVALID; 10]);
    let others = [b.writer, b.links[1].near, b.stale, b.console]
        .map(|handle| change(&mut b.p, (set, number), entry(handle, 0, WRITABLE)));
    c.check("and names the handle of the add")
        .equals(others, [INVALID; 4]);
    c.check("the conditions of a change are checked").equals(
        change(&mut b.p, (set, number), entry(b.end, 0, SETTLED)),
        UNSUPPORTED,
    );
}

fn waits(c: &mut Checks, b: &mut Bench) {
    let sets = [b.stale, b.console, b.write_only].map(|set| b.wait(set, (ARRAYS, 1)));
    c.check("a wait needs a set and READ")
        .equals(sets, [STALE, WRONG_KIND, DENIED]);
    let set = b.set;
    let counts = [0, 65, 1 << 32 | 1, u64::MAX].map(|count| b.wait(set, (ARRAYS, count)));
    c.check("and room for 1 to 64 events")
        .equals(counts, [INVALID; 4]);
    let arrays = [0, FREE, DATA - 1 - 8 * PAGE, u64::MAX - 31].map(|at| b.wait(set, (at, 1)));
    c.check("in its own memory").equals(arrays, [INVALID; 4]);
    c.check("which it can write")
        .equals(b.wait(set, (CODE_BASE, 1)), INVALID);
    let single = msg::wait_args(set, READABLE, 0);
    c.check("a wait for one object does not take a set")
        .equals(quick(&mut b.p, syscall::OBJECT_WAIT, single), WRONG_KIND);
    let whole = b.wait(set, (ARRAYS, ALL_EVENTS as u64));
    c.check("without an event, it ends at its deadline")
        .equals(whole, Err(AxiomError::TimedOut));
}

/// No message and no program gets a set.
fn transfers(c: &mut Checks, b: &mut Bench) {
    let rights = b.p.call(syscall::HANDLE_INFO, [raw(b.set), DATA, 0, 0, 0]);
    let mut info = [0; 8];
    b.p.read(DATA, &mut info);
    let expected = [ObjectKind::WaitSet as u32, 0b1011].map(u32::to_le_bytes);
    c.check("the handle to a set has READ, WRITE, and DUPLICATE")
        .equals((rights, &info[..]), (Ok(0), expected.as_flattened()));
    let moved = send(&mut b.p, b.links[1].near, b"", &[moving(b.set, READ)]);
    c.check("no message carries one").equals(moved, DENIED);
}

/// Two reasons at once. The first one of the table counts.
pub(super) fn pairs(c: &mut Checks) {
    let mut b = Bench::new();
    let good = entry(b.end, 0, READABLE);
    let (set, number) = (b.set, b.number);
    let sets = [b.stale, b.console, b.read_only]
        .map(|set| quick(&mut b.p, syscall::WAIT_SET_ADD, [raw(set), FREE, 0, 0, 0]));
    c.check("the set comes before the record")
        .equals(sets, [STALE, WRONG_KIND, DENIED]);
    let flags = |entry| SetEntry { flags: 2, ..entry };
    c.check("the values of the record come before its handle, and before the entry")
        .equals(
            [
                b.add(flags(entry(b.stale, 0, READABLE))),
                b.add(flags(entry(b.console, 0, READABLE))),
                change(&mut b.p, (set, 0), flags(good)),
            ],
            [INVALID; 3],
        );
    c.check("a missing entry comes before another handle")
        .equals(
            change(&mut b.p, (set, 0), entry(b.console, 0, READABLE)),
            NOT_FOUND,
        );
    c.check("another handle comes before what is wrong with it")
        .equals(
            change(&mut b.p, (set, number), entry(b.stale, 0, SETTLED)),
            INVALID,
        );
    c.check("the kind comes before the conditions, and these before the right")
        .equals(
            [
                b.add(entry(b.console, 0, CLOSED)),
                b.add(entry(b.writer, 0, READABLE | SETTLED)),
                b.add(entry(b.blind_process, 0, WRITABLE)),
            ],
            [WRONG_KIND, UNSUPPORTED, UNSUPPORTED],
        );
    c.check("the right comes before the thread itself")
        .equals(b.add(entry(b.blind_own, 0, SETTLED)), DENIED);

    let last = add(&mut b.p, set, entry(b.end, 0, READABLE));
    c.check("everything else comes before a full set").equals(
        [
            b.add(flags(good)),
            b.add(entry(b.stale, 0, READABLE)),
            b.add(entry(b.console, 0, READABLE)),
            b.add(entry(b.end, 0, SETTLED)),
            b.add(entry(b.writer, 0, READABLE)),
            b.add(entry(b.own, 0, SETTLED)),
            b.add(good),
        ],
        [
            INVALID,
            STALE,
            WRONG_KIND,
            UNSUPPORTED,
            DENIED,
            INVALID,
            FULL,
        ],
    );
    remove(&mut b.p, (set, last)).expect("remove");

    c.check("the set comes before the count").equals(
        [b.stale, b.console, b.write_only].map(|set| b.wait(set, (FREE, 0))),
        [STALE, WRONG_KIND, DENIED],
    );
    c.check("the array comes before the deadline")
        .equals(b.wait(set, (FREE, 1)), INVALID);
    b.finish(c);
}

/// A program for ABI version 1.0 finds none of the calls.
pub(super) fn versions(c: &mut Checks) {
    let (mut old, _) = Proxy::new(&[]);
    let numbers = syscall::WAIT_SET_CREATE..=syscall::WAIT_SET_WAIT;
    let refused: Vec<_> = numbers
        .map(|number| quick(&mut old, number, [1, 0, 0, 0, 0]))
        .collect();
    c.check("a program for version 1.0 reaches none of the calls")
        .equals(refused, alloc::vec![INVALID; 5]);
    let (mut new, _) = current(&[]);
    let set = new_set(&mut new, 1);
    let late = quick(&mut new, syscall::WAIT_SET_WAIT, wait_args(set, (0, 1), 0));
    c.check("one for this version reaches them")
        .equals(late, Err(AxiomError::TimedOut));
}
