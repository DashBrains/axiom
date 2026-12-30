use alloc::vec::Vec;

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::inode::InodeContext;
use crate::journal::GroupNumbers;
use crate::{Inode, InodeId, Timestamp, Volume};

use super::device::{BlockWrite, Live};
use super::log::Log;
use super::metadata::{check_time, record_mut};
use super::superblock::Totals;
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
    pub(crate) inodes: u32,
    pub(crate) free_inodes: u32,
}

/// What a sync would make durable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Waiting {
    /// Metadata blocks that no commit block in the log covers.
    pub(crate) changes: usize,
    pub(crate) frozen: Option<Cause>,
}

/// An ext4 volume that takes changes. Only [`Self::unmount`] leaves it clean.
/// After any other end, the next mount for writing recovers it.
pub(crate) struct WritableVolume<D> {
    pub(super) reader: Volume<Live<D>>,
    pub(super) log: Log,
    pub(super) groups: Vec<GroupNumbers>,
    pub(super) root: InodeId,
    /// The running transaction holds more than changed times.
    pub(super) data_waits: bool,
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
        let inode = self
            .reader
            .inode(file.id.number)
            .map_err(WriteError::from_inode_read)?;
        if inode.id != file.id {
            return Err(WriteError::Stale);
        }

        Ok(inode)
    }

    pub(crate) fn stats(&self) -> VolumeStats {
        let geometry = &self.reader.sb.geometry;
        let totals = self.totals();

        VolumeStats {
            block_size: geometry.block_size,
            blocks: geometry.block_count,
            free_blocks: totals.free_blocks,
            inodes: geometry.inode_count,
            free_inodes: totals.free_inodes,
        }
    }

    pub(crate) fn waiting(&self) -> Waiting {
        Waiting {
            changes: self.reader.device.changed.running(),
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

    /// Makes earlier changes durable. Only a commit is left to do, because every
    /// other write is followed by a flush.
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

        Ok(())
    }

    /// The sums over all groups. The superblock on the disk can be wrong.
    pub(super) fn totals(&self) -> Totals {
        Totals {
            free_blocks: self
                .groups
                .iter()
                .map(|group| u64::from(group.free_blocks))
                .sum(),
            free_inodes: self.groups.iter().map(|group| group.free_inodes).sum(),
        }
    }

    fn not_frozen(&self) -> Result<(), WriteError> {
        match self.reader.device.io.frozen() {
            Some(cause) => Err(WriteError::ReadOnly(cause)),
            None => Ok(()),
        }
    }

    /// Gives one operation the blocks that it may change.
    pub(super) fn make_room(&mut self, now: Timestamp) -> Result<(), WriteError> {
        let changed = &self.reader.device.changed;
        if !changed.transaction_has_room() || !changed.memory_has_room() {
            self.commit(now)?;
        }
        if !self.reader.device.changed.memory_has_room() {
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

        let location = inode.location;
        let slot = self
            .reader
            .visit(
                Block {
                    physical: location.block,
                    kind: BlockKind::InodeTable,
                },
                &mut Budget::new(),
            )
            .map_err(WriteError::from_inode_read)?;
        let Volume {
            cache,
            device,
            sb,
            mount,
        } = &mut self.reader;
        let geometry = &sb.geometry;
        let current = cache
            .bytes(slot, geometry.block_bytes())
            .map_err(WriteError::from_inode_read)?;
        let block = device.changed.change(location.block, current)?;
        let damaged = WriteError::Corrupted(inode.corrupt());
        let record = record_mut(block, location, geometry.inode_size).ok_or(damaged)?;
        change.apply(record, &inode).ok_or(damaged)?;
        let mut new = Inode::parse(
            record,
            InodeContext {
                mount: *mount,
                number: inode.id.number,
                location,
                sb,
            },
        )
        .map_err(WriteError::from_inode_read)?;
        // Every later read must see the change.
        cache.forget(location.block);
        new.metadata.access_list = inode.metadata.access_list;
        new.metadata.default_access_list = inode.metadata.default_access_list;

        Ok(new)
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
    }
}
