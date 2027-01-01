//! Forwarding traces and counters for the Linux stop and batch fixtures.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::scheduler::{self, ThreadSet};

const GETUID: u64 = 102;
const EXIT_GROUP: u64 = 231;
const CAPACITY: usize = 512;

static ARMED: AtomicBool = AtomicBool::new(false);
static RECORDING: AtomicBool = AtomicBool::new(false);
static SERVICE: AtomicU32 = AtomicU32::new(0);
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

#[cfg(feature = "test-linux-stop")]
pub(super) fn arm(service: object_arena::ObjectId) {
    SERVICE.store(service.to_raw(), Ordering::Relaxed);
    ARMED.store(true, Ordering::Release);
}

fn note(kind: Kind, slot: usize, value: u64) {
    #[cfg(feature = "test-linux-batch")]
    batch_note(kind, value);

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
    #[cfg(feature = "test-linux-batch")]
    batch_note(Kind::Foreign, number);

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
    #[cfg(feature = "test-linux-batch")]
    if BATCH.load(Ordering::Acquire)
        && scheduler::running_caller().is_some_and(|caller| {
            SERVICES
                .iter()
                .any(|service| service.load(Ordering::Relaxed) == caller.process.to_raw())
        })
    {
        batch_note(Kind::Native, number);
    }

    if RECORDING.load(Ordering::Relaxed)
        && scheduler::running_caller()
            .is_some_and(|caller| caller.process.to_raw() == SERVICE.load(Ordering::Relaxed))
    {
        note(Kind::Native, scheduler::current_slot(), number);
    }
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
    wakes_count(threads.len() as usize);
}

pub(crate) fn wakes_count(count: usize) {
    if RECORDING.load(Ordering::Relaxed) || batch_active() {
        note(Kind::Wake, scheduler::current_slot(), count as u64);
    }
}

pub(crate) fn interrupt(ring: u64) {
    note(Kind::Interrupt, scheduler::current_slot(), ring);
}

#[cfg(feature = "test-linux-stop")]
pub(super) fn print() {
    use abi::syscall::{CHANNEL_CALL, CHANNEL_SEND, FAULT_ANSWER, FAULT_RECEIVE, WAIT_SET_WAIT};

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
    let mut messages = 0;
    let mut ordinary_calls = 0;
    let mut ordinary_order = true;
    let expected = [WAIT_SET_WAIT, FAULT_RECEIVE, FAULT_ANSWER];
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
        // From the preceding answer through this answer, attribute the worker's
        // wait to the report it receives, even if the guest has yet to trap.
        if kind == "native" && answers == 1 {
            ordinary_order &= expected.get(ordinary_calls) == Some(&value);
            ordinary_calls += 1;
        }
        match (kind, value) {
            ("foreign", GETUID) => calls += 1,
            ("return", _) => returns += 1,
            ("native", FAULT_RECEIVE) => receives += 1,
            ("native", FAULT_ANSWER) => answers += 1,
            ("native", CHANNEL_SEND | CHANNEL_CALL) => messages += 1,
            _ => {}
        }
        crate::console::println!("linux-cost {index} {kind} {slot} {value}");
    }
    assert_eq!(
        (calls, returns, receives, answers),
        (2, 2, 2, 2),
        "getuid trace coverage"
    );
    assert_eq!(messages, 0, "ordinary Linux calls sent a message");
    crate::console::println!(
        "linux-cost ordinary entries={} messages={messages}",
        ordinary_calls + 1
    );
    if !cpu_state::CpuIndex::new(1).is_some_and(crate::arch::testing::cpu_is_up) {
        assert!(
            ordinary_order && ordinary_calls == expected.len(),
            "ordinary getuid must take four syscall entries"
        );
    }
}

#[cfg(feature = "test-linux-batch")]
use batch::{BATCH, SERVICES, batch_note};
#[cfg(feature = "test-linux-batch")]
pub(super) use batch::{begin, end};

fn batch_active() -> bool {
    #[cfg(feature = "test-linux-batch")]
    return BATCH.load(Ordering::Relaxed);
    #[cfg(not(feature = "test-linux-batch"))]
    false
}

#[cfg(feature = "test-linux-batch")]
mod batch {
    use super::{AtomicBool, AtomicU32, AtomicU64, GETUID, Kind, Ordering};
    use abi::syscall::{CHANNEL_CALL, CHANNEL_SEND, FAULT_ANSWER, FAULT_RECEIVE, WAIT_SET_WAIT};
    use object_arena::ObjectId;

    pub(super) static BATCH: AtomicBool = AtomicBool::new(false);
    pub(super) static SERVICES: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
    static GETUIDS: AtomicU64 = AtomicU64::new(0);
    static NATIVE: AtomicU64 = AtomicU64::new(0);
    static RECEIVES: AtomicU64 = AtomicU64::new(0);
    static ANSWERS: AtomicU64 = AtomicU64::new(0);
    static WAITS: AtomicU64 = AtomicU64::new(0);
    static MESSAGES: AtomicU64 = AtomicU64::new(0);
    static SWITCHES: AtomicU64 = AtomicU64::new(0);
    static ROOTS: AtomicU64 = AtomicU64::new(0);
    static WAKES: AtomicU64 = AtomicU64::new(0);

    pub(in crate::tests) fn begin(services: impl Iterator<Item = ObjectId>) {
        for (slot, service) in SERVICES.iter().zip(services) {
            slot.store(service.to_raw(), Ordering::Relaxed);
        }
        BATCH.store(true, Ordering::Release);
    }

    pub(in crate::tests) fn end(guests: usize) {
        BATCH.store(false, Ordering::Release);
        let getuids = GETUIDS.load(Ordering::Acquire);
        let messages = MESSAGES.load(Ordering::Acquire);
        assert_eq!(
            getuids,
            u64::try_from(guests).unwrap_or(0) * 5120,
            "batch getuid coverage"
        );
        assert_eq!(messages, 0, "batch sent worker-leader messages");
        crate::console::println!(
            "linux-batch-count guests={guests} getuid={getuids} native={} wait={} receive={} answer={} messages={messages} switches={} roots={} wakes={}",
            NATIVE.load(Ordering::Acquire),
            WAITS.load(Ordering::Acquire),
            RECEIVES.load(Ordering::Acquire),
            ANSWERS.load(Ordering::Acquire),
            SWITCHES.load(Ordering::Acquire),
            ROOTS.load(Ordering::Acquire),
            WAKES.load(Ordering::Acquire),
        );
    }

    pub(super) fn batch_note(kind: Kind, value: u64) {
        if !BATCH.load(Ordering::Acquire) {
            return;
        }
        let (counter, amount) = match kind {
            Kind::Foreign if value == GETUID => (&GETUIDS, 1),
            Kind::Native => {
                NATIVE.fetch_add(1, Ordering::Relaxed);
                let counter = match value {
                    CHANNEL_SEND | CHANNEL_CALL => &MESSAGES,
                    FAULT_RECEIVE => &RECEIVES,
                    FAULT_ANSWER => &ANSWERS,
                    WAIT_SET_WAIT => &WAITS,
                    _ => return,
                };
                (counter, 1)
            }
            Kind::Switch => (&SWITCHES, 1),
            Kind::Root => (&ROOTS, 1),
            Kind::Wake => (&WAKES, value),
            Kind::Foreign | Kind::Return | Kind::Interrupt => return,
        };
        counter.fetch_add(amount, Ordering::Relaxed);
    }
}
