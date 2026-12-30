use alloc::vec::Vec;

use crate::cache::Budget;
use crate::inode::Names;
use crate::mistake::{Mistake, planted};
use crate::volume::InodeQuery;
use crate::{Inode, InodeId, Timestamp, Volume};

use super::device::{BlockWrite, Live};
use super::edit::RecordEdit;
use super::log::Log;
use super::metadata::check_time;
use super::orphans::Orphans;
use super::space::Space;
use super::{Cause, SetMetadata, WriteError};

/// Names one file of one mount. Every call reads the inode again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Handle {
    pub(super) mount: u64,
    pub(super) id: InodeId,
}

/// Which changes a sync must make durable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    /// Every earlier change of the volume.
    All,
    /// File data and what is needed to read it. Changed times can stay behind.
    Data,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Sync {
    pub(crate) scope: Scope,
    pub(crate) now: Timestamp,
}

/// Sizes and free counts, with the changes that are not durable yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VolumeStats {
    pub(crate) block_size: u32,
    pub(crate) blocks: u64,
    pub(crate) free_blocks: u64,
    /// Free blocks that an ordinary call leaves.
    pub(crate) reserved_blocks: u64,
    pub(crate) inodes: u32,
    pub(crate) free_inodes: u32,
}

/// Whether work is left that needs another call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Progress {
    More,
    Done,
}

/// What a sync would make durable, and what an unmount would leave behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Waiting {
    /// Metadata blocks that no commit block in the log covers.
    pub(crate) changes: usize,
    /// Files whose shortening or removal has not ended.
    pub(crate) orphans: usize,
    pub(crate) frozen: Option<Cause>,
}

/// An ext4 volume that takes changes. Only [`Self::unmount`] leaves it clean.
/// After any other end, the next mount for writing recovers it.
pub(crate) struct WritableVolume<D> {
    pub(super) reader: Volume<Live<D>>,
    pub(super) log: Log,
    pub(super) space: Space,
    pub(super) orphans: Orphans,
    /// Groups in one flexible group.
    pub(super) per_flex: u32,
    /// Free blocks that an ordinary call leaves.
    pub(super) reserved_blocks: u64,
    /// The extra size of a new inode.
    pub(super) new_extra: u16,
    /// The block with the pointers of the resize inode, or 0.
    pub(super) resize: u64,
    pub(super) root: InodeId,
    /// The running transaction holds more than changed times.
    pub(super) data_waits: bool,
    /// The running transaction makes a file end inside a block. Until it is
    /// durable, nothing may change behind such an end on the disk.
    pub(super) tail_waits: bool,
    /// One block for a bitmap, a node, or a block of a file.
    pub(super) scratch: Vec<u8>,
    /// The most metadata visits of one write.
    #[cfg(test)]
    pub(super) most_visits: u8,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// The root directory. A mount checks it.
    pub(crate) fn root(&self) -> Handle {
        Handle {
            mount: self.reader.mount,
            id: self.root,
        }
    }

    /// Reads the file's metadata with every change, durable or not.
    ///
    /// # Errors
    ///
    /// A handle of another mount or of a file that is gone, an I/O failure, or
    /// invalid metadata. The volume freezes only if earlier writes were lost.
    pub(crate) fn inode(&mut self, file: Handle) -> Result<Inode, WriteError> {
        if file.mount != self.reader.mount {
            return Err(WriteError::WrongVolume);
        }
        let number = file.id.number;
        // Only a file that waits for its removal can be without a name.
        let names = match self.orphans.get(number) {
            Some(orphan) if orphan.is_nameless() => Names::Optional,
            _ => Names::Required,
        };
        let inode = self
            .reader
            .query_inode(InodeQuery { number, names }, &mut Budget::new())
            .map_err(WriteError::from_read)?;
        if inode.id != file.id {
            return Err(WriteError::Stale);
        }

        Ok(inode)
    }

    pub(crate) fn stats(&self) -> VolumeStats {
        let geometry = &self.reader.sb.geometry;
        let totals = self.space.totals();

        VolumeStats {
            block_size: geometry.block_size,
            blocks: geometry.block_count,
            free_blocks: totals.free_blocks,
            reserved_blocks: self.reserved_blocks,
            inodes: geometry.inode_count,
            free_inodes: totals.free_inodes,
        }
    }

    pub(crate) fn waiting(&self) -> Waiting {
        Waiting {
            changes: self.reader.device.changed.running(),
            orphans: self.orphans.len(),
            frozen: self.reader.device.io.frozen(),
        }
    }

    /// Changes mode, owner, and times in one step.
    ///
    /// # Errors
    ///
    /// Nothing changes after an error. Damaged metadata and every failure but
    /// that of a single read freeze the volume.
    pub(crate) fn set_metadata(&mut self, change: SetMetadata) -> Result<Inode, WriteError> {
        self.not_frozen()?;
        change.check()?;
        self.make_room(change.now)?;

        let changed = self.change_inode(&change);
        let inode = self.finish_operation(changed, change.now)?;
        self.data_waits |= !change.only_times();

        Ok(inode)
    }

    /// Makes earlier changes durable. Data that was written in place needs only
    /// the flush.
    ///
    /// # Errors
    ///
    /// After any failure the volume is frozen, and every later sync fails too.
    pub(crate) fn sync(&mut self, sync: Sync) -> Result<(), WriteError> {
        self.not_frozen()?;
        check_time(sync.now)?;
        let commits = match sync.scope {
            Scope::All => true,
            Scope::Data => self.data_waits,
        };
        if commits {
            self.commit(sync.now)?;
        }
        if !planted(Mistake::SyncWithoutFlush) {
            self.reader.device.io.flush()?;
        }

        Ok(())
    }

    pub(super) fn not_frozen(&self) -> Result<(), WriteError> {
        match self.reader.device.io.frozen() {
            Some(cause) => Err(WriteError::ReadOnly(cause)),
            None => Ok(()),
        }
    }

    /// Gives one operation the blocks that it may change and the ranges that it
    /// may free.
    pub(super) fn make_room(&mut self, now: Timestamp) -> Result<(), WriteError> {
        let changed = &self.reader.device.changed;
        if !changed.transaction_has_room() || !changed.memory_has_room() || !self.space.has_room() {
            self.commit(now)?;
        }
        if !self.reader.device.changed.memory_has_room() || !self.space.has_room() {
            self.checkpoint()?;
        }
        if self.log.worn() {
            return Err(WriteError::RemountNeeded);
        }

        Ok(())
    }

    pub(super) fn change_inode(&mut self, change: &SetMetadata) -> Result<Inode, WriteError> {
        let inode = self.inode(change.file)?;
        change.allowed(&inode)?;
        self.reader.edit_inode(RecordEdit {
            inode: &inode,
            apply: |record: &mut [u8]| change.apply(record),
            budget: &mut Budget::new(),
        })?;

        self.inode(change.file)
    }

    /// Adds the operation to the transaction, or drops it.
    pub(super) fn finish_operation<T>(
        &mut self,
        result: Result<T, WriteError>,
        now: Timestamp,
    ) -> Result<T, WriteError> {
        match result {
            Ok(value) => {
                self.reader.device.changed.join();
                self.space.join();
                self.orphans.join();
                Ok(value)
            }
            Err(error) => {
                self.drop_operation();
                if let WriteError::Corrupted(corruption) = error {
                    self.record_damage(Cause::Corrupted(corruption), now)?;
                }
                Err(error)
            }
        }
    }

    /// The cache may have read blocks as the operation had changed them.
    fn drop_operation(&mut self) {
        let Volume { cache, device, .. } = &mut self.reader;
        device.changed.drop_operation(|block| cache.forget(block));
        self.space.drop_operation();
        self.orphans.drop_operation();
    }
}
