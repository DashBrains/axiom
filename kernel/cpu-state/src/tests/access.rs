//! Requests and answers, one after the other and on real threads.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::thread;

use super::cpu;
use crate::{Confirmations, CpuIndex, RootOn};

const ROOT: u64 = 0x1000;
const OTHER: u64 = 0x2000;

thread_local! {
    static AFTER_ROOT: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// Called after each read and each store of a root.
pub(crate) fn after_root() {
    // The hook is out of its place while it runs, so it can use the roots itself.
    let Some(mut hook) = AFTER_ROOT.take() else {
        return;
    };
    hook();
    AFTER_ROOT.set(Some(hook));
}

/// Runs `work`, with `hook` after each root that this thread reads or stores in it.
fn after_each_root<R>(hook: impl FnMut() + 'static, work: impl FnOnce() -> R) -> R {
    AFTER_ROOT.set(Some(Box::new(hook)));
    let result = work();
    AFTER_ROOT.set(None);
    result
}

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
fn a_question_about_one_cpu_does_not_see_the_others() {
    let all = Rc::new(Confirmations::new());
    all.load_root(on(0, ROOT), || ());
    assert!(all.can_use(on(0, ROOT)));
    assert!(!all.can_use(on(1, ROOT)));
    assert!(!all.can_use(on(0, OTHER)));

    let inside = Rc::clone(&all);
    all.load_root(on(1, OTHER), move || {
        assert!(inside.can_use(on(1, OTHER)));
        assert!(!inside.can_use(on(0, OTHER)));
    });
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

/// The CPU loads the new root between any two reads of another CPU, which still finds it.
/// Read the other way round, `has` would show the old root and `loading` nothing.
#[test]
fn a_root_is_found_while_its_load_ends() {
    let all = Confirmations::new();
    all.load_root(on(0, ROOT), || ());
    let (is_loading, loading) = channel();
    let (go_on, may_go_on) = channel();
    let (is_loaded, loaded) = channel();

    let is_found = thread::scope(|scope| {
        let all = &all;
        scope.spawn(move || {
            all.load_root(on(0, OTHER), || {
                is_loading.send(()).expect("the other thread waits");
                // It has gone on already if it needed only one read.
                may_go_on.recv().ok();
            });
            is_loaded.send(()).ok();
        });

        loading.recv().expect("the CPU is about to load the root");
        let mut end = Some((go_on, loaded));
        after_each_root(
            move || {
                if let Some((go_on, loaded)) = end.take() {
                    go_on.send(()).expect("the CPU waits");
                    loaded.recv().expect("the load ends");
                }
            },
            || all.is_used(OTHER),
        )
    });
    assert!(is_found);
}

/// From the start of the load on, each store leaves the new root in one of the two places.
/// The old root is in the other one until the new one is loaded.
#[test]
fn a_root_in_use_is_found_after_each_store() {
    let all = Rc::new(Confirmations::new());
    all.load_root(on(1, ROOT), || ());
    let found = Rc::new(RefCell::new(Vec::new()));
    let look = {
        let (all, found) = (Rc::clone(&all), Rc::clone(&found));
        move || {
            let roots = (all.is_used(ROOT), all.is_used(OTHER));
            found.borrow_mut().push(roots);
        }
    };
    after_each_root(look, || all.load_root(on(1, OTHER), || ()));
    assert_eq!(
        *found.borrow(),
        [(true, true), (false, true), (false, true)]
    );
}

/// A later request overtakes an earlier one, which must not take its number back.
#[test]
fn a_request_inside_another_one_stays() {
    let all = Confirmations::new();
    for index in 1..=2 {
        all.load_root(on(index, ROOT), || ());
    }
    let mut later = None;
    let first = all.ask(on(0, ROOT), |cpu| {
        if cpu.get() == 1 {
            later = Some(ask(&all, 3, ROOT).0);
        }
    });
    // The number of CPU 2 is raised by the later request first.
    for index in 1..=2 {
        all.answer(cpu(index), || ());
    }
    assert_eq!(waited_for(&all, first), []);
    assert_eq!(waited_for(&all, later.expect("CPU 1 is nudged")), []);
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

#[test]
#[should_panic(expected = "no root")]
fn the_address_0_is_not_loaded() {
    Confirmations::new().load_root(on(1, 0), || ());
}

#[test]
#[should_panic(expected = "no root")]
fn nobody_asks_for_the_address_0() {
    let (_, nudged) = ask(&Confirmations::new(), 1, 0);
    assert!(nudged.is_empty());
}

/// Every CPU that has no root yet would seem to use it.
#[test]
#[should_panic(expected = "no root")]
fn the_address_0_is_not_in_use() {
    assert!(!Confirmations::new().is_used(0));
}
