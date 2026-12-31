//! What the others see of the channel ends of a process that ends, for `test-stop`
//! (O7).
//!
//! The case lets the reaper do one step at a time. One hold withdraws the rights of
//! all ends and wakes nobody. Each later step tells those who watch one end.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{CallRequest, FOREVER, HandleTransfer, QUEUE_MESSAGES, TransferOperation};
use abi::conditions::Conditions;
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, Rights, syscall};
use alloc::vec::Vec;
use object_arena::ObjectId;

use crate::objects::{self, PROCESS_HANDLES, reaper, with_objects};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::hooks::{has_stopped, registrations, skip_turns, turn, turns_until};
use crate::tests::processes::{Link, copy_writer, hold, id, link};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, Sibling, raw};
use crate::tests::stop::{channel, current};

/// A code that no other end has.
const ENDED: u64 = 9;
/// The places in the handle table at whose ends threads wait. Another process
/// watches the end, so a step that skips it, or tells two, shows.
const WATCHED: [usize; 8] = [0, 1, 2, 3, 100, 101, 254, 255];
/// Turns for a woken thread to finish its call.
const TURNS: u64 = 4;

fn wait_args(end: Handle, (conditions, deadline): (Conditions, u64)) -> [u64; 5] {
    [raw(end), conditions.bits().into(), deadline, 0, 0]
}

/// Whether a call that asks for the condition returns it at once. The reaper gets no
/// turn.
fn is_true(p: &mut Proxy, (end, condition): (Handle, Conditions)) -> bool {
    p.post(syscall::OBJECT_WAIT, wait_args(end, (condition, 0)));
    assert!(turns_until(|| p.is_done()), "a call that does not wait");
    p.finish() == Ok(condition.bits().into())
}

/// An end that a teardown closes, but that stays as an object. So only the step for
/// it can tell those who watch it.
fn keep(link: &Link) -> ObjectId {
    with_objects(|arena, _| arena.retain(link.end)).expect("a reference");
    link.end
}

/// A thread of `p` that waits until the process at the other end is gone.
fn watcher(p: &mut Proxy, (end, condition): (Handle, Conditions)) -> Sibling {
    waits_in_call(
        p,
        (syscall::OBJECT_WAIT, wait_args(end, (condition, FOREVER))),
    )
}

/// A thread of `p` that waits in this call.
fn waits_in_call(p: &mut Proxy, (number, args): (u64, [u64; 5])) -> Sibling {
    let mut sibling = p.sibling();
    p.close(sibling.thread).expect("a live thread needs none");
    sibling.post(number, args);
    let slot = sibling.slot;
    let waits = || matches!(scheduler::state(slot), ThreadState::Blocked(_));
    assert!(turns_until(waits), "the call waits");
    sibling
}

/// What a thread waits for at the other end of an end of the process.
#[derive(Clone, Copy)]
enum Watch {
    Closed,
    Readable,
    /// Room in a full queue.
    Writable,
    /// The reply to a `channel_call`.
    Reply,
}

impl Watch {
    /// Each kind at one of the places in [`WATCHED`], and both signals of the loss of
    /// the reader and of the last writer at the others.
    fn at(place: usize) -> Self {
        match place {
            2 => Self::Writable,
            3 => Self::Reply,
            _ if place.is_multiple_of(2) => Self::Closed,
            _ => Self::Readable,
        }
    }

    /// Starts to wait at `end`.
    fn start(self, p: &mut Proxy, end: Handle) -> Sibling {
        match self {
            Self::Closed => watcher(p, (end, Conditions::CLOSED)),
            Self::Readable => watcher(p, (end, Conditions::READABLE)),
            Self::Writable => {
                for _ in 0..QUEUE_MESSAGES {
                    p.call(syscall::CHANNEL_SEND, [raw(end), DATA, 1, 0, 0])
                        .expect("send");
                }
                watcher(p, (end, Conditions::WRITABLE))
            }
            Self::Reply => {
                let request = CallRequest {
                    request_bytes: DATA,
                    request_length: 2,
                    info: PATH_B,
                    ..CallRequest::default()
                };
                p.write(PATH_A, &request.encode());
                waits_in_call(
                    p,
                    (syscall::CHANNEL_CALL, [raw(end), PATH_A, FOREVER, 0, 0]),
                )
            }
        }
    }

    /// What the call returns when the process is gone.
    fn result(self) -> Result<u64, AxiomError> {
        let condition = match self {
            Self::Closed => Conditions::CLOSED,
            Self::Readable => Conditions::READABLE,
            Self::Writable => Conditions::WRITABLE,
            Self::Reply => return Err(AxiomError::OutcomeUnknown),
        };
        Ok(condition.bits().into())
    }
}

/// Ends the program and lets its thread stop. The reaper gets no turn.
fn exits(p: &mut Proxy) {
    let slot = p.slot();
    p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    assert!(turns_until(|| has_stopped(slot)), "its thread stops");
}

fn give_turns() {
    for _ in 0..TURNS {
        turn();
    }
}

/// The programs with the other ends. Each has room for the handles to its threads.
struct Watchers([Proxy; 2]);

impl Watchers {
    /// The one with the other end of the end at `place`.
    fn at(&mut self, place: usize) -> &mut Proxy {
        let Self([first, second]) = self;
        if place < PROCESS_HANDLES / 2 {
            first
        } else {
            second
        }
    }
}

/// A process has 256 ends. Others wait at some of them, and one waits for its exit.
pub(super) fn full_of_ends(c: &mut Checks) {
    let (mut victim, _) = current(&[]);
    let mut others = Watchers([current(&[]).0, current(&[]).0]);
    let mut parent = Proxy::new(&[]).0;
    let child = hold(&parent, &victim);
    let mut waiting: Vec<(usize, Sibling)> = Vec::new();
    let links: Vec<Link> = (0..PROCESS_HANDLES)
        .map(|place| {
            let other = others.at(place);
            let link = link(victim.process(), other.process());
            if WATCHED.contains(&place) {
                waiting.push((place, Watch::at(place).start(other, link.far)));
            }
            link
        })
        .collect();
    let kept: Vec<_> = links.iter().map(keep).collect();
    let far = |place: usize| links.get(place).expect("an end").far;
    parent.post(syscall::WAIT, [raw(child), DATA, 0, 0, 0]);
    let slot = parent.slot();
    assert!(
        turns_until(|| matches!(scheduler::state(slot), ThreadState::Blocked(_))),
        "wait waits"
    );
    let all = registrations();

    exits(&mut victim);
    reaper::run_one_step();
    c.check("an end is open until the reaper has taken the last thread")
        .equals(
            is_true(others.at(255), (far(255), Conditions::CLOSED)),
            false,
        );
    c.check("and also directly after that")
        .equals(is_true(others.at(0), (far(0), Conditions::CLOSED)), false);
    reaper::run_one_step();
    give_turns();
    c.check("one hold withdraws the rights of 256 ends and wakes nobody")
        .equals(
            (
                registrations(),
                waiting.iter().any(|(_, sibling)| sibling.is_done()),
            ),
            (all, false),
        );
    c.check("whoever looks from then on sees that each of them is closed")
        .equals(
            links.iter().enumerate().all(|(place, link)| {
                let other = others.at(place);
                is_true(other, (link.far, Conditions::CLOSED))
                    && is_true(other, (link.far, Conditions::READABLE))
            }),
            true,
        );

    let mut is_each_told_alone = true;
    for place in 0..PROCESS_HANDLES {
        // One that starts to wait at an end that no step has told about yet.
        if place == 50 {
            let other = others.at(200);
            other.post(
                syscall::OBJECT_WAIT,
                wait_args(far(200), (Conditions::CLOSED, FOREVER)),
            );
            let returned = turns_until(|| other.is_done()).then(|| other.finish());
            c.check("a thread that starts to wait between two steps returns at once")
                .equals(returned, Some(Ok(Conditions::CLOSED.bits().into())));
        }
        reaper::run_one_step();
        give_turns();
        is_each_told_alone &= waiting
            .iter()
            .all(|(at, sibling)| sibling.is_done() == (*at <= place));
        is_each_told_alone &= !parent.is_done();
    }
    let results = waiting
        .iter_mut()
        .all(|(at, sibling)| sibling.is_done() && sibling.finish() == Watch::at(*at).result());
    c.check("each later step tells those who wait at one end")
        .equals((is_each_told_alone, results), (true, true));

    let waited = parent.finish();
    let mut record = [0; ExitStatus::SIZE];
    parent.read(DATA, &mut record);
    c.check("and wait returns after the last of them").equals(
        (waited, ExitStatus::decode(&record)),
        (Ok(0), Some(ExitStatus::Exited(9))),
    );
    objects::release(&kept);
}

/// Two processes end together. The reaper tells about an end of each in turn.
pub(super) fn two_in_turn(c: &mut Checks) {
    const ENDS: usize = 3;

    let mut victims = [current(&[]).0, current(&[]).0];
    let (mut other, _) = current(&[]);
    let mut kept = Vec::new();
    let mut waiting = Vec::new();
    for place in 0..ENDS {
        for (name, victim) in victims.iter().enumerate() {
            let link = link(victim.process(), other.process());
            kept.push(keep(&link));
            let sibling = watcher(&mut other, (link.far, Conditions::CLOSED));
            waiting.push(((name, place), sibling));
        }
    }
    for victim in &mut victims {
        exits(victim);
    }

    // Reap both stopped threads before measuring teardown turns so both
    // processes enter the reaper list at the same stage.
    let slots = victims.each_ref().map(Proxy::slot);
    let [id0, id1] = victims.each_ref().map(id);
    let mut reap_steps = 0;
    while slots.iter().all(|&slot| has_stopped(slot)) && reap_steps < 10 {
        reaper::run_one_step();
        reap_steps += 1;
    }
    let (first, second, skipped) = if has_stopped(slots[0]) {
        (1, 0, id1)
    } else {
        (0, 1, id0)
    };
    skip_turns(Some(skipped));
    while slots.iter().any(|&slot| has_stopped(slot)) && reap_steps < 10 {
        reaper::run_one_step();
        reap_steps += 1;
    }
    skip_turns(None);
    assert!(
        slots.iter().all(|&slot| !has_stopped(slot)),
        "both stopped threads are reaped"
    );

    let mut order = Vec::new();
    let mut steps = 0;
    while order.len() < waiting.len() && steps < 100 {
        reaper::run_one_step();
        give_turns();
        let known = order.clone();
        let is_new = |name: &(usize, usize)| !known.contains(name);
        let told = waiting.iter().filter(|(_, sibling)| sibling.is_done());
        order.extend(told.map(|&(name, _)| name).filter(is_new));
        steps += 1;
    }
    c.check("the signals of two processes that end together alternate")
        .equals(
            order,
            alloc::vec![
                (first, 0),
                (second, 0),
                (first, 1),
                (second, 1),
                (first, 2),
                (second, 2),
            ],
        );
    for (_, sibling) in &mut waiting {
        sibling.finish().expect("closed");
    }
    c.check("and both settle").equals(
        victims.each_ref().map(Proxy::end),
        [UserReturn::Exited(ENDED); 2],
    );
    objects::release(&kept);
}

/// An end lies in the queue of a process that ends, and a parent keeps the process.
/// Then another writer also keeps the end with that queue.
pub(super) fn queued_end(c: &mut Checks) {
    for is_kept in [false, true] {
        let (mut victim, _) = current(&[]);
        let (mut other, _) = current(&[]);
        let carrier = link(victim.process(), other.process());
        if is_kept {
            copy_writer(&carrier, other.process());
        }
        let (stays, travels) = channel(&mut other);
        let record = HandleTransfer::new(
            travels,
            TransferOperation::Move,
            Rights::READ | Rights::WRITE,
        );
        other.write(PATH_A, &record.encode());
        let message = [raw(carrier.far), DATA, 1, PATH_A, 1];
        other.call(syscall::CHANNEL_SEND, message).expect("send");
        let mut sibling = watcher(&mut other, (stays, Conditions::CLOSED));
        let mut reader = watcher(&mut other, (stays, Conditions::READABLE));

        let is_open = !is_true(&mut other, (stays, Conditions::CLOSED));
        victim.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
        let end = victim.end();
        c.check("an end in the queue of an ended process closes, although a handle keeps it")
            .equals(
                (
                    is_open,
                    end,
                    turns_until(|| sibling.is_done() && reader.is_done()),
                    process::try_wait(victim.process()),
                ),
                (
                    true,
                    UserReturn::Exited(ENDED),
                    true,
                    Ok(Some(UserReturn::Exited(ENDED))),
                ),
            );
        c.check("and both who watched its other end know").equals(
            (sibling.finish(), reader.finish()),
            (
                Ok(Conditions::CLOSED.bits().into()),
                Ok(Conditions::READABLE.bits().into()),
            ),
        );
    }
}
