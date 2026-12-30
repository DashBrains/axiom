//! Writes, reads, and grows files. File data goes to its home before the commit
//! that names it, and no old byte behind the end of a file becomes visible.

use core::ops::Range;

use crate::cache::Budget;
use crate::extent::{ExtentRun, LOGICAL_END};
use crate::mistake::{Mistake, planted};
use crate::{Inode, Kind, Timestamp, Volume};

use super::allocate::Wanted;
use super::device::{BlockWrite, Live};
use super::edit::{RecordEdit, put};
use super::free::Work;
use super::insert::{Found, Position};
use super::metadata::{check_content_change, put_time};
use super::shorten::Shortening;
use super::superblock::Change;
use super::{Handle, Progress, WritableVolume, WriteError};

/// Blocks that one call writes at most, all in a row.
const RUN: u64 = 64;
/// Bytes that the device takes in one request.
const REQUEST: usize = 32 * 1024;

/// Bytes for a place in a file. The place can lie behind the end.
#[derive(Clone, Copy)]
pub struct WriteAt<'a> {
    pub file: Handle,
    pub offset: u64,
    pub data: &'a [u8],
    pub reserve: Reserve,
    pub now: Timestamp,
}

/// Whether a call can take the free blocks that the volume holds back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reserve {
    Keep,
    Use,
}

/// What a call of [`WritableVolume::write`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteStep {
    /// It freed blocks behind the end, and nothing is written yet. The caller
    /// repeats the call.
    More,
    /// The file has this many of the bytes, from the first one on. That can be
    /// fewer than all, and 0 only if there are none.
    Written(usize),
}

/// A new size for a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SetSize {
    pub file: Handle,
    pub size: u64,
    pub now: Timestamp,
}

/// A place in a file for a read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadFrom {
    pub file: Handle,
    pub offset: u64,
}

/// Which changes of an operation `fdatasync` must commit.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Changes {
    Times,
    Data,
}

/// A part of the data that one call can write.
struct Piece<'a> {
    at: &'a WriteAt<'a>,
    /// The end of the data in the file.
    end: u64,
    /// The logical blocks.
    run: Range<u64>,
    /// The block of the old end, if the data starts behind it.
    tail: Option<Tail>,
}

/// A write whose blocks are known, up to the byte `stop` of the file.
struct Ready<'a> {
    at: &'a WriteAt<'a>,
    stop: u64,
    target: Target,
    tail: Option<Tail>,
    tree: Option<NewTree>,
}

/// The blocks of one write, and what they had before.
struct Target {
    /// The byte of the file at the start of the first block.
    start: u64,
    physical: Range<u64>,
    /// The bytes of the file in front of this place come from the disk. Those
    /// behind it are zeros, but for the new data.
    kept: u64,
}

/// A block whose bytes from `keep` on become zeros.
struct Tail {
    physical: u64,
    keep: usize,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Writes the first bytes of the data, at most 64 blocks in a row, and makes
    /// the file longer if they end behind it. The caller repeats the call for the
    /// rest.
    ///
    /// # Errors
    ///
    /// Nothing changes after `NoSpace` or `FileTooLarge`. Damaged metadata and
    /// every failure but that of a single read freeze the volume. After a failed
    /// write the blocks have old, new, or mixed bytes.
    pub fn write(&mut self, at: WriteAt<'_>) -> Result<WriteStep, WriteError> {
        self.start_change(at.now)?;

        let done = self.write_run(&at);
        let (step, changes) = self.finish_operation(done, at.now)?;
        self.data_waits |= changes == Changes::Data;

        Ok(step)
    }

    /// Makes a file shorter or longer. New bytes are zeros and take no blocks. A
    /// call with the size that the file has changes nothing, but goes on with an
    /// earlier shortening. The caller repeats the call until it is `Done`.
    ///
    /// # Errors
    ///
    /// As for [`Self::write`]. `NoSpace` is not possible.
    pub fn set_size(&mut self, change: SetSize) -> Result<Progress, WriteError> {
        self.start_change(change.now)?;

        let done = self.change_size(&change);
        let (progress, changes) = self.finish_operation(done, change.now)?;
        self.data_waits |= changes == Changes::Data;

        Ok(progress)
    }

    /// Reads up to the end of the file, the buffer, or the limit of one call.
    /// Holes give zeros.
    ///
    /// # Errors
    ///
    /// `Device` also once an earlier write may be lost, because old bytes could
    /// pass as new ones. The buffer has no valid content after an error.
    pub fn read(&mut self, at: ReadFrom, buffer: &mut [u8]) -> Result<usize, WriteError> {
        let inode = self.inode(at.file)?;
        let place = crate::ReadAt {
            file: &inode,
            offset: at.offset,
        };
        let count = self
            .reader
            .read(place, buffer)
            .map_err(WriteError::from_read)?;
        // After the reads, because the device can lose writes during them.
        self.reader.device.io.check_data()?;

        Ok(count)
    }

    /// The inode of a regular file whose content can change.
    fn file(&mut self, file: Handle) -> Result<Inode, WriteError> {
        let inode = self.inode(file)?;
        if inode.metadata.kind != Kind::File {
            return Err(WriteError::NotFile);
        }
        check_content_change(&inode, &self.reader.sb.geometry)?;

        Ok(inode)
    }

    /// Free blocks that a call must leave.
    pub(super) fn blocks_left_by(&self, reserve: Reserve) -> u64 {
        match reserve {
            Reserve::Keep => self.reserved_blocks,
            Reserve::Use => 0,
        }
    }

    fn is_shortening(&self, inode: &Inode) -> bool {
        self.orphans
            .get(inode.id.number)
            .is_some_and(|orphan| orphan.is_shortening())
    }

    /// Other tools refuse a file that has the last logical block.
    fn largest_file(&self) -> u64 {
        (LOGICAL_END - 1) * u64::from(self.reader.sb.geometry.block_size)
    }

    /// Commits before the operation changes anything.
    fn commit_first(&mut self, now: Timestamp) -> Result<(), WriteError> {
        self.commit(now)?;
        if self.log.worn() {
            return Err(WriteError::RemountNeeded);
        }

        Ok(())
    }

    fn change_size(&mut self, change: &SetSize) -> Result<(Progress, Changes), WriteError> {
        let SetSize { file, size, now } = *change;
        let inode = self.file(file)?;
        let old = inode.metadata.size;
        if size < old {
            let mut work = Work {
                inode: &inode,
                budget: &mut Budget::for_change(),
            };
            self.shorten(Shortening { size, now }, &mut work)?;
            return Ok((Progress::More, Changes::Data));
        }
        if size > self.largest_file() {
            return Err(WriteError::FileTooLarge);
        }
        let growing = size > old;
        if self.is_shortening(&inode) && !(growing && planted(Mistake::GrowWhileShortening)) {
            let progress = self.shorten_step(inode.id.number)?;
            // The file still has its old size.
            let progress = if growing { Progress::More } else { progress };
            return Ok((progress, Changes::Data));
        }
        if !growing {
            return Ok((Progress::Done, Changes::Times));
        }

        let mut budget = Budget::for_change();
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        if !old.is_multiple_of(block_size) && !planted(Mistake::ZeroTailEarly) {
            self.keep_old_tails(now)?;
        }
        let mut work = Work {
            inode: &inode,
            budget: &mut budget,
        };
        let tail = self.old_tail(&mut work)?;
        self.reader.edit_inode(RecordEdit {
            inode: &inode,
            apply: |record: &mut [u8]| {
                put_size(record, size)?;
                put_time(record, [0x10, 0x88], now)?;
                put_time(record, [0x0c, 0x84], now)
            },
            budget: work.budget,
        })?;
        if let Some(tail) = tail {
            self.clear_tail(&tail)?;
        }

        let changes = if planted(Mistake::DataSyncForgetsGrowth) {
            Changes::Times
        } else {
            Changes::Data
        };
        Ok((Progress::Done, changes))
    }

    /// Follows a shortening that ends inside a block. Until it is durable, a
    /// power cut brings back the old size, so the bytes behind the new end must
    /// stay on the disk. ADR 0058 has the rule.
    fn keep_old_tails(&mut self, now: Timestamp) -> Result<(), WriteError> {
        if self.tail_waits {
            self.commit_first(now)?;
        }

        Ok(())
    }

    /// The block of the end, if it has bytes on the disk. Anyone can have left
    /// old bytes behind the end. If the file ends exactly in front of a block,
    /// other tools accept that one too, but no more.
    fn old_tail(&mut self, work: &mut Work<'_>) -> Result<Option<Tail>, WriteError> {
        let size = work.inode.metadata.size;
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let keep = usize::try_from(size % block_size).map_err(|_| WriteError::Device)?;
        let forgotten = if keep == 0 {
            planted(Mistake::KeepBlockAtEnd)
        } else {
            planted(Mistake::KeepOldTail)
        };
        if forgotten {
            return Ok(None);
        }
        let logical = size / block_size;
        let position = self.reader.find(logical, work)?;
        let Found::Written(run) = position.found else {
            return Ok(None);
        };
        let physical = run.physical.start + (logical - run.logical.start);
        self.check_data(&(physical..physical + 1), work)?;

        Ok(Some(Tail { physical, keep }))
    }

    /// Frees what lies behind an aligned end if a written block starts there.
    /// Other tools accept one only while the inode itself has all extents, and a
    /// new extent can move them to a node. Such a tree is valid after each step,
    /// so no new orphan entry is needed.
    fn free_block_at_end(&mut self, work: &mut Work<'_>) -> Result<bool, WriteError> {
        let size = work.inode.metadata.size;
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let depth = work.inode.extent_depth().map_err(WriteError::from_read)?;
        if depth > 0 || !size.is_multiple_of(block_size) || planted(Mistake::KeepBlockForNode) {
            return Ok(false);
        }
        let end = size / block_size;
        let position = self.reader.find(end, work)?;
        if !matches!(position.found, Found::Written(_)) {
            return Ok(false);
        }

        if self.is_shortening(work.inode) {
            // With the last block goes the entry too.
            self.shorten_step(work.inode.id.number)?;
        } else {
            self.cut_tree(end, work)?;
        }

        Ok(true)
    }

    fn write_run(&mut self, at: &WriteAt<'_>) -> Result<(WriteStep, Changes), WriteError> {
        let inode = self.file(at.file)?;
        if at.data.is_empty() {
            return Ok((WriteStep::Written(0), Changes::Times));
        }
        let size = inode.metadata.size;
        let limit = self.largest_file();
        if at.offset >= limit {
            return Err(WriteError::FileTooLarge);
        }
        let end = at.offset.saturating_add(at.data.len() as u64).min(limit);
        if end > size && self.is_shortening(&inode) && !planted(Mistake::GrowWhileShortening) {
            self.shorten_step(inode.id.number)?;
            return Ok((WriteStep::More, Changes::Data));
        }
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        if end > size {
            let tail = size..size.next_multiple_of(block_size);
            let planted = match () {
                () if at.offset >= tail.end => planted(Mistake::ZeroTailEarly),
                () if end == tail.end => {
                    planted(Mistake::WriteTailEarly) || planted(Mistake::FillTailEarly)
                }
                () => planted(Mistake::WriteTailEarly),
            };
            if !tail.is_empty() && !planted {
                self.keep_old_tails(at.now)?;
            }
        }

        let mut budget = Budget::for_change();
        let mut work = Work {
            inode: &inode,
            budget: &mut budget,
        };
        let first = at.offset / block_size;
        // Found before the tree changes, because the inode has the old root. A
        // write that starts in that block covers it itself.
        let tail = if first > size / block_size {
            self.old_tail(&mut work)?
        } else {
            None
        };
        let position = self.reader.find(first, &mut work)?;
        let is_new = !matches!(position.found, Found::Written(_));
        if is_new && first < size / block_size && self.free_block_at_end(&mut work)? {
            return Ok((WriteStep::More, Changes::Data));
        }
        let last = end.div_ceil(block_size).min(first + RUN);
        let run = first..match &position.found {
            Found::Written(run) | Found::Unwritten(run) => last.min(run.logical.end),
            Found::Hole(end) => last.min(*end),
        };

        let piece = Piece { at, end, run, tail };
        let done = match &position.found {
            Found::Written(extent) => {
                let physical = extent.physical.start + (first - extent.logical.start);
                self.overwrite((piece, physical), &mut work)
            }
            Found::Unwritten(_) | Found::Hole(_) => self.write_new((piece, &position), &mut work),
        };
        #[cfg(test)]
        self.note_visits(&budget);

        done
    }

    /// Writes blocks that the file has, in their place.
    fn overwrite(
        &mut self,
        (piece, physical): (Piece<'_>, u64),
        work: &mut Work<'_>,
    ) -> Result<(WriteStep, Changes), WriteError> {
        let Piece {
            at,
            end,
            mut run,
            tail,
        } = piece;
        let size = work.inode.metadata.size;
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let mut stop = end.min(run.end * block_size);
        // One block at most needs its old bytes, so that a failed read comes
        // before the first write.
        if run.end - run.start > 1
            && !at.offset.is_multiple_of(block_size)
            && !stop.is_multiple_of(block_size)
        {
            run.end -= 1;
            stop = run.end * block_size;
        }
        let grows = stop > size;
        let blocks = physical..physical + (run.end - run.start);
        self.check_data(&blocks, work)?;
        let target = Target {
            start: run.start * block_size,
            physical: blocks,
            // Without a new size, the bytes behind the end stay as they are.
            kept: if grows { size } else { u64::MAX },
        };

        let ready = Ready {
            at,
            stop,
            target,
            tail,
            tree: None,
        };
        self.finish_write(&ready, work)
    }

    /// Writes blocks that the file gets, or that it has in an unwritten extent.
    fn write_new(
        &mut self,
        (piece, position): (Piece<'_>, &Position),
        work: &mut Work<'_>,
    ) -> Result<(WriteStep, Changes), WriteError> {
        let Piece {
            at,
            end,
            mut run,
            tail,
        } = piece;
        let geometry = &self.reader.sb.geometry;
        let block_size = u64::from(geometry.block_size);
        let block_bytes = geometry.block_bytes();
        let nodes = position
            .most_new_nodes(block_bytes)
            .ok_or(WriteError::NoSpace)? as u64;
        let physical = if let Found::Unwritten(extent) = &position.found {
            // The nodes for an extent that the file already has can use up the
            // reserve.
            self.release_space(nodes, at.now)?;
            let start = extent.physical.start + (run.start - extent.logical.start);
            let blocks = start..start + (run.end - run.start);
            self.check_data(&blocks, work)?;
            blocks
        } else {
            let left = self.blocks_left_by(at.reserve);
            if self.space.totals().free_blocks <= left {
                return Err(WriteError::NoSpace);
            }
            self.release_space(nodes + 1, at.now)?;
            let room = self
                .space
                .all_usable()
                .min(self.space.totals().free_blocks - left)
                .saturating_sub(nodes)
                .max(1);
            // At most 64.
            let length = u32::try_from((run.end - run.start).min(room)).unwrap_or(1);
            let wanted = Wanted {
                goal: position.goal(),
                near: self.group_of_inode(work.inode),
                length,
            };
            self.allocate(wanted, work.budget)?
        };
        run.end = run.start + (physical.end - physical.start);
        let extent = ExtentRun {
            logical: run.clone(),
            physical: physical.clone(),
            unwritten: false,
        };
        let inserted = self.insert((position, &extent), work)?;
        let is_new = matches!(position.found, Found::Hole(_));
        if is_new
            && at.reserve == Reserve::Keep
            && self.space.totals().free_blocks < self.reserved_blocks
        {
            return Err(WriteError::NoSpace);
        }
        let target = Target {
            start: run.start * block_size,
            kept: if planted(Mistake::DirtyNewBlock) {
                u64::MAX
            } else {
                0
            },
            physical,
        };
        let added = u64::from(inserted.nodes) + if is_new { run.end - run.start } else { 0 };
        let tree = NewTree {
            root: inserted.root,
            blocks: added,
            is_new,
        };

        let ready = Ready {
            at,
            stop: end.min(run.end * block_size),
            target,
            tail,
            tree: Some(tree),
        };
        self.finish_write(&ready, work)
    }

    /// Changes the inode in memory, and then writes the data. So every refusal
    /// comes before the first write.
    fn finish_write(
        &mut self,
        ready: &Ready<'_>,
        work: &mut Work<'_>,
    ) -> Result<(WriteStep, Changes), WriteError> {
        let Ready {
            at,
            stop,
            ref target,
            ref tail,
            ref tree,
        } = *ready;
        let inode = work.inode;
        let damage = WriteError::Corrupted(inode.corrupt());
        let grows = stop > inode.metadata.size;
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let blocks = match tree {
            Some(tree) => {
                let unit = block_size / u64::from(inode.block_unit);
                let blocks = inode.blocks + tree.blocks * unit;
                // The record has 48 bits for them.
                if blocks >> 48 != 0 {
                    return Err(WriteError::FileTooLarge);
                }
                (tree.blocks > 0 && !planted(Mistake::KeepBlocksOfNew)).then_some(blocks)
            }
            None => None,
        };
        self.reader.edit_inode(RecordEdit {
            inode,
            apply: |record: &mut [u8]| {
                if let Some(root) = tree.as_ref().and_then(|tree| tree.root) {
                    put(record, 0x28, root)?;
                }
                if let Some(blocks) = blocks {
                    put_blocks(record, blocks)?;
                }
                if grows {
                    put_size(record, stop)?;
                }
                put_time(record, [0x10, 0x88], at.now)?;
                put_time(record, [0x0c, 0x84], at.now)
            },
            budget: work.budget,
        })?;
        if tree.as_ref().is_some_and(|tree| tree.blocks > 0) {
            self.reader
                .edit_superblock(Change::Totals(self.space.totals()))?;
        }

        let count = usize::try_from(stop - at.offset).map_err(|_| damage)?;
        let data = at.data.get(..count).ok_or(damage)?;
        let cleared = tail.as_ref().map(|tail| tail.physical..tail.physical + 1);
        for blocks in cleared.iter().chain([&target.physical]) {
            self.check_no_image(blocks, inode.corrupt())?;
        }
        if planted(Mistake::DataAfterCommit) {
            self.reader.device.changed.join();
            self.space.join();
            self.commit(at.now)?;
        }
        if let Some(tail) = tail {
            self.clear_tail(tail)?;
        }
        self.write_data((at.offset, data), target)?;

        let forgotten = match tree {
            Some(tree) if tree.is_new => planted(Mistake::DataSyncForgetsHole),
            Some(_) => planted(Mistake::DataSyncForgetsConversion),
            None => planted(Mistake::DataSyncForgetsGrowth),
        };
        let changes = if (grows || tree.is_some()) && !forgotten {
            Changes::Data
        } else {
            Changes::Times
        };
        Ok((WriteStep::Written(count), changes))
    }

    /// Commits, and then empties the log, until this many blocks are usable or
    /// none waits any more. The operation has changed nothing yet.
    pub(super) fn release_space(&mut self, blocks: u64, now: Timestamp) -> Result<(), WriteError> {
        let enough = |volume: &Self| {
            let usable = volume.space.all_usable();
            usable >= blocks || usable == volume.space.totals().free_blocks
        };
        if enough(self) || planted(Mistake::NoSpaceAtOnce) {
            return Ok(());
        }
        self.commit_first(now)?;
        if enough(self) {
            return Ok(());
        }

        self.checkpoint()?;
        if self.log.worn() {
            return Err(WriteError::RemountNeeded);
        }

        Ok(())
    }

    /// Writes zeros behind the old end of a file.
    fn clear_tail(&mut self, tail: &Tail) -> Result<(), WriteError> {
        if tail.keep > 0 {
            self.load_block(tail.physical)?;
        }
        if let Some(behind) = self.scratch.get_mut(tail.keep..) {
            behind.fill(0);
        }

        self.write_scratch(tail.physical)
    }

    /// Reads a block of a file to the scratch block.
    fn load_block(&mut self, physical: u64) -> Result<(), WriteError> {
        use crate::BlockRead as _;

        let offset = physical * u64::from(self.reader.sb.geometry.block_size);
        self.reader
            .device
            .read(offset, &mut self.scratch)
            .map_err(|_| WriteError::Device)
    }

    fn write_data(
        &mut self,
        (offset, data): (u64, &[u8]),
        target: &Target,
    ) -> Result<(), WriteError> {
        let block_bytes = self.reader.sb.geometry.block_bytes();
        let damage = WriteError::Device;
        // Less than a block.
        let skip = usize::try_from(offset - target.start).map_err(|_| damage)?;
        let head = if skip == 0 && data.len() >= block_bytes {
            0
        } else {
            data.len().min(block_bytes - skip)
        };
        let (head, rest) = data.split_at_checked(head).ok_or(damage)?;
        let whole = rest.len() / block_bytes * block_bytes;
        let (whole, tail) = rest.split_at_checked(whole).ok_or(damage)?;
        let after_head = target.physical.start + u64::from(!head.is_empty());

        // The block that needs its old bytes goes first.
        let tail_block = Part {
            physical: after_head + (whole.len() / block_bytes) as u64,
            skip: 0,
            data: tail,
        };
        let head_block = Part {
            physical: target.physical.start,
            skip,
            data: head,
        };
        for part in [tail_block, head_block] {
            if !part.data.is_empty() {
                self.write_part(&part, target)?;
            }
        }
        for (index, bytes) in whole.chunks(REQUEST).enumerate() {
            let block = after_head + (index * (REQUEST / block_bytes)) as u64;
            self.reader.write_content(block, bytes)?;
        }

        Ok(())
    }

    /// Writes one block that the data covers in part.
    fn write_part(&mut self, part: &Part<'_>, target: &Target) -> Result<(), WriteError> {
        let block_bytes = self.reader.sb.geometry.block_bytes();
        let index = part.physical - target.physical.start;
        let start = target.start + index * block_bytes as u64;
        // At most one block.
        let kept = target.kept.saturating_sub(start).min(block_bytes as u64);
        let kept = usize::try_from(kept).map_err(|_| WriteError::Device)?;
        let end = part.skip + part.data.len();
        if part.skip.min(kept) > 0 || end < kept {
            self.load_block(part.physical)?;
        }

        let damage = WriteError::Device;
        self.scratch.get_mut(kept..).ok_or(damage)?.fill(0);
        self.scratch
            .get_mut(part.skip..end)
            .ok_or(damage)?
            .copy_from_slice(part.data);

        self.write_scratch(part.physical)
    }

    /// Writes the scratch block to a block of a file or of a link.
    pub(super) fn write_scratch(&mut self, block: u64) -> Result<(), WriteError> {
        self.reader.write_content(block, &self.scratch)
    }
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Writes bytes of a file or of a link. If a bitmap called blocks free that
    /// hold metadata, the next visit must see that they are gone.
    fn write_content(&mut self, first: u64, bytes: &[u8]) -> Result<(), WriteError> {
        let blocks = bytes.len() / self.sb.geometry.block_bytes();
        for block in (first..).take(blocks) {
            self.cache.forget(block);
        }

        Ok(self.device.io.write_block(first, bytes)?)
    }
}

/// Data for a part of one block.
struct Part<'a> {
    physical: u64,
    skip: usize,
    data: &'a [u8],
}

/// What a write changes in the tree of its file.
struct NewTree {
    root: Option<[u8; 60]>,
    /// New blocks of the file and of its tree.
    blocks: u64,
    /// The file had a hole there, and not an unwritten extent.
    is_new: bool,
}

pub(super) fn put_size(record: &mut [u8], size: u64) -> Option<()> {
    let [a, b, c, d, e, f, g, h] = size.to_le_bytes();
    put(record, 0x04, [a, b, c, d])?;

    put(record, 0x6c, [e, f, g, h])
}

/// Writes the number of blocks, in the unit of the inode. `None` if it needs
/// more than 48 bits.
pub(super) fn put_blocks(record: &mut [u8], blocks: u64) -> Option<()> {
    let [a, b, c, d, e, f, 0, 0] = blocks.to_le_bytes() else {
        return None;
    };
    put(record, 0x1c, [a, b, c, d])?;

    put(record, 0x74, [e, f])
}
