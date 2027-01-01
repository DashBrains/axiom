//! `test-smp-lock` (interactive): the order of the locks, and the checker of
//! debug builds that watches it (A6, S2, I3).
//!
//! The harness boots the image once for each step and sends its number. Step 1
//! does only what is allowed. Every other step makes one mistake. A debug kernel
//! panics with the names of the locks, and a release kernel, which has no
//! checker, goes on. No mistake here makes a kernel without a checker wait. The
//! last step has no lock to name. The handler that takes the lock of an interrupt
//! source finds there that no device has had the vector, and stops every kernel.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::fmt;
#[cfg(debug_assertions)]
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use abi::Rights;
use cpu_state::CpuIndex;

use super::hooks;
use super::proxy::Proxy;
use super::read_step;
use crate::arch;
use crate::console::println;
use crate::scheduler::{self, Block};
use crate::synchronization::{Lock, LockName};
use crate::{memory, objects};

static EARLY: Lock<()> = Lock::new(LockName::Net, ());
static LATE: Lock<()> = Lock::new(LockName::Test, ());
/// A lock with the name of the only one that a handler takes. No handler takes this one.
static SOURCE: Lock<()> = Lock::new(LockName::InterruptSource, ());
static ASK: AtomicU64 = AtomicU64::new(0);
static WAITING: AtomicU64 = AtomicU64::new(0);
static IN_TICKET: AtomicU64 = AtomicU64::new(0);
static ORDER: AtomicU64 = AtomicU64::new(0);

fn bit(cpu: CpuIndex) -> u64 {
    1 << cpu.get()
}

pub(crate) fn has_work(cpu: CpuIndex) -> bool {
    ASK.load(Ordering::Acquire) & bit(cpu) != 0
}

pub(crate) fn run_work(cpu: CpuIndex) {
    IN_TICKET.fetch_or(bit(cpu), Ordering::Relaxed);
    {
        let _lock = LATE.lock();
        let order = ORDER.load(Ordering::Relaxed);
        ORDER.store(order * 10 + cpu.get() as u64, Ordering::Relaxed);
    }
    IN_TICKET.fetch_and(!bit(cpu), Ordering::Relaxed);
    ASK.fetch_and(!bit(cpu), Ordering::Release);
}

pub(crate) fn relaxing() {
    if IN_TICKET.load(Ordering::Relaxed) != 0 {
        let cpu = arch::cpu_index();
        if IN_TICKET.load(Ordering::Relaxed) & bit(cpu) != 0 {
            WAITING.fetch_or(bit(cpu), Ordering::Release);
        }
    }
}

pub(super) fn run() {
    match read_step("smp-lock") {
        b'1' => allowed(),
        b'2' => wrong_order(),
        b'3' => same_rank(),
        b'4' => park(),
        b'5' => switch(),
        b'6' => return_to_user(),
        b'7' => lock_in_handler(),
        b'8' => lock_in_handler_beside_another(),
        b'9' => again(),
        b'a' => source_with_interrupts(),
        b'b' => source_released_with_interrupts(),
        b'c' => arch::testing::take_message_without_owner(),
        b'd' => confirm_with_lock(),
        b'e' => confirm_without_interrupts(),
        b'f' => ticket_order(),
        step @ b'g'..=b'm' => {
            #[cfg(debug_assertions)]
            wrong_instance_order(step);
            #[cfg(not(debug_assertions))]
            let _ = step;
        }
        other => panic!("no step {other}"),
    }
    println!("test smp-lock: went on");
}

fn ticket_order() {
    let first = CpuIndex::new(1).expect("first peer");
    let second = CpuIndex::new(2).expect("second peer");
    for _ in 0..1_000 {
        WAITING.store(0, Ordering::Relaxed);
        ORDER.store(0, Ordering::Relaxed);
        let owner = LATE.lock();
        for cpu in [first, second] {
            ASK.fetch_or(bit(cpu), Ordering::Release);
            arch::nudge(cpu);
            while WAITING.load(Ordering::Acquire) & bit(cpu) == 0 {
                core::hint::spin_loop();
            }
        }
        drop(owner);
        {
            let _again = LATE.lock();
            assert_eq!(ORDER.load(Ordering::Relaxed), 12);
        }
        while ASK.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
        }
    }
    println!("smp-lock: two queued CPUs take the lock first in all 1000 rounds");
}

fn confirm_with_lock() {
    let root = memory::create_address_space(objects::address_space::NATIVE_LIMITS)
        .expect("a private root");
    {
        let _late = LATE.lock();
        arch::paging::confirm(root);
    }
    memory::destroy_address_space(root).expect("release the root");
}

fn confirm_without_interrupts() {
    let root = memory::create_address_space(objects::address_space::NATIVE_LIMITS)
        .expect("a private root");
    arch::disable_interrupts();
    arch::paging::confirm(root);
    arch::enable_interrupts();
    memory::destroy_address_space(root).expect("release the root");
}

fn allowed() {
    let early = EARLY.lock();
    let late = LATE.lock();
    drop(early);
    // The first one can be taken again only if both are released.
    drop(late);
    drop(EARLY.lock());
    println!("smp-lock: two locks in order, released in another order ok");

    replace_hook();
    println!("smp-lock: a hook that never ran is freed after the lock ok");

    #[cfg(debug_assertions)]
    knows_own_locks();
    #[cfg(debug_assertions)]
    knows_handlers();
    #[cfg(debug_assertions)]
    object_owners();
}

#[cfg(debug_assertions)]
static PROCESSES: [Lock<()>; 2] = [const { Lock::new(LockName::Process, ()) }; 2];
#[cfg(debug_assertions)]
static SPACES: [Lock<()>; 2] = [const { Lock::new(LockName::Space, ()) }; 2];
#[cfg(debug_assertions)]
static PAIRS: [Lock<()>; 1024] = [const { Lock::new(LockName::Pair, ()) }; 1024];
#[cfg(debug_assertions)]
static SETS: [Lock<()>; 2] = [const { Lock::new(LockName::Set, ()) }; 2];

#[cfg(debug_assertions)]
fn object_owners() {
    let mut held = alloc::vec::Vec::with_capacity(PAIRS.len());
    let last = PAIRS.last().expect("a pair instance");
    objects::with_objects(|_, _| {
        let _processes = PROCESSES.each_ref().map(Lock::lock);
        let _spaces = SPACES.each_ref().map(Lock::lock);
        for pair in PAIRS.iter().rev() {
            held.push(pair.lock());
        }
        drop(held.swap_remove(0));
        assert!(!last.is_held_here());
        drop(last.lock());
        drop(SETS.each_ref().map(Lock::lock));
        held.clear();
    });
    drop(last.lock());
    println!("smp-lock: 1024 distinct owners under OBJECTS, released out of order ok");

    let [process, _] = &PROCESSES;
    let [space, _] = &SPACES;
    let [set, _] = &SETS;
    let owners =
        objects::with_objects(|_, _| (process.lock(), space.lock(), last.lock(), set.lock()));
    assert!(last.is_held_here());
    drop(owners);
    println!("smp-lock: one owner of each class outlives OBJECTS ok");
}

#[cfg(debug_assertions)]
fn wrong_instance_order(step: u8) {
    let [first, second, ..] = &PAIRS;
    let [process, _] = &PROCESSES;
    let [space, _] = &SPACES;
    let [set, _] = &SETS;
    match step {
        b'g' => {
            let _first = first.lock();
            drop(second.lock());
        }
        b'h' => objects::with_objects(|_, _| {
            let _pair = first.lock();
            // With a missing checker entry, try_lock returns None and the
            // host can see the failed check without waiting for a timeout.
            drop(first.try_lock());
        }),
        b'i' => objects::with_objects(|_, _| {
            let _set = set.lock();
            drop(first.lock());
        }),
        b'j' => {
            let held = objects::with_objects(|_, _| (first.lock(), second.lock()));
            drop(held);
        }
        b'k' => objects::with_objects(|_, _| {
            let _space = space.lock();
            drop(process.lock());
        }),
        b'l' => objects::with_objects(|_, _| {
            let _pair = first.lock();
            drop(space.lock());
        }),
        b'm' => objects::with_objects(|_, _| {
            static OTHER: Lock<()> = Lock::new(LockName::Test, ());
            let _late = LATE.lock();
            drop(OTHER.lock());
        }),
        _ => unreachable!("the fixture selects an instance check"),
    }
}

/// Frees an armed action. The heap comes before the lock of the hook.
fn replace_hook() {
    static FREED: AtomicBool = AtomicBool::new(false);
    struct Action;
    impl Drop for Action {
        fn drop(&mut self) {
            FREED.store(true, Ordering::Relaxed);
        }
    }

    // The captured number makes the action take memory.
    let captured = (Action, core::hint::black_box(7_u64));
    hooks::arm(1, move || {
        let (_action, number) = captured;
        panic!("the old action ran with {number}");
    });
    assert!(!FREED.load(Ordering::Relaxed));
    hooks::arm(1, || ());
    assert!(FREED.load(Ordering::Relaxed), "the old action stays");
    hooks::after_round();
}

#[cfg(debug_assertions)]
fn knows_own_locks() {
    let early = EARLY.lock();
    let late = LATE.lock();
    assert!(EARLY.is_held_here() && LATE.is_held_here());
    drop(early);
    assert!(!EARLY.is_held_here() && LATE.is_held_here());
    drop(late);
    assert!(!LATE.is_held_here());

    assert!(!objects::is_held_here());
    objects::with_objects(|_, _| assert!(objects::is_held_here()));
    assert!(!objects::is_held_here());
    println!("smp-lock: this CPU knows which locks it holds ok");
}

/// What [`in_handler`] saw at the last interrupt of each vector.
#[cfg(debug_assertions)]
static SEEN: [AtomicU8; 256] = [const { AtomicU8::new(UNSEEN) }; 256];
#[cfg(debug_assertions)]
const UNSEEN: u8 = 0;
#[cfg(debug_assertions)]
const INSIDE: u8 = 1;
#[cfg(debug_assertions)]
const OUTSIDE: u8 = 2;

#[cfg(debug_assertions)]
fn knows_handlers() {
    use crate::synchronization::is_in_handler;

    assert!(!is_in_handler());
    for vector in arch::testing::enter_each_handler() {
        let seen = SEEN
            .get(usize::from(vector))
            .map_or(UNSEEN, |seen| seen.load(Ordering::Relaxed));
        assert_eq!(seen, INSIDE, "the handler of vector {vector}");
        assert!(!is_in_handler(), "after the handler of vector {vector}");
    }
    println!("smp-lock: this CPU knows when it is in a handler ok");
}

/// Set for a step whose mistake is made by the next handler.
static IS_ARMED: AtomicBool = AtomicBool::new(false);

/// Called at the end of every interrupt handler that returns, after it has
/// acknowledged the interrupt.
pub(crate) fn in_handler(vector: u8) {
    // The fixture arms the handler and takes the console lock on the boot CPU.
    if arch::cpu_index() != CpuIndex::BOOT {
        return;
    }

    #[cfg(debug_assertions)]
    if let Some(seen) = SEEN.get(usize::from(vector)) {
        let state = if crate::synchronization::is_in_handler() {
            INSIDE
        } else {
            OUTSIDE
        };
        seen.store(state, Ordering::Relaxed);
    }
    #[cfg(not(debug_assertions))]
    let _ = vector;

    if IS_ARMED.load(Ordering::Relaxed) {
        drop(LATE.lock());
        IS_ARMED.store(false, Ordering::Relaxed);
    }
}

fn wrong_order() {
    let _late = LATE.lock();
    memory::stats().expect("memory stats");
}

/// The state of a slot is behind the lock of the scheduler.
fn same_rank() {
    let _late = LATE.lock();
    scheduler::state(0);
}

/// A kernel without a checker would wait for itself, so it does not ask.
fn again() {
    let _late = LATE.lock();
    #[cfg(debug_assertions)]
    drop(LATE.lock());
}

fn source_with_interrupts() {
    drop(SOURCE.lock());
}

fn source_released_with_interrupts() {
    arch::disable_interrupts();
    let source = SOURCE.lock();
    arch::enable_interrupts();
    drop(source);
}

/// The time has come already, so the thread would not wait.
fn park() {
    let _late = LATE.lock();
    scheduler::park(Block::Until(0));
}

/// No other thread is there, so nothing would switch.
fn switch() {
    let _late = LATE.lock();
    scheduler::yield_now();
}

/// A call of a program keeps a lock.
fn return_to_user() {
    let root = objects::boot_handles().expect("boot handles").root;
    let (mut p, handles) = Proxy::new(&[(root, Rights::READ)]);
    hooks::arm(1, || core::mem::forget(LATE.lock()));
    p.close(*handles.first().expect("one handle"))
        .expect("close");
}

fn lock_in_handler() {
    wait_for_handler();
}

/// The console's lock is held while its text is formatted.
fn lock_in_handler_beside_another() {
    struct Waits;
    impl fmt::Display for Waits {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            wait_for_handler();
            f.write_str("a handler came")
        }
    }
    println!("smp-lock: {}", Waits);
}

/// Returns after the next handler, at the latest that of the timer.
fn wait_for_handler() {
    IS_ARMED.store(true, Ordering::Relaxed);
    while IS_ARMED.load(Ordering::Relaxed) {
        core::hint::spin_loop();
    }
}
