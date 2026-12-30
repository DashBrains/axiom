//! What is free: the numbers of each group, and freed blocks that wait.

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::ops::Range;

use crate::geometry::Geometry;
use crate::journal::GroupNumbers;
use crate::mistake::{Mistake, planted};

use super::WriteError;
use super::superblock::Totals;

/// Ranges that one operation may free.
pub(super) const FREED: usize = 256;
/// Ranges that can wait at one time.
const WAITING: usize = 1024;

/// What a freed block held. This decides how long the block waits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Contents {
    /// Bytes of a file. The block waits until its transaction is durable. Else
    /// new bytes could appear in the old file after a power cut.
    Data,
    /// A block that can have an image in the log. It waits until a checkpoint
    /// empties the log. Else a replay could put the image over new bytes.
    Metadata,
}

/// Freed blocks in a row, all in one group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Freed {
    pub(super) start: u64,
    pub(super) length: u32,
    pub(super) contents: Contents,
}

impl Freed {
    pub(super) fn range(&self) -> Range<u64> {
        self.start..self.start.saturating_add(u64::from(self.length))
    }
}

/// An allocation may take a block that its bitmap marks as free only if
/// [`Self::waits`] does not name it. [`Self::usable`] chooses the group.
pub(super) struct Space {
    /// The free inodes of each group, and its free blocks less those that wait.
    groups: Vec<GroupNumbers>,
    first_data_block: u64,
    blocks_per_group: u64,
    /// Freed by the running operation.
    operation: Vec<Freed>,
    /// The group of the inode that the running operation frees.
    operation_inode: Option<u32>,
    waiting: Vec<Freed>,
}

impl Space {
    pub(super) fn allocate(
        groups: Vec<GroupNumbers>,
        geometry: &Geometry,
    ) -> Result<Self, TryReserveError> {
        let mut operation = Vec::new();
        operation.try_reserve_exact(FREED)?;
        let mut waiting = Vec::new();
        waiting.try_reserve_exact(WAITING)?;

        Ok(Self {
            groups,
            first_data_block: geometry.first_data_block,
            blocks_per_group: geometry.blocks_per_group,
            operation,
            operation_inode: None,
            waiting,
        })
    }

    /// True if another operation can free as much as it may.
    pub(super) fn has_room(&self) -> bool {
        self.waiting.len() + FREED <= WAITING
    }

    /// The number of ranges that wait.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Free blocks of a group that an allocation may take now.
    pub(super) fn usable(&self, group: u32) -> u32 {
        self.groups
            .get(group as usize)
            .map_or(0, |numbers| numbers.free_blocks)
    }

    /// The first part of these blocks that no allocation may take yet,
    /// although their bitmap marks them as free.
    pub(super) fn waits(&self, blocks: &Range<u64>) -> Option<Range<u64>> {
        self.operation
            .iter()
            .chain(&self.waiting)
            .map(Freed::range)
            .filter(|range| range.start < blocks.end && blocks.start < range.end)
            .map(|range| range.start.max(blocks.start)..range.end.min(blocks.end))
            .min_by_key(|range| range.start)
    }

    /// The free counts of the volume with the running operation. A block that
    /// waits is free.
    pub(super) fn totals(&self) -> Totals {
        let usable: u64 = self
            .groups
            .iter()
            .map(|numbers| u64::from(numbers.free_blocks))
            .sum();
        let waiting: u64 = self
            .operation
            .iter()
            .chain(&self.waiting)
            .map(|freed| u64::from(freed.length))
            .sum();
        let inodes: u32 = self.groups.iter().map(|numbers| numbers.free_inodes).sum();

        Totals {
            free_blocks: usable + waiting,
            free_inodes: inodes + u32::from(self.operation_inode.is_some()),
        }
    }

    /// Adds blocks of one group to the operation. Their bitmap changes later,
    /// with all ranges of its group.
    pub(super) fn free(&mut self, freed: Freed) -> Result<(), WriteError> {
        let group = self.group_of(freed.start);
        let joins = self.operation.last().is_some_and(|last| {
            last.contents == freed.contents
                && freed.range().end == last.start
                && self.group_of(last.start) == group
        });
        if joins && let Some(last) = self.operation.last_mut() {
            last.start = freed.start;
            last.length += freed.length;
            return Ok(());
        }
        if self.operation.len() == FREED {
            return Err(WriteError::TooLarge);
        }
        self.operation.push(freed);

        Ok(())
    }

    pub(super) fn free_inode(&mut self, group: u32) {
        self.operation_inode = Some(group);
    }

    /// What the running operation frees.
    pub(super) fn operation(&self) -> &[Freed] {
        &self.operation
    }

    /// The next group after `previous` with a freed block of the operation.
    pub(super) fn next_group(&self, previous: Option<u32>) -> Option<u32> {
        self.operation
            .iter()
            .map(|freed| self.group_of(freed.start))
            .filter(|&group| previous.is_none_or(|previous| group > previous))
            .min()
    }

    /// The group of a block inside the volume. The caller has checked that, or
    /// does so before it uses the group.
    pub(super) fn group_of(&self, block: u64) -> u32 {
        // The number of groups fits 32 bits.
        u32::try_from(block.saturating_sub(self.first_data_block) / self.blocks_per_group)
            .unwrap_or(u32::MAX)
    }

    pub(super) fn join(&mut self) {
        while let Some(freed) = self.operation.pop() {
            let early = match freed.contents {
                Contents::Data => planted(Mistake::UseDataBeforeCommit),
                Contents::Metadata => planted(Mistake::UseMetadataBeforeCheckpoint),
            };
            if early {
                self.settle(freed);
            } else {
                self.waiting.push(freed);
            }
        }
        if let Some(group) = self.operation_inode.take()
            && let Some(numbers) = self.groups.get_mut(group as usize)
        {
            numbers.free_inodes += 1;
        }
    }

    pub(super) fn drop_operation(&mut self) {
        self.operation.clear();
        self.operation_inode = None;
    }

    /// The running transaction is durable, so no recovery needs the old data.
    pub(super) fn committed(&mut self) {
        self.end_wait(|contents| contents == Contents::Data);
    }

    /// The log is empty, so no replay writes an old image.
    pub(super) fn emptied(&mut self) {
        self.end_wait(|_| true);
    }

    fn end_wait(&mut self, ends: impl Fn(Contents) -> bool) {
        let mut index = 0;
        while let Some(&freed) = self.waiting.get(index) {
            if ends(freed.contents) {
                self.waiting.swap_remove(index);
                self.settle(freed);
            } else {
                index += 1;
            }
        }
    }

    fn settle(&mut self, freed: Freed) {
        let group = self.group_of(freed.start);
        if let Some(numbers) = self.groups.get_mut(group as usize) {
            numbers.free_blocks += freed.length;
        }
    }
}
