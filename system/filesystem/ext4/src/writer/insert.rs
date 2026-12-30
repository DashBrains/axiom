//! Finds a logical block in an extent tree, and puts written blocks there.
//! Format source: "The Contents of inode.i_block", Linux ext4 documentation,
//! read 2026-12-29.

use core::ops::Range;

use crate::cache::{Block, Kind as BlockKind};
use crate::checksum::InodeSeed;
use crate::disk_bytes::Bytes;
use crate::extent::{
    ENTRY, ExtentRun, HEADER, INITIALIZED_MAX, LOGICAL_END, MAX_DEPTH, index_entry, node_entries,
};
use crate::mistake::{Mistake, planted};
use crate::{Corruption, Inode, InodeNumber, Volume};

use super::allocate::Wanted;
use super::device::{BlockWrite, Live};
use super::edit::{Edit, put};
use super::free::Work;
use super::tree::{NodeVisit, entries_of, node_source};
use super::{WritableVolume, WriteError};

/// Entries in the root, which lies in the inode.
const ROOT_ROOM: usize = 4;
const ROOT_BYTES: usize = 60;
/// Nodes on the longest path, with the root.
const LEVELS: usize = MAX_DEPTH as usize + 1;

type Entry = [u8; ENTRY];

/// One node on the way down to a logical block.
#[derive(Clone, Copy)]
struct Stop {
    /// `None` for the root in the inode.
    block: Option<u64>,
    depth: u8,
    entries: usize,
    /// The first logical block that the parent names for this node.
    key: u64,
    /// The entry that the way takes. In a leaf without the block, the place
    /// where its extent belongs.
    at: usize,
}

/// What a file has at a logical block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Found {
    Written(ExtentRun),
    Unwritten(ExtentRun),
    /// Nothing, up to this logical block.
    Hole(u64),
}

/// A logical block of a file, and the way to it.
pub(super) struct Position {
    stops: [Stop; LEVELS],
    /// The number of nodes on the way.
    length: usize,
    pub(super) found: Found,
    /// The extents next to the block in the same leaf.
    before: Option<ExtentRun>,
    after: Option<ExtentRun>,
}

/// New entries in the place of some old ones, all in one node.
struct Splice {
    at: usize,
    removed: usize,
    added: [Entry; 3],
    length: usize,
}

impl Splice {
    fn new(at: usize, removed: usize) -> Self {
        Self {
            at,
            removed,
            added: [[0; ENTRY]; 3],
            length: 0,
        }
    }

    /// `None` with more than three entries.
    fn push(&mut self, entry: Entry) -> Option<()> {
        *self.added.get_mut(self.length)? = entry;
        self.length += 1;

        Some(())
    }

    /// The number of entries of a node that had `entries`.
    fn total(&self, entries: usize) -> usize {
        (entries + self.length).saturating_sub(self.removed)
    }

    /// The entry with this number after the change.
    fn entry(&self, old: &[Entry], index: usize) -> Option<Entry> {
        if index < self.at {
            return old.get(index).copied();
        }
        if index < self.at + self.length {
            return self.added.get(index - self.at).copied();
        }

        old.get(index - self.length + self.removed).copied()
    }
}

/// A part of the entries after a [`Splice`], for one node.
struct Part<'a> {
    old: &'a [Entry],
    splice: &'a Splice,
    entries: Range<usize>,
    depth: u8,
    room: usize,
}

/// What an insertion did to the tree.
pub(super) struct Inserted {
    /// The new root, if it changed.
    pub(super) root: Option<[u8; ROOT_BYTES]>,
    /// New blocks of the tree.
    pub(super) nodes: u32,
}

impl Position {
    /// The physical block that continues the extent before this one.
    pub(super) fn goal(&self) -> Option<u64> {
        self.before.as_ref().map(|run| run.physical.end)
    }

    /// The most new nodes that one more run needs here. `None` if the tree would
    /// be too deep.
    pub(super) fn most_new_nodes(&self, block_bytes: usize) -> Option<usize> {
        let growth = match &self.found {
            Found::Hole(_) => 1,
            Found::Written(_) | Found::Unwritten(_) => 2,
        };

        self.new_nodes(growth, block_bytes)
    }

    /// The nodes that split, and the block for the entries of a full root.
    fn new_nodes(&self, mut growth: usize, block_bytes: usize) -> Option<usize> {
        let room = room_of(block_bytes);
        for (nodes, stop) in self.stops.iter().take(self.length).rev().enumerate() {
            let Some(_) = stop.block else {
                if stop.entries + growth <= ROOT_ROOM {
                    return Some(nodes);
                }
                return (stop.depth < MAX_DEPTH).then_some(nodes + 1);
            };
            if stop.entries + growth <= room {
                return Some(nodes);
            }
            growth = 1;
        }

        None
    }

    fn leaf(&self) -> Option<&Stop> {
        self.stops.get(self.length.checked_sub(1)?)
    }

    /// The entries that make `run` a written part of the file. In an unwritten
    /// extent, `run` is a part of it.
    fn splice(&self, run: &ExtentRun) -> Option<Splice> {
        let at = self.leaf()?.at;
        let (front, back) = match &self.found {
            Found::Hole(end) if run.logical.end <= *end => (None, None),
            Found::Unwritten(old) if planted(Mistake::ConvertWholeExtent) => {
                let mut splice = Splice::new(at, 1);
                splice.push(extent(&ExtentRun {
                    unwritten: false,
                    ..old.clone()
                })?)?;
                return Some(splice);
            }
            Found::Unwritten(old) => {
                let front = run.logical.start.checked_sub(old.logical.start)?;
                let back = old.logical.end.checked_sub(run.logical.end)?;
                let front = ExtentRun {
                    logical: old.logical.start..run.logical.start,
                    physical: old.physical.start..old.physical.start + front,
                    unwritten: true,
                };
                let back = ExtentRun {
                    logical: run.logical.end..old.logical.end,
                    physical: old.physical.end - back..old.physical.end,
                    unwritten: true,
                };
                (Some(front), Some(back))
            }
            Found::Hole(_) | Found::Written(_) => return None,
        };
        let removed = usize::from(matches!(self.found, Found::Unwritten(_)));
        let front = front.filter(|run| !run.logical.is_empty());
        let back = back.filter(|run| !run.logical.is_empty());

        let mut splice = Splice::new(at, removed);
        let mut run = run.clone();
        if front.is_none()
            && let Some(before) = self.before.as_ref().filter(|before| joins(before, &run))
        {
            run.logical.start = before.logical.start;
            run.physical.start = before.physical.start;
            splice.at -= 1;
            splice.removed += 1;
        }
        if back.is_none()
            && let Some(after) = self.after.as_ref().filter(|after| joins(&run, after))
        {
            run.logical.end = after.logical.end;
            run.physical.end = after.physical.end;
            splice.removed += 1;
        }
        for part in [front, Some(run), back].into_iter().flatten() {
            splice.push(extent(&part)?)?;
        }

        Some(splice)
    }
}

/// True if two written runs can be one extent.
pub(super) fn joins(before: &ExtentRun, after: &ExtentRun) -> bool {
    let length = after.logical.end - before.logical.start;

    !before.unwritten
        && !after.unwritten
        && before.logical.end == after.logical.start
        && before.physical.end == after.physical.start
        && length <= u64::from(INITIALIZED_MAX)
}

impl<D: BlockWrite> Volume<Live<D>> {
    /// Finds what the file has at a logical block. Checks all entries of each
    /// node on the way.
    pub(super) fn find(
        &mut self,
        logical: u64,
        work: &mut Work<'_>,
    ) -> Result<Position, WriteError> {
        const EMPTY: Stop = Stop {
            block: None,
            depth: 0,
            entries: 0,
            key: 0,
            at: 0,
        };
        let inode = work.inode;
        let mut stops = [EMPTY; LEVELS];
        let mut block = None;
        let mut depth = inode.extent_depth().map_err(WriteError::from_read)?;
        let mut range = 0..LOGICAL_END;
        for (index, stop) in stops.iter_mut().enumerate() {
            let damage = WriteError::Corrupted(match block {
                Some(block) => Corruption::Extent(block),
                None => inode.corrupt(),
            });
            let slot = self.visit_node(NodeVisit {
                inode,
                block,
                depth,
                walk: &mut *work.budget,
            })?;
            let entries = entries_of(self.node_bytes(inode, slot)?).ok_or(damage)?;
            let geometry = &self.sb.geometry;
            *stop = Stop {
                block,
                depth,
                entries: entries.len(),
                key: range.start,
                at: 0,
            };

            if depth == 0 {
                let mut before = None;
                let mut found = None;
                let mut after = None;
                let mut end = range.start;
                for entry in entries {
                    let run = ExtentRun::parse(Bytes(entry), geometry).ok_or(damage)?;
                    if run.logical.start < end || run.logical.end > range.end {
                        return Err(damage);
                    }
                    end = run.logical.end;
                    if run.logical.contains(&logical) {
                        found = Some(run);
                    } else if run.logical.end <= logical {
                        stop.at += 1;
                        before = Some(run);
                    } else {
                        after.get_or_insert(run);
                    }
                }
                let hole = after.as_ref().map_or(range.end, |run| run.logical.start);

                return Ok(Position {
                    length: index + 1,
                    stops,
                    found: match found {
                        Some(run) if run.unwritten => Found::Unwritten(run),
                        Some(run) => Found::Written(run),
                        None => Found::Hole(hole),
                    },
                    before,
                    after,
                });
            }

            let mut child = None;
            let mut next = range.end;
            let mut previous = None;
            for (at, entry) in entries.iter().enumerate() {
                let (key, physical) = index_entry(Bytes(entry), geometry).ok_or(damage)?;
                if !range.contains(&key) || previous.is_some_and(|previous| previous >= key) {
                    return Err(damage);
                }
                previous = Some(key);
                // In front of the first key, the first node gets a lower one.
                if key <= logical || at == 0 {
                    child = Some((key, physical));
                    stop.at = at;
                } else {
                    next = next.min(key);
                }
            }
            let (key, physical) = child.ok_or(damage)?;
            block = Some(physical);
            range = key..next;
            depth -= 1;
        }

        // A depth above the limit is refused before the first node.
        Err(WriteError::Corrupted(inode.corrupt()))
    }
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Adds a written run to the tree, in the hole or the unwritten extent at
    /// this position. The caller puts the new root into the inode, and counts
    /// the new nodes.
    pub(super) fn insert(
        &mut self,
        (position, run): (&Position, &ExtentRun),
        work: &mut Work<'_>,
    ) -> Result<Inserted, WriteError> {
        let inode = work.inode;
        let damage = WriteError::Corrupted(inode.corrupt());
        let seed = inode.seed.ok_or(damage)?;
        let block_bytes = self.reader.sb.geometry.block_bytes();
        let mut splice = position.splice(run).ok_or(damage)?;
        let growth = splice.length.saturating_sub(splice.removed);
        let nodes = position
            .new_nodes(growth, block_bytes)
            .ok_or(WriteError::NoSpace)?;
        let mut fresh = [0; LEVELS];
        for block in fresh.iter_mut().take(nodes) {
            let wanted = Wanted {
                goal: None,
                near: self.group_of_inode(inode),
                length: 1,
            };
            *block = self.allocate(wanted, work.budget)?.start;
        }
        let mut inserted = Inserted {
            root: None,
            // At most one for each level.
            nodes: u32::try_from(nodes).map_err(|_| damage)?,
        };

        let mut fresh = fresh.into_iter().take(nodes);
        let mut stops = position.stops.iter().take(position.length).rev().peekable();
        while let Some(stop) = stops.next() {
            let total = splice.total(stop.entries);
            let Some(block) = stop.block else {
                let mut root = inode.block_field;
                let old = entries_of(&inode.block_field).ok_or(damage)?;
                let mut part = Part {
                    old,
                    splice: &splice,
                    entries: 0..total,
                    depth: stop.depth,
                    room: ROOT_ROOM,
                };
                if total <= ROOT_ROOM {
                    write_part(&mut root, &part).ok_or(damage)?;
                } else {
                    // All entries move into a block, which has room for them.
                    let block = fresh.next().ok_or(damage)?;
                    part.room = room_of(block_bytes);
                    let image = self.reader.create_block(block, inode.corrupt())?;
                    write_part(image, &part)
                        .and_then(|()| seal_node(image, seed))
                        .ok_or(damage)?;
                    let key = first_key(old, &splice, 0).ok_or(damage)?;
                    let mut only = Splice::new(0, 0);
                    only.push(index(key, block)).ok_or(damage)?;
                    let above = Part {
                        old: &[],
                        splice: &only,
                        entries: 0..1,
                        depth: stop.depth + 1,
                        room: ROOT_ROOM,
                    };
                    write_part(&mut root, &above).ok_or(damage)?;
                }
                inserted.root = Some(root);
                break;
            };

            let parent = stops.peek().ok_or(damage)?;
            let second = if total > room_of(block_bytes) {
                fresh.next()
            } else {
                None
            };
            let change = NodeChange {
                stop,
                splice: &splice,
                block,
                second,
            };
            let keys = self.write_node_parts(&change, work)?;
            // A node that keeps its key and its size changes nothing above.
            if keys.right.is_none() && (keys.left == stop.key || planted(Mistake::KeepHighKey)) {
                break;
            }
            splice = Splice::new(parent.at, 1);
            splice.push(index(keys.left, block)).ok_or(damage)?;
            if let Some((key, block)) = keys.right {
                splice.push(index(key, block)).ok_or(damage)?;
            }
        }

        Ok(inserted)
    }

    /// Changes the entries of one node. With a second block, half of them go
    /// there.
    fn write_node_parts(
        &mut self,
        change: &NodeChange<'_>,
        work: &mut Work<'_>,
    ) -> Result<Keys, WriteError> {
        let NodeChange {
            stop,
            splice,
            block,
            second,
        } = *change;
        let inode = work.inode;
        let corrupt = Corruption::Extent(block);
        let damage = WriteError::Corrupted(corrupt);
        let seed = inode.seed.ok_or(damage)?;
        let room = room_of(self.reader.sb.geometry.block_bytes());
        self.check_written(block, work)?;

        let source = node_source(inode);
        let image = self.reader.edit(Edit {
            block: Block {
                physical: block,
                kind: BlockKind::Extent(inode.id),
            },
            valid: |bytes: &[u8]| node_entries(Bytes(bytes), stop.depth, &source).is_some(),
            damage: corrupt,
            budget: work.budget,
        })?;
        self.scratch.copy_from_slice(image);
        let old = entries_of(&self.scratch).ok_or(damage)?;
        let total = splice.total(old.len());
        let half = if second.is_some() { total / 2 } else { total };
        let mut part = Part {
            old,
            splice,
            entries: 0..half,
            depth: stop.depth,
            room,
        };
        write_part(image, &part)
            .and_then(|()| seal_node(image, seed))
            .ok_or(damage)?;
        let left = first_key(old, splice, 0).ok_or(damage)?;
        let Some(second) = second else {
            return Ok(Keys { left, right: None });
        };

        part.entries = half..total;
        let image = self.reader.create_block(second, corrupt)?;
        write_part(image, &part)
            .and_then(|()| seal_node(image, seed))
            .ok_or(damage)?;
        let key = first_key(old, splice, half).ok_or(damage)?;

        Ok(Keys {
            left,
            right: Some((key, second)),
        })
    }

    pub(super) fn group_of_inode(&self, inode: &Inode) -> u32 {
        self.group_of_number(inode.id.number)
    }

    pub(super) fn group_of_number(&self, number: InodeNumber) -> u32 {
        (number.0 - 1) / self.reader.sb.geometry.inodes_per_group
    }
}

/// New entries for a node in a block.
struct NodeChange<'a> {
    stop: &'a Stop,
    splice: &'a Splice,
    block: u64,
    /// The block for the second half of the entries, if one is too small.
    second: Option<u64>,
}

/// The first logical blocks of a changed node, and of the new one behind it.
struct Keys {
    left: u64,
    right: Option<(u64, u64)>,
}

/// The root of a new tree, with at most one extent.
pub(super) fn new_root(run: Option<&ExtentRun>) -> Option<[u8; ROOT_BYTES]> {
    let mut splice = Splice::new(0, 0);
    if let Some(run) = run {
        splice.push(extent(run)?)?;
    }
    let mut root = [0; ROOT_BYTES];
    write_part(
        &mut root,
        &Part {
            old: &[],
            splice: &splice,
            entries: 0..splice.length,
            depth: 0,
            room: ROOT_ROOM,
        },
    )?;

    Some(root)
}

/// Entries in a block, before the checksum.
fn room_of(block_bytes: usize) -> usize {
    (block_bytes - HEADER - 4) / ENTRY
}

/// Writes the head and the entries of a node. Everything behind them becomes
/// zeros.
fn write_part(node: &mut [u8], part: &Part<'_>) -> Option<()> {
    let Part {
        old,
        splice,
        ref entries,
        depth,
        room,
    } = *part;
    if entries.len() > room {
        return None;
    }
    put(node, 0, 0xf30a_u16.to_le_bytes())?;
    put(node, 2, u16::try_from(entries.len()).ok()?.to_le_bytes())?;
    put(node, 4, u16::try_from(room).ok()?.to_le_bytes())?;
    put(node, 6, u16::from(depth).to_le_bytes())?;
    let body = node.get_mut(HEADER..)?;
    body.fill(0);
    for (place, index) in body.as_chunks_mut().0.iter_mut().zip(entries.clone()) {
        *place = splice.entry(old, index)?;
    }

    Some(())
}

fn seal_node(node: &mut [u8], seed: InodeSeed) -> Option<()> {
    if planted(Mistake::NoNewNodeChecksum) {
        return Some(());
    }
    let tail = HEADER + ENTRY * usize::from(Bytes(node).u16(4)?);
    let sum = seed.block_prefix(node.get(..tail)?);

    put(node, tail, sum.to_le_bytes())
}

/// The first logical block of the entry with this number after a change.
fn first_key(old: &[Entry], splice: &Splice, at: usize) -> Option<u64> {
    let entry = splice.entry(old, at)?;

    Bytes(&entry).u32(0).map(u64::from)
}

/// `None` if a field does not hold the run.
fn extent(run: &ExtentRun) -> Option<Entry> {
    let length = u16::try_from(run.logical.end.checked_sub(run.logical.start)?).ok()?;
    let most = INITIALIZED_MAX - u16::from(run.unwritten);
    if length == 0 || length > most {
        return None;
    }
    let raw = if run.unwritten {
        length + INITIALIZED_MAX
    } else {
        length
    };
    let logical = u32::try_from(run.logical.start).ok()?;
    let [a, b, c, d, e, f, ..] = run.physical.start.to_le_bytes();
    let mut entry = [0; ENTRY];
    put(&mut entry, 0, logical.to_le_bytes())?;
    put(&mut entry, 4, raw.to_le_bytes())?;
    put(&mut entry, 6, [e, f])?;
    put(&mut entry, 8, [a, b, c, d])?;

    Some(entry)
}

fn index(logical: u64, block: u64) -> Entry {
    let [a, b, c, d, ..] = logical.to_le_bytes();
    let [e, f, g, h, i, j, ..] = block.to_le_bytes();

    [a, b, c, d, e, f, g, h, i, j, 0, 0]
}
