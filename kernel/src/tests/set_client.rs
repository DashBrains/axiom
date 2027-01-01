//! The calls of wait sets as a program makes them, for the cases `waitset`, `timers`,
//! and `udev-set`. No call here gives the reaper a turn.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::wait_set::{SetEntry, SetEvent};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

#[cfg(feature = "test-timers")]
use crate::scheduler::ThreadState;
use crate::scheduler::{self, Block};
use crate::tests::hooks::{turns_until, waits_in};
use crate::tests::mem_client::PAGE;
#[cfg(any(feature = "test-timers", feature = "test-waitset"))]
use crate::tests::processes::{Link, link};
use crate::tests::proxy::{DATA, PATH_B, Proxy, Sibling, raw};
use crate::tests::to_usize;

/// Where a program has the record of an entry.
pub(super) const RECORD: u64 = PATH_B + 512;
/// Where it has room for four arrays of 64 events.
pub(super) const ARRAYS: u64 = DATA + PAGE;
/// The largest array.
pub(super) const ALL_EVENTS: usize = abi::wait_set::MAX_EVENTS;
/// Bytes of the largest array: half a page.
pub(super) const ARRAY: u64 = (ALL_EVENTS * SetEvent::SIZE) as u64;

pub(super) type Reported = Result<Vec<SetEvent>, AxiomError>;

/// An entry for a condition, which reports for as long as it holds.
pub(super) fn entry(handle: Handle, key: u64, conditions: Conditions) -> SetEntry {
    SetEntry {
        handle: raw(handle),
        key,
        conditions: conditions.bits(),
        ..SetEntry::default()
    }
}

pub(super) fn paused(entry: SetEntry) -> SetEntry {
    SetEntry {
        conditions: 0,
        ..entry
    }
}

/// Makes a call that does not wait, without a turn for the reaper.
pub(super) fn quick(p: &mut Proxy, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    p.post(number, args);
    assert!(turns_until(|| p.is_done()), "call {number} waits");
    p.finish()
}

pub(super) fn create(p: &mut Proxy, capacity: u16) -> Result<Handle, AxiomError> {
    let set = quick(p, syscall::WAIT_SET_CREATE, [capacity.into(), 0, 0, 0, 0])?;
    Ok(crate::tests::msg::handle(set))
}

pub(super) fn new_set(p: &mut Proxy, capacity: u16) -> Handle {
    create(p, capacity).expect("wait_set_create")
}

pub(super) fn try_add(p: &mut Proxy, set: Handle, entry: SetEntry) -> Result<u64, AxiomError> {
    p.write(RECORD, &entry.encode());
    quick(p, syscall::WAIT_SET_ADD, [raw(set), RECORD, 0, 0, 0])
}

pub(super) fn add(p: &mut Proxy, set: Handle, entry: SetEntry) -> u64 {
    try_add(p, set, entry).expect("wait_set_add")
}

/// Changes the entry with this number.
pub(super) fn change(
    p: &mut Proxy,
    (set, number): (Handle, u64),
    entry: SetEntry,
) -> Result<u64, AxiomError> {
    p.write(RECORD, &entry.encode());
    quick(
        p,
        syscall::WAIT_SET_CHANGE,
        [raw(set), number, RECORD, 0, 0],
    )
}

pub(super) fn remove(p: &mut Proxy, (set, number): (Handle, u64)) -> Result<u64, AxiomError> {
    quick(p, syscall::WAIT_SET_REMOVE, [raw(set), number, 0, 0, 0])
}

pub(super) fn close(p: &mut Proxy, handle: Handle) {
    quick(p, syscall::CLOSE, [raw(handle), 0, 0, 0, 0]).expect("close");
}

/// The arguments of a wait with the array `place`.
pub(super) fn wait_args(set: Handle, (place, count): (u64, usize), deadline: u64) -> [u64; 5] {
    let array = ARRAYS + place * ARRAY;
    [raw(set), array, count as u64, deadline, 0]
}

/// What a wait has written to the array `place`.
pub(super) fn reported(p: &Proxy, place: u64, result: Result<u64, AxiomError>) -> Reported {
    let count = to_usize(result?);
    let mut bytes = alloc::vec![0; count * SetEvent::SIZE];
    p.read(ARRAYS + place * ARRAY, &mut bytes);
    let (records, _) = bytes.as_chunks();
    Ok(records.iter().map(SetEvent::decode).collect())
}

/// The events that are there now, at most `count`.
pub(super) fn poll(p: &mut Proxy, set: Handle, count: usize) -> Reported {
    let result = quick(p, syscall::WAIT_SET_WAIT, wait_args(set, (0, count), 0));
    reported(p, 0, result)
}

pub(super) const fn is_set(block: Block) -> bool {
    matches!(block, Block::Set { .. })
}

/// A thread that waits on a set of its program, beside the first thread.
pub(super) struct Waiter {
    pub(super) thread: Sibling,
    /// Its array.
    pub(super) place: u64,
}

impl Waiter {
    /// `place` is from 1 to 3. The first thread uses the array 0.
    pub(super) fn new(p: &mut Proxy, place: u64) -> Self {
        let thread = p.sibling();
        close(p, thread.thread);
        Self { thread, place }
    }

    /// Starts to wait for `count` events without a deadline, and parks.
    pub(super) fn park(&mut self, set: Handle, count: usize) {
        self.park_before(set, (count, FOREVER));
    }

    /// [`park`](Self::park) with a deadline.
    pub(super) fn park_before(&mut self, set: Handle, (count, deadline): (usize, u64)) {
        self.thread.post(
            syscall::WAIT_SET_WAIT,
            wait_args(set, (self.place, count), deadline),
        );
        assert!(waits_in(self.thread.slot, is_set), "wait_set_wait waits");
    }

    /// The tick until which it is parked.
    #[cfg(feature = "test-timers")]
    pub(super) fn parked_until(&self) -> u64 {
        let ThreadState::Blocked(Block::Set { deadline, .. }) = scheduler::state(self.thread.slot)
        else {
            panic!("the thread does not wait on a set");
        };
        deadline
    }

    /// Whether it parks again after taking any wake and checking its set.
    pub(super) fn rests(&self) -> bool {
        some_turns();
        let mut parked = false;
        turns_until(|| {
            if self.thread.is_done() {
                return true;
            }
            parked = scheduler::is_parked_on_set(self.thread.slot);
            parked
        }) && parked
    }

    /// What the wait returns. The reaper gets no turn.
    pub(super) fn finish(&mut self, p: &Proxy) -> Reported {
        assert!(turns_until(|| self.thread.is_done()), "the wait ends");
        let result = self.thread.finish();
        reported(p, self.place, result)
    }
}

/// Lets every thread run that can, more than once.
pub(super) fn some_turns() {
    for _ in 0..4 {
        crate::tests::hooks::turn();
    }
}

/// New channels between two programs. The first one watches its ends.
#[cfg(any(feature = "test-timers", feature = "test-waitset"))]
pub(super) fn links(p: &Proxy, other: &Proxy, count: usize) -> Vec<Link> {
    (0..count)
        .map(|_| link(p.process(), other.process()))
        .collect()
}
