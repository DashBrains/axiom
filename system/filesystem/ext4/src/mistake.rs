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
    /// Gives bytes of a file although earlier writes may be lost.
    ReadLostData,
    /// Leaves taken blocks in the free count of their group.
    KeepGroupCountOfTaken,
    /// Leaves the flag of a bitmap that is valid now.
    KeepUninitialized,
    /// Leaves a new inode in the unused part of its table.
    KeepUnusedInodes,
    /// Takes blocks for free that hold the bitmaps and tables of other groups.
    ForgetFlexibleGroup,
    /// Marks all of an unwritten extent as written.
    ConvertWholeExtent,
    /// Leaves a higher key in the parent of a node with a new first block.
    KeepHighKey,
    NoNewNodeChecksum,
    /// Leaves new blocks out of the count in the inode.
    KeepBlocksOfNew,
    /// Commits the new size and extents before the data is written.
    DataAfterCommit,
    /// Leaves old bytes behind the old end when a file grows.
    KeepOldTail,
    /// The same for a whole block that starts exactly at the old end.
    KeepBlockAtEnd,
    /// Adds an extent in front of the end, but keeps such a block.
    KeepBlockForNode,
    /// Does not note that a shortening ends inside a block.
    ForgetShortTail,
    /// Writes zeros behind an end that is not durable yet.
    ZeroTailEarly,
    /// Writes data behind such an end.
    WriteTailEarly,
    /// The same, only for data that ends exactly with the block.
    FillTailEarly,
    /// Leaves the old bytes of a new block around the data.
    DirtyNewBlock,
    /// Makes a file longer while blocks behind its old end still go.
    GrowWhileShortening,
    /// Does not free waiting blocks when no other is left.
    NoSpaceAtOnce,
    DataSyncForgetsGrowth,
    DataSyncForgetsHole,
    DataSyncForgetsConversion,
    /// Does not flush data that was written in place.
    SyncWithoutFlush,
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
