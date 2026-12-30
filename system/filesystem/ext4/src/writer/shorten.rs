//! Shortens files and removes files without a name. Both work in steps, and an
//! orphan entry keeps the rest of the work across a power cut.

use crate::cache::Budget;
use crate::mistake::{Mistake, planted};
use crate::{InodeNumber, Kind, Timestamp};

use super::device::BlockWrite;
use super::edit::{RecordEdit, put};
use super::free::Work;
use super::metadata::{check_content_change, check_time, put_time};
use super::orphans::{Reason, Usage};
use super::volume::Handle;
use super::{Progress, WritableVolume, WriteError, tree};

/// A smaller size for a file.
pub(super) struct Shortening {
    pub(super) size: u64,
    pub(super) now: Timestamp,
}

/// The change that takes the last name of a file.
pub(super) struct LastName {
    pub(super) usage: Usage,
    pub(super) now: Timestamp,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Frees the next blocks of a file without a name, from its end, and in the
    /// last step the inode. The caller repeats the call until it is `Done`. The
    /// handle is stale then.
    ///
    /// # Errors
    ///
    /// The file has a name, or its handle is stale. As for every change,
    /// damaged metadata and every failure but that of a single read freeze the
    /// volume. Earlier steps stay.
    pub(crate) fn release(&mut self, file: Handle, now: Timestamp) -> Result<Progress, WriteError> {
        self.start_change(now)?;
        let done = self.inode(file).and_then(|_| {
            let number = file.id.number;
            match self.orphans.get(number) {
                Some(orphan) if orphan.is_nameless() => self.remove_step(number),
                _ => Err(WriteError::HasName),
            }
        });

        self.finish_step(done, now)
    }

    /// Frees the next blocks behind the end of a file that was shortened.
    /// Returns `Done` if none is left.
    ///
    /// # Errors
    ///
    /// As for [`Self::release`], but the file can have a name.
    pub(super) fn go_on_shortening(
        &mut self,
        file: Handle,
        now: Timestamp,
    ) -> Result<Progress, WriteError> {
        self.start_change(now)?;
        let done = self.inode(file).and_then(|_| {
            let number = file.id.number;
            match self.orphans.get(number) {
                Some(orphan) if orphan.is_shortening() => self.shorten_step(number),
                _ => Ok(Progress::Done),
            }
        });

        self.finish_step(done, now)
    }

    /// One step for the orphans that a mount found. Returns `Done` when none is
    /// left.
    pub(super) fn clean_up(&mut self, now: Timestamp) -> Result<Progress, WriteError> {
        let Some(orphan) = self.orphans.first() else {
            return Ok(Progress::Done);
        };
        self.start_change(now)?;
        let done = if orphan.is_nameless() {
            self.remove_step(orphan.number())
        } else {
            self.shorten_step(orphan.number())
        };
        self.finish_step(done, now)?;
        if self.orphans.first().is_some() {
            return Ok(Progress::More);
        }

        Ok(Progress::Done)
    }

    /// The part of an operation that makes a file shorter. The blocks behind
    /// the new end go in later steps. The caller has checked that the inode is
    /// a file and that `size` is below its size.
    pub(super) fn shorten(
        &mut self,
        to: Shortening,
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        let Shortening { size, now } = to;
        debug_assert!(work.inode.metadata.kind == Kind::File && size < work.inode.metadata.size);
        check_content_change(work.inode, &self.reader.sb.geometry)?;
        self.add_orphan(Reason::Shortening, work)?;

        self.reader.edit_inode(RecordEdit {
            inode: work.inode,
            apply: |record: &mut [u8]| {
                let [a, b, c, d, e, f, g, h] = size.to_le_bytes();
                put(record, 0x04, [a, b, c, d])?;
                put(record, 0x6c, [e, f, g, h])?;
                put_time(record, [0x10, 0x88], now)?;
                put_time(record, [0x0c, 0x84], now)
            },
            budget: work.budget,
        })
    }

    /// The part of an operation that takes the last name of an inode. The
    /// caller changes the directory. It then calls [`Self::release`] when the
    /// last user is gone.
    pub(super) fn lose_last_name(
        &mut self,
        lost: LastName,
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        let LastName { usage, now } = lost;
        check_content_change(work.inode, &self.reader.sb.geometry)?;
        self.add_orphan(Reason::NoName(usage), work)?;

        self.reader.edit_inode(RecordEdit {
            inode: work.inode,
            apply: |record: &mut [u8]| {
                put(record, 0x1a, [0; 2])?;
                put_time(record, [0x0c, 0x84], now)
            },
            budget: work.budget,
        })
    }

    fn start_change(&mut self, now: Timestamp) -> Result<(), WriteError> {
        self.not_frozen()?;
        check_time(now)?;

        self.make_room(now)
    }

    fn finish_step(
        &mut self,
        done: Result<Progress, WriteError>,
        now: Timestamp,
    ) -> Result<Progress, WriteError> {
        let progress = self.finish_operation(done, now)?;
        self.data_waits = true;

        Ok(progress)
    }

    fn shorten_step(&mut self, number: InodeNumber) -> Result<Progress, WriteError> {
        let mut budget = Budget::for_change();
        let inode = self.orphan_inode(number, &mut budget)?;
        let mut work = Work {
            inode: &inode,
            budget: &mut budget,
        };
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let size = inode.metadata.size;
        let keep = if planted(Mistake::RoundSizeDown) {
            size / block_size
        } else {
            size.div_ceil(block_size)
        };
        let progress = self.cut_tree(keep, &mut work)?;
        if progress == Progress::Done || planted(Mistake::OrphanLeavesEarly) {
            self.end_shortening(&mut work)?;
        }

        Ok(progress)
    }

    fn remove_step(&mut self, number: InodeNumber) -> Result<Progress, WriteError> {
        let mut budget = Budget::for_change();
        let inode = self.orphan_inode(number, &mut budget)?;
        let mut work = Work {
            inode: &inode,
            budget: &mut budget,
        };
        if inode.has_tree() && !tree::is_empty(&inode)? {
            self.cut_tree(0, &mut work)?;
            return Ok(Progress::More);
        }

        self.remove_orphan(&mut work)?;
        self.free_inode(&mut work)?;

        Ok(Progress::Done)
    }
}
