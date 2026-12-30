//! Plants each known mistake. A test that lets one pass is worth nothing.

use alloc::string::String;
use alloc::vec::Vec;

use super::directed::{
    a_log_never_moves_the_journal, a_torn_orphan_block_is_replayed,
    the_counter_is_renewed_at_any_cut, the_last_counter_ends_a_mount,
    wrong_totals_are_corrected_at_any_cut,
};
use super::faults::one_fault_anywhere;
use super::foreign::dirty_disks_are_refused;
use super::simulation::short_mix;
use super::std::panic::{AssertUnwindSafe, catch_unwind};
use super::std::{eprintln, thread};
use crate::mistake::{Mistake, with};

type Scenario = fn() -> Result<(), String>;

fn mix() -> Result<(), String> {
    short_mix("list-4k", 61).and_then(|()| short_mix("file-1k", 62))
}

fn faults() -> Result<(), String> {
    one_fault_anywhere("list-4k").map(drop)
}

fn foreign() -> Result<(), String> {
    dirty_disks_are_refused("file-1k")
}

/// Each mistake, with the scenario that must find it.
const MISTAKES: [(Mistake, Scenario); 27] = [
    (Mistake::NoFlushBeforeCommit, mix),
    (Mistake::NoFlushAfterCommit, mix),
    (Mistake::NoFlushAfterHomes, mix),
    (Mistake::NoFlushAfterHeader, mix),
    (Mistake::EmptyLogFirst, mix),
    (Mistake::KeepUuid, mix),
    (
        Mistake::RenewBeforeReplay,
        the_counter_is_renewed_at_any_cut,
    ),
    (Mistake::WrapCounter, the_last_counter_ends_a_mount),
    (Mistake::StartAfterRepair, mix),
    (Mistake::StateBitIsClean, foreign),
    (Mistake::WeakMark, foreign),
    (Mistake::StaleMark, mix),
    (Mistake::NoCommitWord, foreign),
    (Mistake::FlagTransactionIsNext, foreign),
    (Mistake::OrphanFlagIsIdentity, mix),
    (Mistake::SuperblockWithoutCopy, mix),
    (Mistake::WorkAtStartZero, mix),
    (Mistake::OrphanBlockAtHome, a_torn_orphan_block_is_replayed),
    (Mistake::LogMovesJournal, a_log_never_moves_the_journal),
    (Mistake::IgnoreOrder, mix),
    (Mistake::IgnoreEscapes, mix),
    (Mistake::IgnoreCommitChecksum, mix),
    (Mistake::KeepTotals, wrong_totals_are_corrected_at_any_cut),
    (Mistake::NoInodeChecksum, mix),
    (Mistake::NoSuperblockChecksum, mix),
    (Mistake::RetryFlush, faults),
    (Mistake::IgnoreLostWrites, faults),
];

/// What the scenario says with the mistake, or `None` if it passes.
fn found(mistake: Mistake, scenario: Scenario) -> Option<String> {
    with(mistake, || match catch_unwind(AssertUnwindSafe(scenario)) {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(panic) => Some(
            panic
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "a panic".into()),
        ),
    })
}

#[test]
fn every_planted_mistake_is_found() {
    let missed: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = MISTAKES
            .chunks(MISTAKES.len().div_ceil(4))
            .map(|part| {
                scope.spawn(move || {
                    let mut missed = Vec::new();
                    for &(mistake, scenario) in part {
                        match found(mistake, scenario) {
                            Some(error) => eprintln!("{mistake:?}: {error}"),
                            None => missed.push(mistake),
                        }
                    }
                    missed
                })
            })
            .collect();

        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect()
    });
    assert_eq!(missed, []);
}

#[test]
fn the_scenarios_pass_without_a_mistake() {
    for scenario in [mix as Scenario, foreign] {
        scenario().unwrap();
    }
}
