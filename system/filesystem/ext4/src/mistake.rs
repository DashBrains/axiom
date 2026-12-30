//! Known mistakes that the crash tests plant one at a time. Each must fail a
//! test. Outside the test build no mistake can be planted, and the compiler
//! drops the branches.

/// One wrong way to write or to read the journal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mistake {
    NoFlushBeforeCommit,
    NoFlushAfterCommit,
    NoFlushAfterHomes,
    NoFlushAfterHeader,
    /// Empties the log before the home blocks are written.
    EmptyLogFirst,
    /// Empties the log without a new UUID.
    KeepUuid,
    /// Takes new random bytes before the replay.
    RenewBeforeReplay,
    WrapCounter,
    /// Goes on with start 1 after the repair of a superblock from an unmount.
    StartAfterRepair,
    StateBitIsClean,
    /// Computes the mark over the UUID, start, and sequence alone.
    WeakMark,
    StaleMark,
    NoCommitWord,
    /// Gives the flag transaction the number of the next transaction.
    FlagTransactionIsNext,
    /// Compares `orphan_present` when a superblock is torn.
    OrphanFlagIsIdentity,
    /// Writes the superblock home without a copy in the log.
    SuperblockWithoutCopy,
    /// Goes on after a recovery while the header has start 0.
    WorkAtStartZero,
    OrphanBlockAtHome,
    LogMovesJournal,
    /// Keeps the first image of a block instead of the last.
    IgnoreOrder,
    IgnoreEscapes,
    IgnoreCommitChecksum,
    KeepTotals,
    NoInodeChecksum,
    NoSuperblockChecksum,
    RetryFlush,
    IgnoreLostWrites,
    UseDataBeforeCommit,
    UseMetadataBeforeCheckpoint,
    NoDescriptorChecksum,
    NoBitmapChecksum,
    NoNodeChecksum,
    NoOrphanChecksum,
    KeepGroupCount,
    KeepDirectoryCount,
    KeepInodeBlocks,
    /// Frees an attribute block that other inodes use.
    FreeSharedAttributes,
    /// Gives a file that already waits another entry.
    SecondOrphanEntry,
    /// Removes the entry with the first step of a shortening.
    OrphanLeavesEarly,
    /// Frees all blocks of an extent that keeps some.
    FreeKeptBlocks,
    /// Leaves the old length in an extent that becomes shorter.
    KeepExtentLength,
    /// Marks the rest of an unwritten extent as written.
    ForgetUnwritten,
    /// Frees the block that a new size ends in.
    RoundSizeDown,
    /// Marks the volume as clean at an unmount although files wait.
    ClearFlagsWithOrphans,
}

#[cfg(not(test))]
pub(crate) const fn planted(_: Mistake) -> bool {
    false
}

#[cfg(test)]
pub(crate) use planting::{planted, with};

#[cfg(test)]
mod planting {
    extern crate std;

    use core::cell::Cell;

    use super::Mistake;

    std::thread_local! {
        static PLANTED: Cell<Option<Mistake>> = const { Cell::new(None) };
    }

    pub(crate) fn planted(mistake: Mistake) -> bool {
        PLANTED.get() == Some(mistake)
    }

    /// Runs `test` with the mistake planted on this thread.
    pub(crate) fn with<T>(mistake: Mistake, test: impl FnOnce() -> T) -> T {
        PLANTED.set(Some(mistake));
        let result = test();
        PLANTED.set(None);

        result
    }
}
