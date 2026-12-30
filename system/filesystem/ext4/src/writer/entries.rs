//! Changes to the blocks of a directory. A record of a file that stays never
//! moves, so a listing can go on where it was.
//! Format source: "Directory Entries", Linux ext4 documentation, read
//! 2026-12-29.

use crate::cache::{Block, Budget, Kind as BlockKind, Slot};
use crate::checksum::InodeSeed;
use crate::directory::{Directory, LEAF_TAIL, ROOT_INDEX, code_of, index_checksum, record_bytes};
use crate::extent::{ExtentAt, ExtentRun};
use crate::inode::INDEX;
use crate::mistake::{Mistake, planted};
use crate::{Corruption, Error, Inode, InodeNumber, Kind, Timestamp, Unsupported, Volume};

use super::allocate::Wanted;
use super::device::{BlockWrite, Live};
use super::edit::{RecordEdit, put};
use super::free::Work;
use super::insert::{Found, Position};
use super::metadata::{check_content_change, put_time};
use super::{Handle, WritableVolume, WriteError};

/// Where the record of `..` starts in the root of an index.
const ROOT_PARENT: usize = 12;
/// Blocks between the root and the leaves of an index that one operation can
/// change.
const MOST_INTERIORS: u16 = 32;
/// Visits for removing an index. Four read the inode, and one changes it. The
/// root and each block below it takes at most five to find it in the tree, four
/// to check its place, and one to change it.
pub(super) const INDEX_VISITS: u16 = 4 + 10 * (1 + MOST_INTERIORS) + 1;

/// A name for an inode.
#[derive(Clone, Copy)]
pub(super) struct NewEntry<'a> {
    pub(super) name: &'a [u8],
    pub(super) inode: InodeNumber,
    pub(super) kind: Kind,
}

/// One block of a directory.
#[derive(Clone, Copy)]
pub(super) struct Leaf<'a> {
    directory: &'a Inode,
    logical: u64,
    physical: u64,
}

/// A record with a name, and the one before it in the same block.
struct Place {
    before: Option<usize>,
    at: usize,
    next: usize,
}

/// Unused bytes for a new record.
struct Gap {
    /// The record that owns the bytes, if it stays.
    owner: Option<usize>,
    at: usize,
    end: usize,
}

/// A new block at the end of a directory.
pub(super) struct Growth {
    position: Position,
    logical: u64,
    /// The most blocks that it takes from the free ones.
    pub(super) most: u64,
    /// The fewest.
    pub(super) least: u64,
}

/// What a new block changes in the inode of its directory.
pub(super) struct Grown {
    pub(super) root: Option<[u8; 60]>,
    /// Blocks that the directory and its tree did not have.
    pub(super) blocks: u64,
    pub(super) size: u64,
}

impl Leaf<'_> {
    fn damage(&self) -> WriteError {
        WriteError::Corrupted(Corruption::Directory(self.physical))
    }
}

impl Directory<'_> {
    /// Finds the record of an entry. It must lead to this inode.
    fn place_of(
        &self,
        (bytes, logical): (&[u8], u64),
        (name, inode): (&[u8], InodeNumber),
    ) -> Result<Place, Error> {
        let mut before = None;
        let mut found = None;
        self.each_record((bytes, logical), |at, record| {
            if record
                .entry
                .is_some_and(|entry| entry.name == name && entry.inode == inode)
            {
                found.get_or_insert(Place {
                    before,
                    at,
                    next: record.next,
                });
            }
            before = Some(at);
        })?;

        found.ok_or(Corruption::Directory(self.block).into())
    }

    /// The first unused bytes that are enough for a name.
    fn gap_for(&self, (bytes, logical): (&[u8], u64), name: &[u8]) -> Result<Option<Gap>, Error> {
        let needed = record_bytes(name);
        let mut gap = None;
        self.each_record((bytes, logical), |offset, record| {
            let at = offset + record.used();
            if gap.is_none() && record.next - at >= needed {
                gap = Some(Gap {
                    owner: record.entry.is_some().then_some(offset),
                    at,
                    end: record.next,
                });
            }
        })?;

        Ok(gap)
    }

    /// True if a name fits where another one is removed.
    fn fits_after_removal(
        &self,
        (bytes, logical): (&[u8], u64),
        (place, name): (&Place, &[u8]),
    ) -> Result<bool, Error> {
        let mut start = place.at;
        self.each_record((bytes, logical), |offset, record| {
            if Some(offset) == place.before {
                start = offset + record.used();
            }
        })?;

        Ok(place.next - start >= record_bytes(name))
    }
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Reads a block, and works out a change from it.
    fn plan_leaf<T>(
        &mut self,
        (leaf, budget): (Leaf<'_>, &mut Budget),
        plan: impl FnOnce(&Directory<'_>, &[u8]) -> Result<T, Error>,
    ) -> Result<(Slot, T), WriteError> {
        let Leaf {
            directory,
            logical,
            physical,
        } = leaf;
        let block = Block {
            physical,
            kind: BlockKind::Directory(directory.id, logical),
        };
        let slot = self.visit(block, budget).map_err(WriteError::from_read)?;
        let block_size = u64::from(self.sb.geometry.block_size);
        let view = Directory {
            inode: directory,
            sb: &self.sb,
            blocks: directory.metadata.size / block_size,
            block: physical,
            checked: false,
        };

        self.cache
            .bytes(slot, self.sb.geometry.block_bytes())
            .and_then(|bytes| plan(&view, bytes))
            .map(|plan| (slot, plan))
            .map_err(WriteError::from_read)
    }

    /// Adds a block to the operation, with what the change needs from its old
    /// bytes.
    fn edit_leaf<T>(
        &mut self,
        (leaf, budget): (Leaf<'_>, &mut Budget),
        plan: impl FnOnce(&Directory<'_>, &[u8]) -> Result<T, Error>,
    ) -> Result<(&mut [u8], T), WriteError> {
        let (slot, plan) = self.plan_leaf((leaf, budget), plan)?;
        let Self {
            cache, device, sb, ..
        } = self;
        let current = cache
            .bytes(slot, sb.geometry.block_bytes())
            .map_err(WriteError::from_read)?;
        let image = device.changed.change(leaf.physical, current)?;
        cache.forget(leaf.physical);

        Ok((image, plan))
    }
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Finds a block of a directory that can change in its place.
    pub(super) fn leaf<'a>(
        &mut self,
        logical: u64,
        work: &mut Work<'a>,
    ) -> Result<Leaf<'a>, WriteError> {
        let directory = work.inode;
        let at = ExtentAt {
            inode: directory,
            logical,
            depth: directory.extent_depth().map_err(WriteError::from_read)?,
        };
        let physical = self
            .reader
            .map(at, work.budget)
            .map_err(WriteError::from_read)?
            .physical
            .ok_or(WriteError::Corrupted(directory.corrupt()))?;
        self.check_written(physical, work)?;

        Ok(Leaf {
            directory,
            logical,
            physical,
        })
    }

    /// True if `new` fits in the block once the entry `old` is gone.
    pub(super) fn has_room_without(
        &mut self,
        (leaf, old, new): (Leaf<'_>, NewEntry<'_>, &[u8]),
        budget: &mut Budget,
    ) -> Result<bool, WriteError> {
        let plan = |view: &Directory<'_>, bytes: &[u8]| {
            let block = (bytes, leaf.logical);
            let place = view.place_of(block, (old.name, old.inode))?;
            view.fits_after_removal(block, (&place, new))
        };

        self.reader
            .plan_leaf((leaf, budget), plan)
            .map(|(_, fits)| fits)
    }

    /// Adds an entry to a block with room for it.
    pub(super) fn add_entry(
        &mut self,
        (leaf, entry): (Leaf<'_>, NewEntry<'_>),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        let plan = |view: &Directory<'_>, bytes: &[u8]| {
            view.gap_for((bytes, leaf.logical), entry.name)?
                .ok_or(Corruption::Directory(leaf.physical).into())
        };
        let (image, gap) = self.reader.edit_leaf((leaf, budget), plan)?;

        put_entry(image, &gap, entry)
            .and_then(|()| seal_leaf(image, leaf.directory.seed?))
            .ok_or(leaf.damage())
    }

    /// Gives the bytes of an entry to the record before it. The first record of
    /// a block stays, without an inode.
    pub(super) fn remove_entry(
        &mut self,
        (leaf, old): (Leaf<'_>, NewEntry<'_>),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        let plan = |view: &Directory<'_>, bytes: &[u8]| {
            view.place_of((bytes, leaf.logical), (old.name, old.inode))
        };
        let (image, place) = self.reader.edit_leaf((leaf, budget), plan)?;

        match place.before {
            Some(before) => put_length(image, before, place.next),
            None => put(image, place.at, [0; 4]),
        }
        .and_then(|()| seal_leaf(image, leaf.directory.seed?))
        .ok_or(leaf.damage())
    }

    /// Makes an entry lead to another inode, in its place.
    pub(super) fn replace_entry(
        &mut self,
        (leaf, old, new): (Leaf<'_>, InodeNumber, NewEntry<'_>),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        let plan = |view: &Directory<'_>, bytes: &[u8]| {
            view.place_of((bytes, leaf.logical), (new.name, old))
        };
        let (image, place) = self.reader.edit_leaf((leaf, budget), plan)?;

        put(image, place.at, new.inode.0.to_le_bytes())
            .and_then(|()| put_kind(image, place.at, new.kind))
            .and_then(|()| seal_leaf(image, leaf.directory.seed?))
            .ok_or(leaf.damage())
    }

    /// Makes `..` lead to another directory.
    pub(super) fn change_parent(
        &mut self,
        (old, new): (InodeNumber, InodeNumber),
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        let leaf = self.leaf(0, work)?;
        if !leaf.directory.is_indexed() {
            let entry = NewEntry {
                name: b"..",
                inode: new,
                kind: Kind::Directory,
            };
            return self.replace_entry((leaf, old, entry), work.budget);
        }

        let plan = |view: &Directory<'_>, bytes: &[u8]| {
            if view.index_root(bytes)?.parent.inode != old {
                return Err(Corruption::Directory(leaf.physical).into());
            }
            Ok(())
        };
        let (image, ()) = self.reader.edit_leaf((leaf, work.budget), plan)?;

        put(image, ROOT_PARENT, new.0.to_le_bytes())
            .and_then(|()| {
                if planted(Mistake::NoIndexChecksum) {
                    return Some(());
                }
                let (place, sum) = index_checksum(image, ROOT_INDEX, leaf.directory.seed?)?;
                put(image, place, sum.to_le_bytes())
            })
            .ok_or(leaf.damage())
    }

    /// Finds the place of one more block at the end of a directory.
    pub(super) fn plan_growth(&mut self, work: &mut Work<'_>) -> Result<Growth, WriteError> {
        let geometry = &self.reader.sb.geometry;
        let block_size = u64::from(geometry.block_size);
        let block_bytes = geometry.block_bytes();
        let size = work.inode.metadata.size;
        if size + block_size > u64::from(u32::MAX) {
            return Err(WriteError::FileTooLarge);
        }

        let logical = size / block_size;
        let position = self.reader.find(logical, work)?;
        let new = u64::from(matches!(position.found, Found::Hole(_)));
        let nodes = match position.found {
            // Another tool gave the directory this block in advance.
            Found::Written(_) => 0,
            Found::Unwritten(_) | Found::Hole(_) => position
                .most_new_nodes(block_bytes)
                .ok_or(WriteError::NoSpace)?,
        };

        Ok(Growth {
            position,
            logical,
            most: new + nodes as u64,
            least: new,
        })
    }

    /// Adds a block without entries at the end of a directory. The caller
    /// changes the inode.
    pub(super) fn grow<'a>(
        &mut self,
        growth: &Growth,
        work: &mut Work<'a>,
    ) -> Result<(Leaf<'a>, Grown), WriteError> {
        let directory = work.inode;
        let logical = growth.logical;
        let old = match &growth.position.found {
            Found::Written(run) | Found::Unwritten(run) => {
                Some(run.physical.start + (logical - run.logical.start))
            }
            Found::Hole(_) => None,
        };
        let physical = if let Some(old) = old {
            self.check_data(&(old..old + 1), work)?;
            old
        } else {
            let wanted = Wanted {
                goal: growth.position.goal(),
                near: self.group_of_inode(directory),
                length: 1,
            };
            self.allocate(wanted, work.budget)?.start
        };
        let mut root = None;
        let mut blocks = u64::from(old.is_none());
        if !matches!(growth.position.found, Found::Written(_)) {
            let run = ExtentRun {
                logical: logical..logical + 1,
                physical: physical..physical + 1,
                unwritten: false,
            };
            let inserted = self.insert((&growth.position, &run), work)?;
            root = inserted.root;
            blocks += u64::from(inserted.nodes);
        }

        let leaf = Leaf {
            directory,
            logical,
            physical,
        };
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let image = self.reader.create_block(physical, directory.corrupt())?;
        let body = image.len() - LEAF_TAIL;
        put_length(image, 0, body)
            .and_then(|()| seal_leaf(image, directory.seed?))
            .ok_or(leaf.damage())?;
        let grown = Grown {
            root,
            blocks,
            size: (logical + 1) * block_size,
        };

        Ok((leaf, grown))
    }

    /// Fills the only block of a new directory.
    pub(super) fn write_first_leaf(
        &mut self,
        (block, seed): (u64, InodeSeed),
        [own, parent]: [InodeNumber; 2],
    ) -> Result<(), WriteError> {
        let damage = Corruption::Directory(block);
        let image = self.reader.create_block(block, damage)?;
        let end = image.len() - LEAF_TAIL;
        let gap = |at, end| Gap {
            owner: None,
            at,
            end,
        };
        let entry = |name, inode| NewEntry {
            name,
            inode,
            kind: Kind::Directory,
        };

        put_entry(image, &gap(0, ROOT_PARENT), entry(b".", own))
            .and_then(|()| put_entry(image, &gap(ROOT_PARENT, end), entry(b"..", parent)))
            .and_then(|()| seal_leaf(image, seed))
            .ok_or(WriteError::Corrupted(damage))
    }

    /// Makes a directory with a hash index one without. New names need that,
    /// because nothing here knows the hash. No entry moves, and a scan of the
    /// whole directory finds each, as before. A directory without an index stays
    /// as it is.
    ///
    /// Every scan of the directory ends.
    ///
    /// # Errors
    ///
    /// Nothing changes after an error, and the scans stay. `NotDirectory`,
    /// `Protected`, and `Unsupported` if the index has more than 32 blocks
    /// between its root and the leaves. Damaged metadata and every failure but
    /// that of a single read freeze the volume.
    pub fn drop_index(&mut self, directory: Handle, now: Timestamp) -> Result<(), WriteError> {
        self.start_change(now)?;
        let done = self.remove_index(directory, now);
        self.data_waits |= self.finish_operation(done, now)?;
        self.scans.directory_changed(directory);

        Ok(())
    }

    /// Returns false if the directory has no index.
    fn remove_index(&mut self, directory: Handle, now: Timestamp) -> Result<bool, WriteError> {
        let mut budget = Budget::with(INDEX_VISITS);
        let inode = self.directory(directory, &mut budget)?;
        check_content_change(&inode, &self.reader.sb.geometry)?;
        if !inode.is_indexed() {
            return Ok(false);
        }
        let seed = inode.seed.ok_or(WriteError::Corrupted(inode.corrupt()))?;
        let mut work = Work {
            inode: &inode,
            budget: &mut budget,
        };

        let root = self.leaf(0, &mut work)?;
        let mut interiors = [0; MOST_INTERIORS as usize];
        let list = |view: &Directory<'_>, bytes: &[u8]| {
            let mut places = interiors.iter_mut();
            for logical in view.index_root(bytes)?.interiors() {
                match places.next() {
                    Some(place) => *place = logical,
                    None => return Err(Unsupported::IndexBlocks.into()),
                }
            }
            Ok(usize::from(MOST_INTERIORS) - places.len())
        };
        let (image, count) = self.reader.edit_leaf((root, work.budget), list)?;
        let body = image.len() - LEAF_TAIL;
        put_length(image, ROOT_PARENT, body)
            .and_then(|()| seal_leaf(image, seed))
            .ok_or(root.damage())?;
        for &logical in interiors.iter().take(count) {
            let leaf = self.leaf(logical, &mut work)?;
            let check = |view: &Directory<'_>, bytes: &[u8]| view.interior(bytes);
            let (image, ()) = self.reader.edit_leaf((leaf, work.budget), check)?;
            put_length(image, 0, body)
                .and_then(|()| seal_leaf(image, seed))
                .ok_or(leaf.damage())?;
        }

        self.reader.edit_inode(RecordEdit {
            inode: &inode,
            apply: |record: &mut [u8]| {
                if !planted(Mistake::KeepIndexFlag) {
                    put(record, 0x20, (inode.flags & !INDEX).to_le_bytes())?;
                }
                put_time(record, [0x0c, 0x84], now)
            },
            budget: work.budget,
        })?;
        #[cfg(test)]
        self.note_visits(&budget);

        Ok(true)
    }
}

/// Lets the record at `at` end at `next`.
fn put_length(block: &mut [u8], at: usize, next: usize) -> Option<()> {
    let length = u16::try_from(next.checked_sub(at)?).ok()?;

    put(block, at + 4, length.to_le_bytes())
}

fn put_kind(block: &mut [u8], at: usize, kind: Kind) -> Option<()> {
    let code = if planted(Mistake::WrongEntryType) {
        1
    } else {
        code_of(kind)
    };

    put(block, at + 7, [code])
}

fn put_entry(block: &mut [u8], gap: &Gap, entry: NewEntry<'_>) -> Option<()> {
    let NewEntry { name, inode, kind } = entry;
    let at = gap.at;
    if let Some(owner) = gap.owner {
        put_length(block, owner, at)?;
    }
    put(block, at, inode.0.to_le_bytes())?;
    put_length(block, at, gap.end)?;
    put(block, at + 6, [u8::try_from(name.len()).ok()?])?;
    put_kind(block, at, kind)?;
    let place = block.get_mut(at + 8..at + record_bytes(name))?;
    place.fill(0);
    place.get_mut(..name.len())?.copy_from_slice(name);

    Some(())
}

/// Writes the checksum behind the records of a block.
fn seal_leaf(block: &mut [u8], seed: InodeSeed) -> Option<()> {
    let tail = block.len().checked_sub(LEAF_TAIL)?;
    if planted(Mistake::NoLeafChecksum) {
        return Some(());
    }
    let sum = seed.block_prefix(block.get(..tail)?);
    put(block, tail, [0, 0, 0, 0, 12, 0, 0, 0xde])?;

    put(block, tail + 8, sum.to_le_bytes())
}
