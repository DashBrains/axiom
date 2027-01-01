use super::*;

struct Tree<const N: usize> {
    parents: [Option<usize>; N],
    totals: [Totals; N],
}

impl<const N: usize> Tree<N> {
    const fn new(parents: [Option<usize>; N]) -> Self {
        Self {
            parents,
            totals: [Totals::EMPTY; N],
        }
    }
}

impl<const N: usize> JobStore for Tree<N> {
    type Id = usize;

    fn parent(&self, job: usize) -> Option<Option<usize>> {
        self.parents.get(job).copied()
    }

    fn totals(&mut self, job: usize) -> Option<&mut Totals> {
        self.totals.get_mut(job)
    }
}

#[test]
fn shared_ancestors_reserve_the_sum_then_owners_release_separately() {
    let mut tree = Tree::new([None, Some(0), Some(1), Some(1)]);
    let left = Usage {
        memory: 37,
        pinned: 5,
    };
    let right = Usage {
        memory: 13,
        pinned: 7,
    };
    let sum = Usage {
        memory: 50,
        pinned: 12,
    };
    let reserved = reserve(&mut tree, [Request::new(2, left), Request::new(3, right)]).unwrap();
    assert_eq!(tree.totals.map(|job| job.reserved), [sum, sum, left, right]);

    let [left_charge, right_charge] = reserved.commit(&mut tree);
    assert_eq!(tree.totals.map(|job| job.reserved), [Usage::ZERO; 4]);
    assert_eq!(
        tree.totals.map(|job| job.committed),
        [sum, sum, left, right]
    );
    left_charge.give_back(&mut tree);
    assert_eq!(
        tree.totals.map(|job| job.committed),
        [right, right, Usage::ZERO, right]
    );
    right_charge.give_back(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 4]);
}

#[test]
fn an_eight_level_charge_and_cancel_visit_the_whole_path() {
    let mut tree = Tree::new([
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(4),
        Some(5),
        Some(6),
    ]);
    let bytes = Usage::memory(40);
    let reserved = Request::new(7, bytes).reserve(&mut tree).unwrap();
    assert_eq!(tree.totals.map(|job| job.reserved), [bytes; 8]);
    reserved.cancel(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 8]);

    let reserved = Request::new(7, bytes).reserve(&mut tree).unwrap();
    let [charge] = reserved.commit(&mut tree);
    assert_eq!(tree.totals.map(|job| job.committed), [bytes; 8]);
    charge.give_back(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 8]);
}

#[test]
fn missing_long_and_cyclic_paths_leave_usage_intact() {
    let mut tree = Tree::new([
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(4),
        Some(5),
        Some(6),
        Some(7),
        Some(9),
    ]);
    for payer in [8, 9, 10] {
        let requests = [
            Request::new(0, Usage::memory(1)),
            Request::new(payer, Usage::memory(1)),
        ];
        assert!(reserve(&mut tree, requests).is_none());
        assert_eq!(tree.totals, [Totals::EMPTY; 10]);
    }
}

#[test]
fn overflow_at_a_shared_ancestor_leaves_every_job_unchanged() {
    let mut tree = Tree::new([None, Some(0), Some(0)]);
    let existing = Usage {
        memory: 1,
        pinned: usize::MAX - 1,
    };
    let reserved = Request::new(0, existing).reserve(&mut tree).unwrap();
    let [old] = reserved.commit(&mut tree);
    let baseline = tree.totals;
    let added = Usage {
        memory: 32,
        pinned: 1,
    };
    assert!(reserve(&mut tree, [Request::new(1, added), Request::new(2, added)]).is_none());
    assert_eq!(tree.totals, baseline);
    old.give_back(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 3]);
}

#[test]
fn partial_refunds_and_merges_keep_the_remaining_charge_at_each_ancestor() {
    let mut tree = Tree::new([None, Some(0)]);
    let mut reserved = Request::new(1, Usage::memory(40))
        .reserve(&mut tree)
        .unwrap();
    reserved.cancel_part(Usage::memory(10), &mut tree);
    assert_eq!(tree.totals.map(|job| job.reserved), [Usage::memory(30); 2]);

    let mut charge = reserved.commit_part(Usage::memory(12), &mut tree);
    assert_eq!(tree.totals.map(|job| job.reserved), [Usage::memory(18); 2]);
    assert_eq!(tree.totals.map(|job| job.committed), [Usage::memory(12); 2]);

    let [rest] = reserved.commit(&mut tree);
    charge.merge(rest);
    let [extra] = Request::new(1, Usage::memory(20))
        .reserve(&mut tree)
        .unwrap()
        .commit(&mut tree);
    charge.merge(extra);
    charge.give_back_part(Usage::memory(5), &mut tree);
    assert_eq!(tree.totals.map(|job| job.committed), [Usage::memory(45); 2]);

    charge.give_back(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 2]);
}

#[test]
fn pinned_usage_reserves_commits_and_returns() {
    let mut tree = Tree::new([None, Some(0)]);
    let pin = Usage::pinned(4096 * 16);
    let reserved = Request::new(1, pin).reserve(&mut tree).unwrap();
    assert_eq!(tree.totals.map(|job| job.reserved), [pin; 2]);

    let [charge] = reserved.commit(&mut tree);
    assert_eq!(tree.totals.map(|job| job.reserved), [Usage::ZERO; 2]);
    assert_eq!(tree.totals.map(|job| job.committed), [pin; 2]);
    assert_eq!(charge.usage(), pin);

    charge.give_back(&mut tree);
    assert_eq!(tree.totals, [Totals::EMPTY; 2]);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "dropped a reservation with outstanding usage")]
fn a_leaked_reservation_panics() {
    let mut tree = Tree::new([None]);
    let reservation = Request::new(0, Usage::memory(1))
        .reserve(&mut tree)
        .unwrap();
    drop(reservation);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "dropped a committed charge with outstanding usage")]
fn a_leaked_charge_panics() {
    let mut tree = Tree::new([None]);
    let reservation = Request::new(0, Usage::memory(1))
        .reserve(&mut tree)
        .unwrap();
    let [charge] = reservation.commit(&mut tree);
    drop(charge);
}

#[cfg(not(debug_assertions))]
#[test]
fn release_tokens_have_no_drop_glue() {
    assert!(!core::mem::needs_drop::<Reserved<(), 1>>());
    assert!(!core::mem::needs_drop::<Committed<()>>());
}
