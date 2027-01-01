//! A set that is closed, and processes that end with one, step by step.
//!
//! No hold takes more than 64 entries out of the lists of their objects, no entry is
//! left when the call or the process has ended, and none names an object that is gone.

use abi::process::ExitStatus;
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use object_arena::ObjectId;

use super::{
    CLOSED, Checks, READABLE, Waiter, add, change, close, create, entries, entry, links, new_set,
    once, quick, ready,
};
use crate::memory;
use crate::objects::{reaper, stats, with_objects};
use crate::process;
use crate::scheduler::{self, Block};
use crate::tests::Counts;
use crate::tests::hooks::{
    arm, arm_for, drop_handle, exit_beside, resources, turns_until, waits_in,
};
use crate::tests::msg::{WRITE, copying, current, holds, poll as poll_object, receive, send};
use crate::tests::processes::{Link, hold, id, link};
use crate::tests::proxy::{DATA, Proxy, raw};

/// The entries of the large set, and the objects that they watch.
const ENTRIES: usize = 900;
const OBJECTS: usize = ENTRIES / 4;
/// The entries of a small set, which three steps take apart.
const FEW: usize = 132;
/// The most entries that one hold may take out.
const STEP: usize = 64;
const ROOM: u16 = 1024;
/// A code that no other end has.
const ENDED: u64 = 9;

/// What the hooks have found. They run between two rounds of a call.
static NOTES: [AtomicUsize; 32] = [const { AtomicUsize::new(0) }; 32];
static NOTED: AtomicUsize = AtomicUsize::new(0);

fn note(value: usize) {
    let place = NOTED.fetch_add(1, Ordering::Relaxed);
    NOTES[place].store(value, Ordering::Relaxed);
}

/// The notes since the last call of this.
fn take_notes() -> Vec<usize> {
    let count = NOTED.swap(0, Ordering::Relaxed);
    NOTES[..count]
        .iter()
        .map(|note| note.load(Ordering::Relaxed))
        .collect()
}

/// A program with 900 entries in one set, for 225 ends of channels to another one. A
/// small one has 132 entries for 33 ends.
struct Big {
    p: Proxy,
    owner: ObjectId,
    other: Proxy,
    links: Vec<Link>,
    ends: Vec<ObjectId>,
    set: Handle,
}

impl Big {
    fn new() -> Self {
        Self::with(OBJECTS)
    }

    fn small() -> Self {
        Self::with(FEW / 4)
    }

    fn with(objects: usize) -> Self {
        let (mut p, _) = current(&[]);
        let (other, _) = current(&[]);
        let links = links(&p, &other, objects);
        let set = new_set(&mut p, ROOM);
        let mut big = Self {
            owner: id(&p),
            ends: links.iter().map(|link| link.end).collect(),
            p,
            other,
            links,
            set,
        };
        big.fill(set);
        big
    }

    /// Adds four entries for each end.
    fn fill(&mut self, set: Handle) {
        for (key, link) in (0..).zip(&self.links) {
            for _ in 0..4 {
                add(&mut self.p, set, entry(link.near, key, READABLE));
            }
        }
    }

    fn left(&self) -> usize {
        entries(self.owner, &self.ends)
    }

    fn post_close(&mut self) {
        self.p.post(syscall::CLOSE, [raw(self.set), 0, 0, 0, 0]);
    }
}

/// Notes how many entries are left after each round of the closer's call.
fn note_rounds(slot: usize, owner: ObjectId, ends: Vec<ObjectId>) {
    arm_for(slot, 1, move || {
        note(entries(owner, &ends));
        note_rounds(slot, owner, ends);
    });
}

/// The entries that are left after each step, from `ENTRIES` on.
fn steps_from(first: usize) -> Vec<usize> {
    let mut left = alloc::vec![first];
    while let Some(&last @ 1..) = left.last() {
        left.push(last.saturating_sub(STEP));
    }
    left
}

/// The last handle to a set with 900 entries is closed.
pub(super) fn closing(c: &mut Checks) {
    let mut big = Big::new();
    // Now the program has no room for another entry.
    let spare = new_set(&mut big.p, ROOM);
    let copy = [raw(big.set), WRITE.bits().into(), 0, 0, 0];
    let copy = quick(&mut big.p, syscall::DUPLICATE, copy).expect("duplicate");
    let copy = crate::tests::msg::handle(copy);
    let mut waiter = Waiter::new(&mut big.p, 1);
    waiter.park(big.set, 1);

    close(&mut big.p, copy);
    c.check("a set stays open with one of two handles")
        .equals((big.left(), waiter.rests()), (ENTRIES, true));

    note_rounds(big.p.slot(), big.owner, big.ends.clone());
    big.post_close();
    assert!(turns_until(|| big.p.is_done()), "close returns");
    let closed = big.p.finish();
    arm(usize::MAX, || ());
    let mut left = take_notes();
    // The last rounds are those that find no closed set, and no handle to it.
    left.dedup();
    c.check("its close takes out 64 of 900 entries in each hold, and returns after the last")
        .equals((closed, left), (Ok(0), steps_from(ENTRIES)));
    c.check("a thread that waits on it finds the handle gone")
        .equals(waiter.finish(&big.p), Err(AxiomError::InvalidHandle));

    let set = create(&mut big.p, ROOM).expect("the room of the closed set");
    big.fill(set);
    c.check("the next call makes a set of the same size, with the same objects")
        .equals(
            (big.left(), create(&mut big.p, 1)),
            (ENTRIES, Err(AxiomError::OutOfMemory)),
        );
    send(&mut big.other, big.links[7].far, b"x", &[]).expect("a message");
    c.check("and that one works")
        .equals(ready(&mut big.p, set), alloc::vec![(7, READABLE.bits()); 4]);
    close(&mut big.p, spare);
}

/// While a set is closed, the handle of an entry in it goes too.
pub(super) fn handle_beside(c: &mut Checks) {
    let mut big = Big::new();
    let (owner, end, near) = (big.owner, big.ends[0], raw(big.links[0].near));
    // The first round drops the handle to the set. The third one has taken two steps.
    arm_for(big.p.slot(), 3, move || {
        note(entries(owner, &[end]));
        crate::syscall::close_handle(owner, near).expect("close");
        note(usize::from(process::is_live(end)));
    });
    big.post_close();
    let done = turns_until(|| big.p.is_done()).then(|| big.p.finish());
    c.check("the handle of an entry in a closed set takes it along, and the object goes")
        .equals((done, take_notes()), (Some(Ok(0)), alloc::vec![4, 0]));
    let others = &big.ends[1..];
    c.check("and the close still takes out all the others")
        .equals(entries(owner, others), 0);
    assert_eq!(
        poll_object(&mut big.other, big.links[0].far, CLOSED),
        holds(CLOSED)
    );
}

/// A set is closed while the `close` of another one is between two steps.
pub(super) fn two_closers(c: &mut Checks) {
    let [mut first, mut second] = [(); 2].map(|()| Big::small());
    let (owner, ends) = (second.owner, second.ends.clone());
    // The first round drops the handle, and the second one takes a step.
    arm_for(first.p.slot(), 2, move || {
        assert!(turns_until(|| entries(owner, &ends) == 0), "the other one");
    });
    first.post_close();
    assert!(turns_until(|| first.left() < FEW), "the close begins");

    let begun = first.left();
    second.post_close();
    let closed = [&mut first, &mut second].map(|big| {
        let done = turns_until(|| big.p.is_done()).then(|| big.p.finish());
        (done, big.left())
    });
    c.check("two threads that each close a set take both apart")
        .equals((begun, closed), (FEW - STEP, [(Some(Ok(0)), 0); 2]));
}

/// Two sets are closed behind another one, and nobody but the reaper takes them.
pub(super) fn left_sets(c: &mut Checks) {
    let mut first = Big::small();
    let later = [(); 2].map(|()| Big::small());
    let handles = later.each_ref().map(|big| (big.owner, big.set));
    let left = || later.each_ref().map(Big::left);
    arm_for(first.p.slot(), 1, move || {
        for (owner, set) in handles {
            drop_handle(owner, set);
        }
    });
    first.post_close();
    let done = turns_until(|| first.p.is_done()).then(|| first.p.finish());
    c.check("a close returns after its own set, and does not take the later ones")
        .equals((done, first.left(), left()), (Some(Ok(0)), 0, [FEW; 2]));

    let steps = [(); 6].map(|()| {
        reaper::run_one_step();
        left()
    });
    c.check("the reaper takes both, in the order in which they were closed")
        .equals(
            steps,
            [[68, FEW], [4, FEW], [0, FEW], [0, 68], [0, 4], [0, 0]],
        );
}

/// What a process leaves behind that ends as `end` makes it, directly after its
/// parent's `wait` has returned. The parent keeps its handle.
fn after_wait(end: impl FnOnce(&mut Checks, &mut Big), c: &mut Checks) -> (Counts, usize, usize) {
    let mut big = Big::new();
    let (mut parent, _) = current(&[]);
    let child = hold(&parent, &big.p);
    parent.post(syscall::WAIT, [raw(child), DATA, 0, 0, 0]);
    let is_process = |block| matches!(block, Block::Process { .. });
    assert!(waits_in(parent.slot(), is_process), "wait waits");

    end(c, &mut big);
    assert!(!parent.is_done(), "the process has steps to do");
    assert_eq!(parent.returned(), Ok(0));
    let (counts, heap) = resources();
    let sets = stats().live(abi::ObjectKind::WaitSet);
    let mut record = [0; ExitStatus::SIZE];
    parent.read(DATA, &mut record);
    assert_eq!(ExitStatus::decode(&record), Some(ExitStatus::Exited(ENDED)));
    (counts, heap, sets)
}

fn exit(big: &mut Big) {
    let slot = big.p.slot();
    big.p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    assert!(
        turns_until(|| scheduler::is_reapable(slot)),
        "the reaper can take its thread"
    );
}

/// The entries that are left after each step of the reaper, until none is.
fn left_after_steps(big: &Big) -> Vec<usize> {
    let mut left = alloc::vec![big.left()];
    while left.last() != Some(&0) && left.len() < 100 {
        reaper::run_one_step();
        left.push(big.left());
    }
    left
}

/// A process ends after it has closed its set, so nothing of the set is left.
fn without_set(_: &mut Checks, big: &mut Big) {
    close(&mut big.p, big.set);
    exit(big);
}

/// The thread that closes the set is ended after five steps.
pub(super) fn ended_closer(c: &mut Checks) {
    const DONE: usize = 5;

    let empty = after_wait(without_set, c);
    let ended = after_wait(
        |c, big| {
            let (owner, slot) = (big.owner, big.p.slot());
            // The first round drops the handle.
            arm_for(slot, 1 + DONE, move || exit_beside(owner, ENDED));
            big.post_close();
            assert!(
                turns_until(|| scheduler::is_reapable(slot)),
                "the reaper can take its thread"
            );

            let mut progress = alloc::vec![big.left()];
            let mut waited_for_set = true;
            let mut steps = 0;
            while progress.last() != Some(&0) && steps < 100 {
                let unsettled = with_objects(|arena, _| !process::is_settled(arena, owner));
                waited_for_set &= unsettled && big.ends.iter().all(|&end| process::is_live(end));
                reaper::run_one_step();
                let left = big.left();
                if progress.last() != Some(&left) {
                    progress.push(left);
                }
                steps += 1;
            }
            c.check("the reaper goes on where an ended thread stopped to close a set")
                .equals(progress, steps_from(ENTRIES - DONE * STEP));
            c.check("before closing its watched handles or settling the process")
                .equals(waited_for_set, true);
        },
        c,
    );
    c.check("after wait, nothing is left of the set")
        .equals(&ended, &empty);

    let waited = after_wait(
        |_, big| {
            big.p.post(
                syscall::WAIT_SET_WAIT,
                super::wait_args(big.set, (0, 1), abi::channel::FOREVER),
            );
            assert!(waits_in(big.p.slot(), super::is_set), "the wait parks");
            exit_beside(big.owner, ENDED);
        },
        c,
    );
    c.check("nor of one whose thread ended in a wait for it")
        .equals(waited, empty);
}

/// A process ends with an open set of 900 entries.
pub(super) fn full_set(c: &mut Checks) {
    let empty = after_wait(without_set, c);
    let ended = after_wait(
        |c, big| {
            let spaces = address_spaces();
            exit(big);
            let left = left_after_steps(big);
            // The thread is taken, then all rights go, and then the entries.
            let mut expected = alloc::vec![ENTRIES; 2];
            expected.extend(steps_from(ENTRIES));
            c.check("two holds end a process, and each later one takes out 64 of its entries")
                .equals(left, expected);
            let (end, far) = (big.ends[0], big.links[0].far);
            c.check("its channel ends stay until then").equals(
                (process::is_live(end), is_closed(&mut big.other, far)),
                (true, true),
            );
            // So the entries of ended processes are among the 128 of W3.
            c.check("and so does its address space")
                .equals(address_spaces(), spaces);
        },
        c,
    );
    c.check("after wait, nothing is left of its set")
        .equals(ended, empty);
}

fn address_spaces() -> usize {
    memory::stats().expect("memory stats").address_spaces
}

/// A process ends with two sets, and with two handles to the first one.
pub(super) fn several_sets(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let (other, _) = current(&[]);
    let links = links(&p, &other, 2);
    let ends = [links[0].end, links[1].end];
    let (owner, slot) = (id(&p), p.slot());
    let first = new_set(&mut p, 1);
    let copy = [raw(first), WRITE.bits().into(), 0, 0, 0];
    quick(&mut p, syscall::DUPLICATE, copy).expect("duplicate");
    let second = new_set(&mut p, 1);
    for (set, link) in [first, second].into_iter().zip(&links) {
        add(&mut p, set, entry(link.near, 0, READABLE));
    }

    p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    assert!(
        turns_until(|| scheduler::is_reapable(slot)),
        "the reaper can take its thread"
    );
    let left = [(); 5].map(|()| {
        reaper::run_one_step();
        ends.map(|end| entries(owner, &[end]))
    });
    // The thread is taken, then all rights go. The second handle finds an empty set.
    c.check("a process that ends empties each of its sets, before a channel end goes")
        .equals(
            (left, ends.map(process::is_live)),
            ([[1, 1], [1, 1], [0, 1], [0, 1], [0, 0]], [true; 2]),
        );
}

/// Whether the reader at the other end is gone. The reaper gets no turn.
fn is_closed(p: &mut Proxy, end: Handle) -> bool {
    let args = crate::tests::msg::wait_args(end, CLOSED, 0);
    quick(p, syscall::OBJECT_WAIT, args) == holds(CLOSED)
}

/// A process with 100 ends ends. One program watches each of them in two sets, and a
/// second program watches the first one of them too.
pub(super) fn watched(c: &mut Checks) {
    const ENDS: u64 = 100;

    let (mut victim, _) = current(&[]);
    let (mut p, _) = current(&[]);
    let (mut second, _) = current(&[]);
    let links = links(&p, &victim, 100);
    let kept: Vec<_> = links.iter().map(|link| link.end).collect();
    let sets = [new_set(&mut p, 256), new_set(&mut p, 256)];
    let mut numbers = Vec::new();
    for (key, link) in (0..).zip(&links) {
        for set in sets {
            let watched = once(entry(link.near, key, CLOSED));
            numbers.push((set, add(&mut p, set, watched)));
        }
    }
    let bridge = link(p.process(), second.process());
    let copy = [copying(links[0].near, WRITE)];
    send(&mut p, bridge.near, b"x", &copy).expect("a copy");
    let (_, copies, _) = receive(&mut second, bridge.far, 1, 1).expect("the copy");
    let copy = crate::tests::msg::handle(copies[0].handle);
    let far_set = new_set(&mut second, 1);
    add(&mut second, far_set, once(entry(copy, 7, CLOSED)));

    let slot = victim.slot();
    victim.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    assert!(
        turns_until(|| scheduler::is_reapable(slot)),
        "the reaper can take its thread"
    );
    reaper::run_one_step();
    reaper::run_one_step();
    let silent = [
        ready(&mut p, sets[0]),
        ready(&mut p, sets[1]),
        ready(&mut second, far_set),
    ];
    c.check("the hold that withdraws the rights puts no entry on a list")
        .equals(silent, [const { Vec::new() }; 3]);
    let last = links[99].near;
    c.check("but whoever looks sees the loss")
        .equals(is_closed(&mut p, last), true);
    let late = new_set(&mut p, 1);
    add(&mut p, late, once(entry(last, 5, CLOSED)));
    c.check("and so does an add")
        .equals(ready(&mut p, late), alloc::vec![(5, CLOSED.bits())]);
    let (set, number) = numbers[1];
    change(&mut p, (set, number), once(entry(links[0].near, 0, CLOSED))).expect("change");
    c.check("and a change")
        .equals(ready(&mut p, set), alloc::vec![(0, CLOSED.bits())]);

    let mut is_one_by_one = true;
    for key in 0..ENDS {
        reaper::run_one_step();
        let event = alloc::vec![(key, CLOSED.bits())];
        is_one_by_one &= ready(&mut p, sets[0]) == event;
        // This one has reported the first end already.
        let events = ready(&mut p, sets[1]);
        is_one_by_one &= if key == 0 {
            events.is_empty()
        } else {
            events == event
        };
        let far = ready(&mut second, far_set);
        is_one_by_one &= far
            == if key == 0 {
                alloc::vec![(7, CLOSED.bits())]
            } else {
                Vec::new()
            };
    }
    c.check("each later step reports one end, in every set that watches it")
        .equals(is_one_by_one, true);
    c.check("and none of them twice").equals(
        (ready(&mut p, late), entries(id(&p), &kept)),
        (Vec::new(), 201),
    );
}
