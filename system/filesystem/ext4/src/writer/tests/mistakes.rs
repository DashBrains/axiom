//! Plants each known mistake. A test that lets one pass is worth nothing.

use alloc::string::String;
use alloc::vec::Vec;

use super::cuts::Plan;
use super::directed::{
    a_log_never_moves_the_journal, a_torn_orphan_block_is_replayed,
    the_counter_is_renewed_at_any_cut, the_last_counter_ends_a_mount,
    wrong_totals_are_corrected_at_any_cut,
};
use super::directories;
use super::faults::{one_fault_anywhere, one_fault_in_writes};
use super::foreign::dirty_disks_are_refused;
use super::orphans::{cleanup_at_start_zero, short_orphans};
use super::recovery::{Checker, Depth};
use super::scans::{no_directory_goes_below_itself, scans_end_in_time};
use super::simulation::short_mix;
use super::std::panic::{AssertUnwindSafe, catch_unwind};
use super::std::{eprintln, thread};
use super::writes::{Part, part};
use crate::mistake::{Mistake, with};

type Scenario = fn() -> Result<(), String>;

fn mix() -> Result<(), String> {
    short_mix("list-4k", 61).and_then(|()| short_mix("file-1k", 62))
}

fn faults() -> Result<(), String> {
    one_fault_anywhere("list-4k").map(drop)
}

fn write_faults() -> Result<(), String> {
    one_fault_in_writes("list-4k").map(drop)
}

fn foreign() -> Result<(), String> {
    dirty_disks_are_refused("file-1k")
}

fn orphans() -> Result<(), String> {
    short_orphans("file-1k")
}

fn orphan_list() -> Result<(), String> {
    short_orphans("list-1k")
}

fn edges() -> Result<(), String> {
    part(Part::Edges)
}

fn holes() -> Result<(), String> {
    part(Part::Holes)
}

fn data_syncs() -> Result<(), String> {
    part(Part::DataSyncs)
}

fn rewriting() -> Result<(), String> {
    part(Part::Rewriting)
}

fn full() -> Result<(), String> {
    part(Part::Full)
}

fn groups() -> Result<(), String> {
    part(Part::Groups)
}

fn hidden() -> Result<(), String> {
    part(Part::Hidden)
}

fn files() -> Result<(), String> {
    directories::part(directories::Part::Files)
}

fn renames() -> Result<(), String> {
    directories::part(directories::Part::Renames)
}

fn full_names() -> Result<(), String> {
    directories::part(directories::Part::Full)
}

fn indexed() -> Result<(), String> {
    directories::part(directories::Part::Indexed)
}

fn start_zero() -> Result<(), String> {
    let trace = cleanup_at_start_zero("file-1k");

    Checker::new(&trace, Depth::Flat)
        .all(Plan::full(20, 99))
        .map(drop)
}

/// Each mistake, with the scenario that must find it.
const MISTAKES: [(Mistake, Scenario); 91] = [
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
    (Mistake::WorkAtStartZero, start_zero),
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
    (Mistake::UseDataBeforeCommit, orphans),
    (Mistake::UseMetadataBeforeCheckpoint, orphans),
    (Mistake::NoDescriptorChecksum, orphans),
    (Mistake::NoBitmapChecksum, orphans),
    (Mistake::NoNodeChecksum, orphans),
    (Mistake::NoOrphanChecksum, orphans),
    (Mistake::KeepGroupCount, orphans),
    (Mistake::KeepDirectoryCount, orphans),
    (Mistake::KeepInodeBlocks, orphans),
    (Mistake::FreeSharedAttributes, orphans),
    (Mistake::SecondOrphanEntry, orphans),
    (Mistake::OrphanLeavesEarly, orphans),
    (Mistake::ClearFlagsWithOrphans, orphans),
    // A list has its entries in the inodes and the superblock.
    (Mistake::SecondOrphanEntry, orphan_list),
    (Mistake::OrphanLeavesEarly, orphan_list),
    (Mistake::ClearFlagsWithOrphans, orphan_list),
    (Mistake::FreeKeptBlocks, orphans),
    (Mistake::KeepExtentLength, orphans),
    (Mistake::ForgetUnwritten, orphans),
    (Mistake::RoundSizeDown, orphans),
    (Mistake::KeepGroupCountOfTaken, holes),
    (Mistake::ConvertWholeExtent, holes),
    (Mistake::NoNewNodeChecksum, holes),
    (Mistake::DirtyNewBlock, holes),
    (Mistake::KeepBlocksOfNew, holes),
    (Mistake::DataAfterCommit, holes),
    (Mistake::KeepOldTail, edges),
    (Mistake::KeepBlockAtEnd, hidden),
    (Mistake::KeepBlockForNode, hidden),
    (Mistake::ForgetShortTail, edges),
    (Mistake::ZeroTailEarly, edges),
    (Mistake::WriteTailEarly, edges),
    (Mistake::FillTailEarly, edges),
    (Mistake::GrowWhileShortening, edges),
    (Mistake::DataSyncForgetsGrowth, data_syncs),
    (Mistake::DataSyncForgetsHole, data_syncs),
    (Mistake::DataSyncForgetsConversion, data_syncs),
    (Mistake::SyncWithoutFlush, data_syncs),
    (Mistake::UseDataBeforeCommit, rewriting),
    (Mistake::UseMetadataBeforeCheckpoint, full),
    (Mistake::ReadLostData, write_faults),
    (Mistake::KeepHighKey, full),
    (Mistake::NoSpaceAtOnce, full),
    (Mistake::KeepUninitialized, groups),
    (Mistake::KeepUnusedInodes, groups),
    (Mistake::ForgetFlexibleGroup, groups),
    (Mistake::WrongEntryType, files),
    (Mistake::NoLeafChecksum, files),
    (Mistake::KeepLinksOfFile, files),
    (Mistake::KeepLinksOfParent, files),
    (Mistake::TargetAfterCommit, files),
    (Mistake::DirtyLinkTarget, files),
    (Mistake::UseDataBeforeCommit, full_names),
    (Mistake::UseMetadataBeforeCheckpoint, full_names),
    (Mistake::KeepDirectoryCount, files),
    (Mistake::KeepParent, renames),
    (Mistake::RenameKeepsOldName, renames),
    (Mistake::ForgetReplacedFile, renames),
    (Mistake::NoIndexChecksum, indexed),
    (Mistake::KeepIndexFlag, indexed),
    (Mistake::KeepScans, scans_end_in_time),
    (Mistake::KeepAncestry, scans_end_in_time),
    (Mistake::IgnoreAncestry, no_directory_goes_below_itself),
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
    for scenario in [
        mix as Scenario,
        foreign,
        orphans,
        orphan_list,
        start_zero,
        edges,
        holes,
        data_syncs,
        rewriting,
        full,
        groups,
        hidden,
        files,
        renames,
        full_names,
        indexed,
        scans_end_in_time,
        no_directory_goes_below_itself,
    ] {
        scenario().unwrap();
    }
}
