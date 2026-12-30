use alloc::vec::Vec;

use crate::cache::Budget;
use crate::directory::{DirectoryQuery, Positions, valid_name};
use crate::inode::Names;
use crate::mistake::{Mistake, planted};
use crate::volume::InodeQuery;
use crate::{
    AttributeAt, AttributePosition, AttributeStep, DirPosition, DirStep, Inode, InodeId,
    InodeNumber, Lookup, Timestamp, Volume,
};

use super::device::{BlockWrite, Live};
use super::edit::RecordEdit;
use super::log::Log;
use super::metadata::check_time;
use super::orphans::Orphans;
use super::scan::Scans;
use super::space::Space;
use super::{Cause, SetMetadata, WriteError};

/// Names one file of one mount. Every call reads the inode again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Handle {
    pub(super) mount: u64,
    pub(super) id: InodeId,
}

impl Handle {
    pub fn id(&self) -> InodeId {
        self.id
    }
}

/// Which changes a sync must make durable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncScope {
    /// Every earlier change of the volume.
    All,
    /// File data and what is needed to read it. Changed times can stay behind.
    Data,
}

/// Sizes and free counts, with the changes that are not durable yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeStats {
    pub block_size: u32,
    pub blocks: u64,
    pub free_blocks: u64,
    /// Free blocks that an ordinary call leaves.
    pub reserved_blocks: u64,
    pub inodes: u32,
    pub free_inodes: u32,
}

/// Whether work is left that needs another call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Progress {
    More,
    Done,
}

/// What a sync would make durable, and what an unmount would leave behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Waiting {
    /// Metadata blocks that no commit block in the log covers.
    pub changes: usize,
    /// Files whose shortening or removal has not ended.
    pub orphans: usize,
    pub frozen: Option<Cause>,
}

/// An ext4 volume that takes changes. Only [`Self::unmount`] leaves it clean.
/// After any other end, the next mount for writing recovers it.
pub struct WritableVolume<D> {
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
    pub(super) scans: Scans,
    /// The running transaction holds more than changed times.
    pub(super) data_waits: bool,
    /// The running transaction makes a file end inside a block. Until it is
    /// durable, nothing may change behind such an end on the disk.
    pub(super) tail_waits: bool,
    /// The block behind whose old end the operation writes zeros. It needs the
    /// bytes in front of that end.
    pub(super) old_tail: Option<u64>,
    /// One block for a bitmap, a node, or a block of a file.
    pub(super) scratch: Vec<u8>,
    /// The most metadata visits of one operation.
    #[cfg(test)]
    pub(super) most_visits: u16,
    /// The group for a new inode, instead of that of its directory.
    #[cfg(test)]
    pub(super) near: Option<u32>,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// The root directory. A mount checks it.
    pub fn root(&self) -> Handle {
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
    pub fn inode(&mut self, file: Handle) -> Result<Inode, WriteError> {
        self.inode_with(file, &mut Budget::new())
    }

    /// Reads an inode with at most four visits.
    pub(super) fn inode_with(
        &mut self,
        file: Handle,
        budget: &mut Budget,
    ) -> Result<Inode, WriteError> {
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
            .query_inode(InodeQuery { number, names }, budget)
            .map_err(WriteError::from_read)?;
        if inode.id != file.id {
            return Err(WriteError::Stale);
        }

        Ok(inode)
    }

    /// The handle of the file that an inode number stands for now. A
    /// [`DirEntry`](crate::DirEntry) has such a number.
    ///
    /// # Errors
    ///
    /// `Stale` for an inode that is free, hidden, or without a name. An I/O
    /// failure or invalid metadata.
    pub fn handle(&mut self, number: InodeNumber) -> Result<Handle, WriteError> {
        if self
            .orphans
            .get(number)
            .is_some_and(|orphan| orphan.is_nameless())
        {
            return Err(WriteError::Stale);
        }
        let inode = self.reader.inode(number).map_err(WriteError::from_read)?;

        Ok(self.handle_of(&inode))
    }

    pub(super) fn handle_of(&self, inode: &Inode) -> Handle {
        Handle {
            mount: self.reader.mount,
            id: inode.id,
        }
    }

    /// Looks for a name, also `.` and `..`. The caller repeats the call from the
    /// position that `More` has. A change needs a [scan](Self::scan) in its
    /// place.
    ///
    /// # Errors
    ///
    /// `InvalidName`, `NotDirectory`, `InvalidPosition` for a position of another
    /// directory, and every error of [`Self::inode`].
    pub fn lookup(
        &mut self,
        (directory, name): (Handle, &[u8]),
        from: DirPosition,
    ) -> Result<Lookup, WriteError> {
        if !valid_name(name) {
            return Err(WriteError::InvalidName);
        }

        Ok(match self.look((directory, Some(name)), from)? {
            DirStep::Entry { entry, .. } => Lookup::Found(entry),
            DirStep::More(position) => Lookup::More(position),
            DirStep::End => Lookup::NotFound,
        })
    }

    /// Returns the next entry of a directory, also `.` and `..`. A listing starts
    /// at [`Inode::dir_position`] 0. If the directory changes meanwhile, each
    /// entry that stays in it is still returned once. One that comes or goes can
    /// be returned or not.
    ///
    /// # Errors
    ///
    /// `NotDirectory`, `InvalidPosition` for a position of another directory, and
    /// every error of [`Self::inode`].
    pub fn read_dir(
        &mut self,
        directory: Handle,
        from: DirPosition,
    ) -> Result<DirStep, WriteError> {
        self.look((directory, None), from)
    }

    fn look(
        &mut self,
        (directory, name): (Handle, Option<&[u8]>),
        from: DirPosition,
    ) -> Result<DirStep, WriteError> {
        let inode = self.inode(directory)?;
        let query = DirectoryQuery {
            from,
            name,
            positions: Positions::Settled,
            room: None,
            budget: &mut Budget::new(),
        };

        self.reader
            .scan_directory(&inode, query)
            .map_err(WriteError::from_read)
    }

    /// Copies the whole target of a symbolic link, and returns its length.
    ///
    /// # Errors
    ///
    /// `NotSymlink`, `BufferTooSmall`, and every error of [`Self::inode`]. `Device`
    /// for a long target once an earlier write may be lost.
    pub fn read_link(&mut self, link: Handle, buffer: &mut [u8]) -> Result<usize, WriteError> {
        let inode = self.inode(link)?;
        let count = self
            .reader
            .read_link(&inode, buffer)
            .map_err(WriteError::from_read)?;
        // A long target has no copy in memory.
        if inode.has_extents() {
            self.reader.device.io.check_data()?;
        }

        Ok(count)
    }

    /// Returns the next extended attribute, and copies its whole value. The
    /// first position is [`Inode::attributes`].
    ///
    /// # Errors
    ///
    /// `InvalidPosition` for a position of another file, `BufferTooSmall`, and
    /// every error of [`Self::inode`].
    pub fn attribute(
        &mut self,
        (file, at): (Handle, AttributePosition),
        value: &mut [u8],
    ) -> Result<AttributeStep, WriteError> {
        let inode = self.inode(file)?;

        self.reader
            .attribute(AttributeAt { inode: &inode, at }, value)
            .map_err(WriteError::from_read)
    }

    pub fn stats(&self) -> VolumeStats {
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

    pub fn waiting(&self) -> Waiting {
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
    pub fn set_metadata(&mut self, change: SetMetadata) -> Result<Inode, WriteError> {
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
    pub fn sync(&mut self, scope: SyncScope, now: Timestamp) -> Result<(), WriteError> {
        self.not_frozen()?;
        check_time(now)?;
        let commits = match scope {
            SyncScope::All => true,
            SyncScope::Data => self.data_waits,
        };
        if commits {
            self.commit(now)?;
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

    /// Starts one operation. Gives it the blocks that it may change and the
    /// ranges that it may free.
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
        // Only an operation that starts comes to its end.
        self.reader.cache.start_operation();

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
        #[cfg(test)]
        {
            self.most_visits = self.most_visits.max(self.reader.cache.visits());
        }
        self.reader.cache.end_operation();
        self.old_tail = None;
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
