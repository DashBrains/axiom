//! Removes blocks from the end of an extent tree, in steps of bounded work.
//! Format source: "The Contents of inode.i_block", Linux ext4 documentation,
//! read 2026-12-29.

use core::ops::Range;

use crate::cache::{Block, Budget, Kind as BlockKind, Slot};
use crate::disk_bytes::Bytes;
use crate::extent::{
    ENTRY, ExtentRun, HEADER, INITIALIZED_MAX, LOGICAL_END, MAX_DEPTH, Source, index_entry,
    node_entries,
};
use crate::geometry::Geometry;
use crate::mistake::{Mistake, planted};
use crate::{Corruption, Inode, Kind, Volume};

use super::device::{BlockWrite, Live};
use super::edit::{Edit, RecordEdit, put};
use super::free::Work;
use super::space::{Contents, FREED, Freed};
use super::{Progress, WritableVolume, WriteError};

/// Groups whose bitmaps one step changes.
const GROUPS: usize = 16;
/// Leaves that one step enters.
const LEAVES: usize = 16;
/// Visits for the way down, also to later leaves. The bitmaps, descriptors, and
/// changed nodes of a step need the others of an operation.
const WALK: u16 = 56;
/// Visits for one level down: the parent and the child, and the child again if
/// it is a leaf.
const DESCENT: u8 = 3;
const NODES: usize = MAX_DEPTH as usize;

/// A node on the path to the last block of the file.
#[derive(Clone, Debug)]
struct Level {
    /// `None` for the root in the inode.
    block: Option<u64>,
    depth: u8,
    /// The entries that stay.
    entries: usize,
    /// The logical blocks that these entries can cover.
    range: Range<u64>,
    /// The length of the last extent, if this step cut it.
    cut: Option<u16>,
    changed: bool,
}

impl Level {
    const EMPTY: Self = Self {
        block: None,
        depth: 0,
        entries: 0,
        range: 0..0,
        cut: None,
        changed: false,
    };

    fn corrupt(&self, inode: &Inode) -> Corruption {
        match self.block {
            Some(block) => Corruption::Extent(block),
            None => inode.corrupt(),
        }
    }

    fn visit<'a>(&self, inode: &'a Inode, walk: &'a mut Budget) -> NodeVisit<'a> {
        NodeVisit {
            inode,
            block: self.block,
            depth: self.depth,
            walk,
        }
    }

    /// Drops the last entry, which covered the blocks from `start` on.
    fn remove_last(&mut self, start: u64) {
        self.entries -= 1;
        self.range.end = start;
        self.cut = None;
        self.changed = true;
    }
}

/// The path from the root down.
struct Path {
    root: Level,
    nodes: [Level; NODES],
    /// Nodes below the root.
    length: usize,
}

impl Path {
    fn last(&mut self) -> &mut Level {
        self.length
            .checked_sub(1)
            .and_then(|index| self.nodes.get_mut(index))
            .unwrap_or(&mut self.root)
    }

    /// `None` if the path is longer than any valid tree.
    fn push(&mut self, level: Level) -> Option<()> {
        *self.nodes.get_mut(self.length)? = level;
        self.length += 1;

        Some(())
    }

    /// The nodes below the root that stay and differ from the disk.
    fn changed(&self) -> impl Iterator<Item = &Level> {
        self.nodes
            .iter()
            .take(self.length)
            .filter(|level| level.changed)
    }
}

/// The groups of the freed blocks.
struct GroupSet {
    groups: [u32; GROUPS],
    length: usize,
}

impl GroupSet {
    /// True if the next extent fits, with all nodes that become empty with it.
    fn has_room(&self, nodes: usize) -> bool {
        self.length + 1 + nodes <= GROUPS
    }

    fn add(&mut self, group: u32) {
        if self.groups.iter().take(self.length).any(|&g| g == group) {
            return;
        }
        if let Some(place) = self.groups.get_mut(self.length) {
            *place = group;
            self.length += 1;
        }
    }
}

struct Cut {
    path: Path,
    groups: GroupSet,
    leaves: usize,
    walk: Budget,
    /// The first logical block that goes.
    keep: u64,
    blocks: u64,
}

/// What a step left of a leaf.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Leaf {
    Empty,
    /// Its last block stays.
    Done,
    /// The step has done as much as it may.
    Full,
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Frees blocks of the file from the logical block `keep` on, and removes
    /// their extents and empty nodes. The operation then has a valid tree, and
    /// `Done` says that no block is left to free.
    pub(super) fn cut_tree(
        &mut self,
        keep: u64,
        work: &mut Work<'_>,
    ) -> Result<Progress, WriteError> {
        let inode = work.inode;
        let mut cut = Cut {
            path: Path {
                root: root(inode)?,
                nodes: [Level::EMPTY; NODES],
                length: 0,
            },
            groups: GroupSet {
                groups: [0; GROUPS],
                length: 0,
            },
            leaves: 0,
            walk: Budget::with(WALK),
            keep,
            blocks: 0,
        };
        let progress = self.free_from_end(inode, &mut cut)?;
        if cut.blocks == 0 {
            return Ok(progress);
        }

        self.mark_free(work)?;
        for level in cut.path.changed() {
            self.write_node(level, work)?;
        }
        let unit = u64::from(self.reader.sb.geometry.block_size / inode.block_unit);
        let blocks = inode
            .blocks
            .checked_sub(cut.blocks * unit)
            .ok_or(WriteError::Corrupted(inode.corrupt()))?;
        self.reader.edit_inode(RecordEdit {
            inode,
            apply: |record: &mut [u8]| {
                let root = &cut.path.root;
                if root.changed {
                    shorten_node(record.get_mut(0x28..0x64)?, root)?;
                }
                if planted(Mistake::KeepInodeBlocks) {
                    return Some(());
                }
                let [a, b, c, d, e, f, ..] = blocks.to_le_bytes();
                put(record, 0x1c, [a, b, c, d])?;
                put(record, 0x74, [e, f])
            },
            budget: work.budget,
        })?;

        Ok(progress)
    }

    /// Walks back from the last block. Between two steps no node is empty.
    fn free_from_end(&mut self, inode: &Inode, cut: &mut Cut) -> Result<Progress, WriteError> {
        loop {
            let level = cut.path.last();
            if level.entries == 0 {
                let Some(block) = level.block else {
                    return Ok(Progress::Done);
                };
                let start = level.range.start;
                self.space.free(Freed {
                    start: block,
                    length: 1,
                    contents: Contents::Metadata,
                })?;
                cut.groups.add(self.space.group_of(block));
                cut.blocks += 1;
                cut.path.length -= 1;
                cut.path.last().remove_last(start);
                continue;
            }

            if level.depth > 0 {
                let leaf = level.depth == 1;
                if !cut.walk.fits(DESCENT) || (leaf && cut.leaves == LEAVES) {
                    return Ok(Progress::More);
                }
                let parent = level.visit(inode, &mut cut.walk);
                let child = self.reader.last_child(parent, level)?;
                cut.leaves += usize::from(leaf);
                cut.path
                    .push(child)
                    .ok_or(WriteError::Corrupted(inode.corrupt()))?;
                continue;
            }

            match self.cut_leaf(inode, cut)? {
                Leaf::Done => return Ok(Progress::Done),
                Leaf::Full => return Ok(Progress::More),
                Leaf::Empty => {}
            }
        }
    }

    /// Frees extents of the last leaf from its end.
    fn cut_leaf(&mut self, inode: &Inode, cut: &mut Cut) -> Result<Leaf, WriteError> {
        let nodes = cut.path.length;
        let level = cut.path.last();
        let damage = WriteError::Corrupted(level.corrupt(inode));
        let contents = if inode.metadata.kind == Kind::Directory {
            Contents::Metadata
        } else {
            Contents::Data
        };
        let slot = self.reader.visit_node(level.visit(inode, &mut cut.walk))?;
        let bytes = self.reader.node_bytes(inode, slot)?;
        let entries = entries_of(bytes).ok_or(damage)?;
        while let Some(last) = level.entries.checked_sub(1) {
            let geometry = &self.reader.sb.geometry;
            let entry = entries.get(last).ok_or(damage)?;
            let run = ExtentRun::parse(Bytes(entry), geometry).ok_or(damage)?;
            if run.logical.start < level.range.start || run.logical.end > level.range.end {
                return Err(damage);
            }
            let start = run.logical.start;
            let end = level
                .cut
                .map_or(run.logical.end, |left| start + u64::from(left));
            if end <= cut.keep {
                return Ok(Leaf::Done);
            }
            if !cut.groups.has_room(nodes) || self.space.operation().len() + 1 + nodes > FREED {
                return Ok(Leaf::Full);
            }

            let past = run.physical.start + (end - start);
            let group = self.space.group_of(past - 1);
            let kept = if planted(Mistake::FreeKeptBlocks) {
                0
            } else {
                cut.keep.saturating_sub(start)
            };
            let first = (run.physical.start + kept).max(geometry.group_range(group).start);
            // At most one group.
            let length = u32::try_from(past - first).map_err(|_| damage)?;
            self.space.free(Freed {
                start: first,
                length,
                contents,
            })?;
            cut.groups.add(group);
            cut.blocks += u64::from(length);
            // At most 32,768 blocks.
            let left = u16::try_from(first - run.physical.start).map_err(|_| damage)?;
            if left == 0 {
                level.remove_last(start);
            } else {
                level.cut = Some(left);
                level.changed = true;
            }
        }

        Ok(Leaf::Empty)
    }

    fn write_node(&mut self, level: &Level, work: &mut Work<'_>) -> Result<(), WriteError> {
        let inode = work.inode;
        let damage = level.corrupt(inode);
        let block = level.block.ok_or(WriteError::Corrupted(damage))?;
        self.check_written(block, work)?;

        let source = node_source(inode);
        let image = self.reader.edit(Edit {
            block: Block {
                physical: block,
                kind: BlockKind::Extent(inode.id),
            },
            valid: |bytes: &[u8]| node_entries(Bytes(bytes), level.depth, &source).is_some(),
            damage,
            budget: work.budget,
        })?;
        shorten_node(image, level)
            .and_then(|()| {
                if planted(Mistake::NoNodeChecksum) {
                    return Some(());
                }
                let tail = HEADER + ENTRY * usize::from(Bytes(image).u16(4)?);
                let sum = inode.seed?.block_prefix(image.get(..tail)?);
                put(image, tail, sum.to_le_bytes())
            })
            .ok_or(WriteError::Corrupted(damage))
    }
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Reads and checks a node. `None` stands for the root in the inode.
    pub(super) fn visit_node(&mut self, visit: NodeVisit<'_>) -> Result<Option<Slot>, WriteError> {
        let NodeVisit {
            inode,
            block,
            depth,
            walk,
        } = visit;
        let Some(physical) = block else {
            return Ok(None);
        };
        let place = Block {
            physical,
            kind: BlockKind::Extent(inode.id),
        };
        let slot = self.visit(place, walk).map_err(WriteError::from_read)?;
        node_entries(
            Bytes(self.node_bytes(inode, Some(slot))?),
            depth,
            &node_source(inode),
        )
        .ok_or(WriteError::Corrupted(Corruption::Extent(physical)))?;
        self.cache.confirm(slot);

        Ok(Some(slot))
    }

    pub(super) fn node_bytes<'a>(
        &'a self,
        inode: &'a Inode,
        slot: Option<Slot>,
    ) -> Result<&'a [u8], WriteError> {
        match slot {
            Some(slot) => self
                .cache
                .bytes(slot, self.sb.geometry.block_bytes())
                .map_err(WriteError::from_read),
            None => Ok(&inode.block_field),
        }
    }

    /// The node below the last entry that stays in `level`.
    fn last_child(&mut self, parent: NodeVisit<'_>, level: &Level) -> Result<Level, WriteError> {
        let NodeVisit {
            inode,
            block,
            depth,
            walk,
        } = parent;
        let damage = WriteError::Corrupted(level.corrupt(inode));
        let slot = self.visit_node(NodeVisit {
            inode,
            block,
            depth,
            walk: &mut *walk,
        })?;
        let entry = entries_of(self.node_bytes(inode, slot)?)
            .and_then(|entries| entries.get(level.entries.checked_sub(1)?))
            .ok_or(damage)?;
        let (logical, physical) = index_entry(Bytes(entry), &self.sb.geometry)
            .filter(|(logical, _)| level.range.contains(logical))
            .ok_or(damage)?;

        let depth = level.depth.checked_sub(1).ok_or(damage)?;
        let block = Some(physical);
        let slot = self.visit_node(NodeVisit {
            inode,
            block,
            depth,
            walk,
        })?;
        let entries = entries_of(self.node_bytes(inode, slot)?).ok_or(damage)?;

        Ok(Level {
            block,
            depth,
            entries: entries.len(),
            range: logical..level.range.end,
            cut: None,
            changed: false,
        })
    }
}

pub(super) struct NodeVisit<'a> {
    pub(super) inode: &'a Inode,
    pub(super) block: Option<u64>,
    pub(super) depth: u8,
    pub(super) walk: &'a mut Budget,
}

/// The root of a file, or of a directory or a link that is being removed. All
/// of them can be empty then.
fn root(inode: &Inode) -> Result<Level, WriteError> {
    let damage = WriteError::Corrupted(inode.corrupt());
    let depth = inode.extent_depth().map_err(|_| damage)?;
    let source = Source::Root { kind: Kind::File };
    let entries = node_entries(Bytes(&inode.block_field), depth, &source).ok_or(damage)?;

    Ok(Level {
        block: None,
        depth,
        entries: entries.len() / ENTRY,
        range: 0..LOGICAL_END,
        cut: None,
        changed: false,
    })
}

/// True if the tree of the inode has no block left.
pub(super) fn is_empty(inode: &Inode) -> Result<bool, WriteError> {
    root(inode).map(|root| root.entries == 0)
}

/// Checks the root and all its entries. They must be in order, lie inside the
/// volume, have no block twice, and need no more blocks than the inode counts.
pub(super) fn check_root(inode: &Inode, geometry: &Geometry) -> Result<(), WriteError> {
    let damage = WriteError::Corrupted(inode.corrupt());
    let depth = root(inode)?.depth;
    let entries = entries_of(&inode.block_field).ok_or(damage)?;

    let mut end = 0;
    let mut least = u64::from(inode.attribute_block != 0);
    for (index, entry) in entries.iter().enumerate() {
        let (logical, physical) = root_entry(entry, depth, geometry).ok_or(damage)?;
        let twice = entries
            .iter()
            .take(index)
            .filter_map(|other| root_entry(other, depth, geometry))
            .any(|(_, other)| other.start < physical.end && physical.start < other.end);
        if logical.start < end
            || logical.end > LOGICAL_END
            || twice
            || physical.contains(&inode.attribute_block)
        {
            return Err(damage);
        }
        end = logical.end;
        // Below an index entry are a node of each level and one extent or more.
        least += physical.end - physical.start + u64::from(depth);
    }
    if inode.blocks < least * u64::from(geometry.block_size / inode.block_unit) {
        return Err(damage);
    }

    Ok(())
}

/// The first logical blocks of an entry of the root, and the blocks that it
/// names.
fn root_entry(entry: &[u8], depth: u8, geometry: &Geometry) -> Option<(Range<u64>, Range<u64>)> {
    if depth == 0 {
        return ExtentRun::parse(Bytes(entry), geometry).map(|run| (run.logical, run.physical));
    }
    let (logical, physical) = index_entry(Bytes(entry), geometry)?;

    Some((logical..logical + 1, physical..physical + 1))
}

pub(super) fn node_source(inode: &Inode) -> Source {
    Source::Block {
        seed: inode.seed,
        checked: false,
    }
}

/// The entries of a node whose head was checked.
pub(super) fn entries_of(node: &[u8]) -> Option<&[[u8; ENTRY]]> {
    let count = usize::from(Bytes(node).u16(2)?);

    node.get(HEADER..)?.as_chunks().0.get(..count)
}

/// Writes the number of entries and the length of the last one. The bytes of
/// removed entries become zeros. An empty root has depth 0.
fn shorten_node(node: &mut [u8], level: &Level) -> Option<()> {
    let old = usize::from(Bytes(node).u16(2)?);
    let end = HEADER + ENTRY * level.entries;
    node.get_mut(end..HEADER + ENTRY * old)?.fill(0);
    put(node, 2, u16::try_from(level.entries).ok()?.to_le_bytes())?;
    if level.entries == 0 {
        put(node, 6, [0; 2])?;
    }

    if let Some(left) = level.cut.filter(|_| !planted(Mistake::KeepExtentLength)) {
        let at = end.checked_sub(ENTRY)? + 4;
        let unwritten = Bytes(node).u16(at)? > INITIALIZED_MAX;
        let length = if unwritten && !planted(Mistake::ForgetUnwritten) {
            left.checked_add(INITIALIZED_MAX)?
        } else {
            left
        };
        put(node, at, length.to_le_bytes())?;
    }

    Some(())
}
