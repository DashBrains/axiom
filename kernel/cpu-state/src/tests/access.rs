//! Requests and answers, one after the other and on real threads.

use std::cell::Cell;
use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;

use super::cpu;
use crate::{Confirmations, CpuIndex, RootOn};

const ROOT: u64 = 0x1000;
const OTHER: u64 = 0x2000;

fn on(index: usize, root: u64) -> RootOn {
    RootOn {
        cpu: cpu(index),
        root,
    }
}

fn ask(all: &Confirmations, own: usize, root: u64) -> (crate::Request, Vec<usize>) {
    let mut nudged = Vec::new();
    let request = all.ask(on(own, root), |cpu| nudged.push(cpu.get()));
    (request, nudged)
}

fn waited_for(all: &Confirmations, request: crate::Request) -> Vec<usize> {
    all.waited_for(request).map(CpuIndex::get).collect()
}

#[test]
fn only_a_cpu_that_can_use_the_root_is_asked() {
    let all = Confirmations::new();
    all.load_root(on(0, ROOT), || ());
    all.load_root(on(1, ROOT), || ());
    all.load_root(on(2, OTHER), || ());

    let (request, nudged) = ask(&all, 0, ROOT);
    assert_eq!(nudged, [1]);
    assert_eq!(waited_for(&all, request), [1]);
    all.answer(cpu(2), || panic!("nobody has asked this CPU"));
    all.answer(cpu(1), || ());
    assert_eq!(waited_for(&all, request), []);
}

/// Both roots count from the store of the new one until the old one is out of use.
#[test]
fn a_cpu_counts_for_both_roots_while_it_loads() {
    let all = Confirmations::new();
    all.load_root(on(1, ROOT), || ());
    all.load_root(on(1, OTHER), || {
        assert_eq!(ask(&all, 0, ROOT).1, [1]);
        assert_eq!(ask(&all, 0, OTHER).1, [1]);
        assert!(all.is_used(ROOT) && all.is_used(OTHER));
    });
    assert!(!all.is_used(ROOT) && all.is_used(OTHER));
    assert_eq!(ask(&all, 0, ROOT).1, []);
}

#[test]
fn one_answer_confirms_all_requests_before_it() {
    let all = Confirmations::new();
    all.load_root(on(3, ROOT), || ());
    let first = ask(&all, 0, ROOT).0;
    let second = ask(&all, 1, ROOT).0;
    let drops = Cell::new(0);
    all.answer(cpu(3), || drops.set(drops.get() + 1));
    all.answer(cpu(3), || drops.set(drops.get() + 1));
    assert_eq!(drops.get(), 1);
    assert_eq!(waited_for(&all, first), []);
    assert_eq!(waited_for(&all, second), []);

    let third = ask(&all, 0, ROOT).0;
    assert_eq!(waited_for(&all, third), [3]);
}

/// A nudge interrupts an answer after it has read the number. The inner answer confirms
/// the new request, and the outer one does not take that back.
#[test]
fn an_answer_inside_another_one_stays() {
    let all = Confirmations::new();
    all.load_root(on(1, ROOT), || ());
    let first = ask(&all, 0, ROOT).0;
    let second = Cell::new(first);
    all.answer(cpu(1), || {
        second.set(ask(&all, 0, ROOT).0);
        all.answer(cpu(1), || ());
    });
    assert_eq!(waited_for(&all, second.get()), []);
    assert!(all.has_confirmed_all(cpu(1)));
}

/// An answer confirms only what was asked before it dropped its translations.
#[test]
fn a_request_during_an_answer_needs_another_one() {
    let all = Confirmations::new();
    all.load_root(on(1, ROOT), || ());
    let first = ask(&all, 0, ROOT).0;
    let second = Cell::new(first);
    all.answer(cpu(1), || second.set(ask(&all, 0, ROOT).0));
    assert_eq!(waited_for(&all, first), []);
    assert_eq!(waited_for(&all, second.get()), [1]);
}

/// One CPU loads one root after another, and another CPU looks for the root that is in
/// use. It finds it at each moment, also between the last two stores.
#[test]
fn a_root_in_use_is_always_found() {
    const ROOTS: u64 = 200_000;
    let all = Confirmations::new();
    let in_use = AtomicU64::new(0);
    let missed = thread::scope(|scope| {
        scope.spawn(|| {
            for root in 1..=ROOTS {
                all.load_root(on(0, root), || in_use.store(root, Ordering::SeqCst));
            }
        });

        let mut missed = 0;
        loop {
            let root = in_use.load(Ordering::SeqCst);
            let is_found = all.is_used(root);
            // Otherwise the CPU has left the root meanwhile.
            let is_same = in_use.load(Ordering::SeqCst) == root;
            if root != 0 && is_same && !is_found {
                missed += 1;
            }
            if root == ROOTS {
                return missed;
            }
        }
    });
    assert_eq!(missed, 0);
}

/// Four CPUs ask each other, and answer while they wait. An entry with the number of the
/// round stands for the translations. At the end all numbers agree.
#[test]
fn the_numbers_agree_at_the_end() {
    const CPUS: usize = 4;
    const ROUNDS: u64 = 500;
    let all = Confirmations::new();
    let entry = AtomicU64::new(0);
    let kept = [const { AtomicU64::new(0) }; CPUS];
    // A panic in one thread would leave the others waiting for its answer.
    let old = AtomicUsize::new(0);
    let start = Barrier::new(CPUS);

    let answer = |own: usize| {
        all.answer(cpu(own), || {
            kept[own].store(entry.load(Ordering::Acquire), Ordering::Release);
        });
    };
    let run = |own: usize| {
        all.load_root(on(own, ROOT), || ());
        start.wait();
        for _ in 0..ROUNDS {
            let number = entry.fetch_add(1, Ordering::AcqRel) + 1;
            let (request, asked) = ask(&all, own, ROOT);
            while all.waited_for(request).next().is_some() {
                answer(own);
                thread::yield_now();
            }
            // A CPU that has finished uses the other root, and nobody asks it.
            let is_old = |&&other: &&usize| kept[other].load(Ordering::Acquire) < number;
            old.fetch_add(asked.iter().filter(is_old).count(), Ordering::Relaxed);
        }
        all.load_root(on(own, OTHER), || ());
        // The others can still wait for this CPU.
        while all.is_used(ROOT) {
            answer(own);
            thread::yield_now();
        }
        answer(own);
    };
    thread::scope(|scope| {
        for own in 0..CPUS {
            let run = &run;
            scope.spawn(move || run(own));
        }
    });

    assert_eq!(old.into_inner(), 0, "a CPU confirmed and kept old access");
    assert!((0..CPUS).all(|own| all.has_confirmed_all(cpu(own))));
    assert!(!all.is_used(ROOT) && all.is_used(OTHER));
}
