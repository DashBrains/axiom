use super::*;

#[test]
fn reserves_both_payers_and_sums_their_shared_ancestors() {
    let [root, branch, left, right] = [JobId::ROOT, JobId(1), JobId(2), JobId(3)];
    let mut batch = Batch::new();
    assert!(batch.add(
        &[root, branch, left],
        Usage {
            memory: 37,
            pinned: 5
        }
    ));
    assert!(batch.add(
        &[root, branch, right],
        Usage {
            memory: 13,
            pinned: 7
        }
    ));
    let mut ledger = Ledger::<4>::new();

    let reservation = ledger.reserve(batch).unwrap();
    for job in [root, branch] {
        assert_eq!(
            ledger.totals(job).unwrap().reserved,
            Usage {
                memory: 50,
                pinned: 12
            }
        );
    }
    assert_eq!(ledger.totals(left).unwrap().reserved.memory, 37);
    assert_eq!(ledger.totals(right).unwrap().reserved.memory, 13);
    let charge = ledger.commit(reservation);
    assert_eq!(ledger.totals(root).unwrap().committed.memory, 50);
    assert_eq!(ledger.totals(root).unwrap().reserved, Usage::ZERO);
    ledger.give_back(charge);
    assert_eq!(ledger.0, [Totals::EMPTY; 4]);
}

#[test]
fn invalid_paths_and_overflow_leave_the_batch_intact() {
    let root = JobId::ROOT;
    let jobs = core::array::from_fn::<_, 9, _>(JobId);
    let valid = &jobs[..8];
    let mut batch = Batch::<9>::new();
    assert!(batch.add(valid, Usage::memory(usize::MAX)));
    assert!(!batch.add(
        &[root, JobId(9)],
        Usage {
            memory: 0,
            pinned: 1
        }
    ));
    assert!(!batch.add(
        &[root, JobId(1), root],
        Usage {
            memory: 0,
            pinned: 1
        }
    ));
    assert!(!batch.add(
        &jobs,
        Usage {
            memory: 0,
            pinned: 1
        }
    ));
    assert!(!batch.add(
        &[JobId(1)],
        Usage {
            memory: 0,
            pinned: 1
        }
    ));
    assert!(!batch.add(valid, Usage::memory(1)));

    let mut ledger = Ledger::new();
    let reservation = ledger.reserve(batch).unwrap();
    for &job in valid {
        assert_eq!(
            ledger.totals(job).unwrap().reserved,
            Usage::memory(usize::MAX)
        );
    }
    assert_eq!(ledger.totals(JobId(8)), Some(Totals::EMPTY));
    ledger.cancel(reservation);
    assert_eq!(ledger.0, [Totals::EMPTY; 9]);
}

#[test]
fn overflow_of_reserved_and_committed_is_atomic() {
    let mut ledger = Ledger::new();
    let reservation = ledger
        .reserve(Batch::root(Usage {
            memory: 1,
            pinned: usize::MAX,
        }))
        .unwrap();
    let charge = ledger.commit(reservation);
    assert!(
        ledger
            .reserve(Batch::root(Usage {
                memory: 3,
                pinned: 1
            }))
            .is_none()
    );

    let reservation = ledger.reserve(Batch::root(Usage::memory(3))).unwrap();
    assert_eq!(
        ledger.0,
        [Totals {
            reserved: Usage::memory(3),
            committed: Usage {
                memory: 1,
                pinned: usize::MAX
            },
        }]
    );
    ledger.cancel(reservation);
    ledger.give_back(charge);
    assert_eq!(ledger.0, [Totals::EMPTY]);
}
