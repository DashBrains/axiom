//! The idle steps themselves, with a wake at each point between a look and the halt.

use std::cell::{Cell, RefCell};
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use super::cpu;
use crate::{CpuIndex, IdleMask, Left, MAX_CPUS, Steps};

/// Where the other side acts. CPU 1 idles, looks and halts, and between two of these
/// calls are the changes of its bit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Point {
    AfterLook(usize),
    BeforeLook(usize),
    InHalt(usize),
}

struct Run {
    looks: usize,
    halts: usize,
    left: Left,
    is_empty: bool,
    nudges: Vec<usize>,
}

/// Runs the steps of CPU 1. At `point`, somebody makes a thread ready and wakes one
/// CPU. A halt without a nudge would last for ever, so it panics. Each of the first
/// `others` halts ends for another reason.
fn run(mask: &IdleMask, point: Point, others: usize) -> Run {
    let (looks, halts) = (Cell::new(0), Cell::new(0));
    let is_ready = Cell::new(false);
    let nudges = RefCell::new(Vec::new());
    let act = |here: Point| {
        if here == point {
            is_ready.set(true);
            mask.wake(1, |cpu| nudges.borrow_mut().push(cpu.get()));
        }
    };

    let look = || {
        looks.set(looks.get() + 1);
        act(Point::BeforeLook(looks.get()));
        let found = is_ready.get().then_some(());
        act(Point::AfterLook(looks.get()));
        found
    };
    let halt = || {
        halts.set(halts.get() + 1);
        act(Point::InHalt(halts.get()));
        let is_nudged = nudges.borrow().contains(&1);
        assert!(is_nudged || halts.get() <= others, "a lost wake");
    };
    let ((), left) = mask.wait(cpu(1), Steps { look, halt });
    Run {
        looks: looks.get(),
        halts: halts.get(),
        left,
        is_empty: mask.is_empty(),
        nudges: nudges.into_inner(),
    }
}

#[test]
fn no_wake_is_lost_at_any_point() {
    // The look that finds the work, the halts before it, and whether the bit was taken.
    let cases = [
        (Point::BeforeLook(1), 1, 0, Left::ByItself),
        (Point::AfterLook(1), 2, 0, Left::ByItself),
        (Point::BeforeLook(2), 2, 0, Left::Woken),
        (Point::AfterLook(2), 3, 1, Left::Woken),
        (Point::InHalt(1), 3, 1, Left::Woken),
    ];
    for (point, looks, halts, left) in cases {
        let run = run(&IdleMask::new(), point, 0);
        assert_eq!(
            (run.looks, run.halts, run.left),
            (looks, halts, left),
            "{point:?}"
        );
        assert!(run.is_empty, "{point:?} leaves a bit");
    }
}

/// The bit is taken between the look after a halt and the step that sets it again. The
/// CPU finds the thread and has to pass the wake on.
#[test]
fn a_bit_that_was_taken_before_it_is_set_again_counts() {
    let run = run(&IdleMask::new(), Point::AfterLook(3), 1);
    assert_eq!((run.looks, run.halts), (4, 1));
    assert_eq!((run.left, run.nudges), (Left::Woken, vec![1]));
}

/// A nudge for another reason leaves the bit, and the CPU halts again.
#[test]
fn a_halt_that_ends_for_nothing_starts_over() {
    let run = run(&IdleMask::new(), Point::InHalt(3), 2);
    assert_eq!((run.looks, run.halts), (7, 3));
    assert_eq!((run.left, run.is_empty), (Left::Woken, true));
}

#[test]
fn a_wake_takes_one_cpu_for_each_thread() {
    let mask = IdleMask::new();
    for index in [2, 5, 7] {
        assert!(!mask.set(cpu(index)));
    }
    let wake = |count| {
        let mut nudged = Vec::new();
        mask.wake(count, |cpu| nudged.push(cpu.get()));
        nudged
    };
    assert_eq!(wake(0), []);
    assert_eq!(wake(2), [2, 5]);
    assert_eq!(wake(4), [7]);
    assert_eq!(wake(1), []);
}

/// Work for one CPU does not take its bit.
/// Several wakers choose the same CPU at the same time. Only the one that changes its bit
/// sends a nudge, and the others choose again.
#[test]
fn wakers_at_once_nudge_each_cpu_once() {
    const WAKERS: usize = 4;
    const ROUNDS: usize = 2_000;
    let mask = IdleMask::new();
    let nudges = [const { AtomicUsize::new(0) }; MAX_CPUS];
    // A panic in one thread would leave the others waiting at the barrier.
    let left = AtomicUsize::new(0);
    let step = Barrier::new(WAKERS);
    let wakes = |is_first: bool| {
        for _ in 0..ROUNDS {
            if is_first {
                let set = CpuIndex::all().filter(|&cpu| mask.set(cpu)).count();
                left.fetch_add(set, Ordering::Relaxed);
            }
            step.wait();
            mask.wake(MAX_CPUS / WAKERS, |cpu| {
                nudges[cpu.get()].fetch_add(1, Ordering::Relaxed);
            });
            step.wait();
        }
    };
    thread::scope(|scope| {
        for waker in 0..WAKERS {
            let wakes = &wakes;
            scope.spawn(move || wakes(waker == 0));
        }
    });
    assert_eq!(left.into_inner(), 0, "a bit that no wake has taken");
    assert_eq!(nudges.map(AtomicUsize::into_inner), [ROUNDS; MAX_CPUS]);
}

#[test]
fn a_nudge_for_one_cpu_leaves_its_bit() {
    let mask = IdleMask::new();
    assert!(!mask.needs_nudge(cpu(0)));
    mask.set(cpu(0));
    mask.set(cpu(1));
    assert!(mask.needs_nudge(cpu(0)));
    assert!(mask.contains(cpu(0)) && mask.contains(cpu(1)));
}
