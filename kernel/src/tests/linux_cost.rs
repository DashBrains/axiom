//! A short trace of the two getuid calls in the Linux stop fixture.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::scheduler::{self, ThreadSet};

const GETUID: u64 = 102;
const EXIT_GROUP: u64 = 231;
const CAPACITY: usize = 512;

static ARMED: AtomicBool = AtomicBool::new(false);
static RECORDING: AtomicBool = AtomicBool::new(false);
static GUEST: AtomicUsize = AtomicUsize::new(usize::MAX);
static RETURNING: AtomicBool = AtomicBool::new(false);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static EVENTS: [AtomicU64; CAPACITY] = [const { AtomicU64::new(0) }; CAPACITY];

#[repr(u8)]
#[derive(Clone, Copy)]
enum Kind {
    Foreign = 1,
    Native = 2,
    Wake = 3,
    Switch = 4,
    Root = 5,
    Return = 6,
    Interrupt = 7,
}

pub(super) fn arm() {
    ARMED.store(true, Ordering::Release);
}

fn note(kind: Kind, slot: usize, value: u64) {
    if !RECORDING.load(Ordering::Acquire) {
        return;
    }
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    if let Some(event) = EVENTS.get(index) {
        let slot = u64::try_from(slot).unwrap_or(u64::MAX) & 0xff;
        event.store(
            (u64::from(kind as u8) << 56) | (slot << 48) | value,
            Ordering::Release,
        );
    }
}

pub(crate) fn foreign(number: u64) {
    if !ARMED.load(Ordering::Acquire) {
        return;
    }
    let slot = scheduler::current_slot();
    if number == GETUID {
        GUEST.store(slot, Ordering::Relaxed);
        RETURNING.store(true, Ordering::Relaxed);
        RECORDING.store(true, Ordering::Release);
        note(Kind::Foreign, slot, number);
    } else if number == EXIT_GROUP && GUEST.load(Ordering::Relaxed) == slot {
        note(Kind::Foreign, slot, number);
        RECORDING.store(false, Ordering::Release);
        ARMED.store(false, Ordering::Release);
    }
}

pub(crate) fn returning() {
    if RECORDING.load(Ordering::Acquire)
        && GUEST.load(Ordering::Relaxed) == scheduler::current_slot()
        && RETURNING.swap(false, Ordering::Relaxed)
    {
        note(Kind::Return, scheduler::current_slot(), 0);
    }
}

pub(crate) fn native(number: u64) {
    note(Kind::Native, scheduler::current_slot(), number);
}

pub(crate) fn switched(from: usize, to: usize) {
    note(
        Kind::Switch,
        from,
        u64::try_from(to).unwrap_or(u64::MAX) & 0xff,
    );
}

pub(crate) fn root(root: u64) {
    note(Kind::Root, scheduler::current_slot(), root);
}

pub(crate) fn wakes(threads: ThreadSet) {
    if RECORDING.load(Ordering::Relaxed) {
        note(
            Kind::Wake,
            scheduler::current_slot(),
            u64::from(threads.len()),
        );
    }
}

pub(crate) fn interrupt(ring: u64) {
    note(Kind::Interrupt, scheduler::current_slot(), ring);
}

pub(super) fn print() {
    use abi::syscall::{FAULT_ANSWER, FAULT_RECEIVE};

    let total = NEXT.load(Ordering::Acquire);
    assert!(
        (1..CAPACITY).contains(&total),
        "Linux trace length: {total}"
    );
    assert!(
        !ARMED.load(Ordering::Acquire),
        "Linux trace did not reach guest exit"
    );
    let mut calls = 0;
    let mut returns = 0;
    let mut receives = 0;
    let mut answers = 0;
    // End and join have already drained the writers on every CPU.
    for (index, cell) in EVENTS.iter().take(total).enumerate() {
        let event = cell.load(Ordering::Acquire);
        assert_ne!(event, 0, "Linux trace entry {index}");
        let kind = match event >> 56 {
            1 => "foreign",
            2 => "native",
            3 => "wake",
            4 => "switch",
            5 => "root",
            6 => "return",
            7 => "interrupt",
            _ => panic!("invalid Linux trace entry"),
        };
        let slot = (event >> 48) & 0xff;
        let value = event & 0xffff_ffff_ffff;
        match (kind, value) {
            ("foreign", GETUID) => calls += 1,
            ("return", _) => returns += 1,
            ("native", FAULT_RECEIVE) => receives += 1,
            ("native", FAULT_ANSWER) => answers += 1,
            _ => {}
        }
        crate::console::println!("linux-cost {index} {kind} {slot} {value}");
    }
    assert_eq!(
        (calls, returns, receives, answers),
        (2, 2, 2, 2),
        "getuid trace coverage"
    );
}
