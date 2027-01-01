//! A bounded in-memory file system: prototype scaffolding behind the
//! [`FileSystem`] protocol.
//!
//! - **Nodes:** a fixed-capacity table of generation-checked slots. A slot
//!   whose generation would wrap is retired.
//! - **Files:** 4 KiB blocks allocated on first write. Unwritten ranges
//!   (holes) have no block and read as zero, and bytes past a file's size in
//!   an allocated block are always zero.
//! - **Directories:** entries kept sorted by name, plus a parent pointer.
//! - **Limits:** every structure has an enforced [`Limits`] entry. All
//!   memory is reserved fallibly before anything changes, so a failed
//!   operation leaves the tree as it was.

use alloc::vec;
use alloc::vec::Vec;

use abi::AxiomError;
use abi::fs::MAX_NAME;

use crate::path::is_valid_name;
use crate::{EntryName, FileSystem, NodeId, NodeKind, Position, Stat};

/// Bytes per file data block.
pub const BLOCK_SIZE: usize = 4096;

/// Enforced capacity limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Live nodes, including the root and unlinked-but-open nodes. At most
    /// `u16::MAX`.
    pub nodes: usize,
    /// Bytes in allocated file blocks, across all files.
    pub data_bytes: u64,
    /// Largest file size.
    pub file_size: u64,
    /// Entries in one directory.
    pub entries_per_directory: usize,
}

/// Current consumption, for statistics and leak checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub nodes: usize,
    pub files: usize,
    pub directories: usize,
    /// Bytes in allocated blocks (a multiple of [`BLOCK_SIZE`]).
    pub data_bytes: u64,
    /// Pins held by open descriptions and directory handles.
    pub pins: usize,
}

#[derive(Clone, Copy)]
struct Name {
    len: u8,
    bytes: [u8; MAX_NAME],
}

impl Name {
    fn new(name: &str) -> Option<Self> {
        if !is_valid_name(name) {
            return None;
        }
        let mut bytes = [0; MAX_NAME];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self {
            len: u8::try_from(name.len()).ok()?,
            bytes,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or(&[])
    }
}

struct Entry {
    name: Name,
    node: NodeId,
}

enum Body {
    File {
        size: u64,
        /// Block `i` holds bytes `[i * BLOCK_SIZE, (i + 1) * BLOCK_SIZE)`.
        blocks: Vec<Option<Vec<u8>>>,
    },
    Directory {
        parent: NodeId,
        /// Sorted by name bytes; names are unique.
        entries: Vec<Entry>,
    },
}

struct Node {
    /// Has a directory entry (the root counts as linked).
    linked: bool,
    pins: u32,
    body: Body,
}

impl Node {
    fn kind(&self) -> NodeKind {
        match self.body {
            Body::File { .. } => NodeKind::File,
            Body::Directory { .. } => NodeKind::Directory,
        }
    }
}

struct Slot {
    /// 0 marks a retired slot.
    generation: u16,
    node: Option<Node>,
}

/// The in-memory file system.
pub struct RamFs {
    limits: Limits,
    slots: Vec<Slot>,
    root: NodeId,
    usage: Usage,
    provision: Provision,
}

/// Runs a fallible allocation for a buffer of the given size. A refusal must
/// leave the buffer unchanged, so the provisioner can retry the allocation.
type Provision = fn(usize, &mut dyn FnMut() -> bool) -> bool;

fn reserve<T>(
    provision: Provision,
    buffer: &mut Vec<T>,
    capacity: usize,
) -> Result<(), AxiomError> {
    if capacity <= buffer.capacity() {
        return Ok(());
    }
    let bytes = capacity
        .checked_mul(size_of::<T>())
        .ok_or(AxiomError::OutOfMemory)?;
    let additional = capacity - buffer.len();
    provision(bytes, &mut || buffer.try_reserve_exact(additional).is_ok())
        .then_some(())
        .ok_or(AxiomError::OutOfMemory)
}

fn reserve_growing<T>(
    provision: Provision,
    buffer: &mut Vec<T>,
    needed: usize,
) -> Result<(), AxiomError> {
    if needed <= buffer.capacity() {
        return Ok(());
    }
    reserve(
        provision,
        buffer,
        needed.max(buffer.capacity().saturating_mul(2)).max(4),
    )
}

fn id(index: usize, generation: u16) -> NodeId {
    NodeId::from_raw((u64::from(generation) << 16) | index as u64)
}

fn split(id: NodeId) -> (usize, u16) {
    let [index0, index1, generation0, generation1, 0, 0, 0, 0] = id.to_raw().to_le_bytes() else {
        // Not an id this file system made: no slot matches generation 0.
        return (usize::MAX, 0);
    };
    (
        usize::from(u16::from_le_bytes([index0, index1])),
        u16::from_le_bytes([generation0, generation1]),
    )
}

fn search(entries: &[Entry], name: &str) -> Result<usize, usize> {
    entries.binary_search_by(|entry| entry.name.as_bytes().cmp(name.as_bytes()))
}

/// A byte count or position within one block, or a block index, as a
/// `usize`. Only a target with smaller pointers than the file-size limit
/// could fail.
fn to_usize(value: u64) -> Result<usize, AxiomError> {
    usize::try_from(value).map_err(|_| AxiomError::NoSpace)
}

/// The block holding byte `position` and the byte's offset within it.
fn locate(position: u64) -> Result<(usize, usize), AxiomError> {
    let block = BLOCK_SIZE as u64;
    Ok((to_usize(position / block)?, to_usize(position % block)?))
}

/// Block index range `[first, last]` covering `[offset, end)`, `end > offset`.
fn block_range(offset: u64, end: u64) -> Result<(usize, usize), AxiomError> {
    Ok((locate(offset)?.0, locate(end - 1)?.0))
}

impl RamFs {
    /// An empty file system: just the root directory.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `limits.nodes` is 0 or more than `u16::MAX`, and
    /// `OutOfMemory` if the node table cannot be reserved.
    pub fn new(limits: Limits) -> Result<Self, AxiomError> {
        Self::with_provision(limits, |_, allocate| allocate())
    }

    /// Creates an empty filesystem with an allocation policy supplied by its owner.
    ///
    /// # Errors
    ///
    /// The same failures as [`Self::new`].
    pub fn with_provision(limits: Limits, provision: Provision) -> Result<Self, AxiomError> {
        if limits.nodes == 0 || limits.nodes > usize::from(u16::MAX) {
            return Err(AxiomError::InvalidArgument);
        }
        let mut slots = Vec::new();
        reserve(provision, &mut slots, limits.nodes)?;
        let root = id(0, 1);
        slots.push(Slot {
            generation: 1,
            node: Some(Node {
                linked: true,
                pins: 0,
                body: Body::Directory {
                    parent: root,
                    entries: Vec::new(),
                },
            }),
        });
        Ok(Self {
            provision,
            limits,
            slots,
            root,
            usage: Usage {
                nodes: 1,
                directories: 1,
                ..Usage::default()
            },
        })
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    pub fn usage(&self) -> Usage {
        self.usage
    }

    fn node(&self, node: NodeId) -> Result<&Node, AxiomError> {
        let (index, generation) = split(node);
        match self.slots.get(index) {
            Some(Slot {
                generation: live,
                node: Some(node),
            }) if *live == generation && generation != 0 => Ok(node),
            _ => Err(AxiomError::NotFound),
        }
    }

    fn node_mut(&mut self, node: NodeId) -> Result<&mut Node, AxiomError> {
        let (index, generation) = split(node);
        match self.slots.get_mut(index) {
            Some(Slot {
                generation: live,
                node: Some(node),
            }) if *live == generation && generation != 0 => Ok(node),
            _ => Err(AxiomError::NotFound),
        }
    }

    /// The entries of a linked directory.
    fn entries(&self, dir: NodeId) -> Result<&Vec<Entry>, AxiomError> {
        match self.node(dir)? {
            Node {
                linked: false,
                body: Body::Directory { .. },
                ..
            } => Err(AxiomError::NotFound),
            Node {
                body: Body::Directory { entries, .. },
                ..
            } => Ok(entries),
            _ => Err(AxiomError::NotDirectory),
        }
    }

    fn entries_mut(&mut self, dir: NodeId) -> Result<&mut Vec<Entry>, AxiomError> {
        match self.node_mut(dir)? {
            Node {
                linked: false,
                body: Body::Directory { .. },
                ..
            } => Err(AxiomError::NotFound),
            Node {
                body: Body::Directory { entries, .. },
                ..
            } => Ok(entries),
            _ => Err(AxiomError::NotDirectory),
        }
    }

    /// Stores a new linked node in a free (or new) slot.
    fn allocate(&mut self, body: Body) -> Result<NodeId, AxiomError> {
        if self.usage.nodes >= self.limits.nodes {
            return Err(AxiomError::NoSpace);
        }
        let index = match self
            .slots
            .iter()
            .position(|slot| slot.node.is_none() && slot.generation != 0)
        {
            Some(index) => index,
            None if self.slots.len() < self.limits.nodes => {
                // Within the capacity reserved by `new`: never reallocates.
                self.slots.push(Slot {
                    generation: 1,
                    node: None,
                });
                self.slots.len() - 1
            }
            None => return Err(AxiomError::NoSpace),
        };
        let slot = self.slots.get_mut(index).ok_or(AxiomError::NoSpace)?;
        match body {
            Body::File { .. } => self.usage.files += 1,
            Body::Directory { .. } => self.usage.directories += 1,
        }
        slot.node = Some(Node {
            linked: true,
            pins: 0,
            body,
        });
        self.usage.nodes += 1;
        Ok(id(index, slot.generation))
    }

    /// Frees a node that has no name and no pins, and its blocks.
    fn destroy(&mut self, node: NodeId) {
        let (index, _) = split(node);
        let Some(slot) = self.slots.get_mut(index) else {
            return;
        };
        let Some(old) = slot.node.take() else {
            return;
        };
        slot.generation = slot.generation.wrapping_add(1);
        self.usage.nodes -= 1;
        match old.body {
            Body::File { blocks, .. } => {
                self.usage.files -= 1;
                let freed = blocks.iter().flatten().count() as u64;
                self.usage.data_bytes -= freed * BLOCK_SIZE as u64;
            }
            Body::Directory { .. } => self.usage.directories -= 1,
        }
    }

    /// Marks a node unnamed, destroying it unless it is pinned.
    fn unlinked(&mut self, node: NodeId) {
        let pinned = match self.node_mut(node) {
            Ok(target) => {
                target.linked = false;
                target.pins > 0
            }
            Err(_) => return,
        };
        if !pinned {
            self.destroy(node);
        }
    }

    /// Checks space in `dir` for one more entry named `name`.
    fn prepare_insert(&mut self, dir: NodeId, name: &str) -> Result<usize, AxiomError> {
        let limit = self.limits.entries_per_directory;
        let provision = self.provision;
        let entries = self.entries_mut(dir)?;
        let position = match search(entries, name) {
            Ok(_) => return Err(AxiomError::AlreadyExists),
            Err(position) => position,
        };
        if entries.len() >= limit {
            return Err(AxiomError::NoSpace);
        }
        let capacity = entries.len() + 1;
        reserve_growing(provision, entries, capacity)?;
        Ok(position)
    }

    fn create_node(&mut self, at: EntryName<'_>, kind: NodeKind) -> Result<NodeId, AxiomError> {
        let EntryName { dir, name } = at;
        let entry_name = Name::new(name).ok_or(AxiomError::InvalidPath)?;
        let position = self.prepare_insert(dir, name)?;
        let body = match kind {
            NodeKind::File => Body::File {
                size: 0,
                blocks: Vec::new(),
            },
            NodeKind::Directory => Body::Directory {
                parent: dir,
                entries: Vec::new(),
            },
        };
        let node = self.allocate(body)?;
        // `prepare_insert` reserved room, so this cannot allocate or fail.
        self.entries_mut(dir)?.insert(
            position,
            Entry {
                name: entry_name,
                node,
            },
        );
        Ok(node)
    }

    /// Removes the entry `name` from `dir` if its node has `kind`.
    fn remove(&mut self, at: EntryName<'_>, kind: NodeKind) -> Result<(), AxiomError> {
        let EntryName { dir, name } = at;
        if !is_valid_name(name) {
            return Err(AxiomError::InvalidPath);
        }
        let entries = self.entries(dir)?;
        let position = search(entries, name).map_err(|_| AxiomError::NotFound)?;
        let target = entries.get(position).ok_or(AxiomError::NotFound)?.node;
        match (&self.node(target)?.body, kind) {
            (Body::File { .. }, NodeKind::File) => {}
            (Body::Directory { entries, .. }, NodeKind::Directory) => {
                if !entries.is_empty() {
                    return Err(AxiomError::NotEmpty);
                }
            }
            (Body::Directory { .. }, NodeKind::File) => return Err(AxiomError::IsDirectory),
            (Body::File { .. }, NodeKind::Directory) => return Err(AxiomError::NotDirectory),
        }
        self.entries_mut(dir)?.remove(position);
        self.unlinked(target);
        Ok(())
    }

    /// Whether `node` is `ancestor` or lies beneath it.
    fn is_within(&self, mut node: NodeId, ancestor: NodeId) -> bool {
        // Parent chains end at the root; the bound guards against a cycle.
        for _ in 0..=self.limits.nodes {
            if node == ancestor {
                return true;
            }
            match self.node(node) {
                Ok(Node {
                    body: Body::Directory { parent, .. },
                    ..
                }) if *parent != node => node = *parent,
                _ => return false,
            }
        }
        true
    }

    /// Verifies the whole structure: usage counts, sorted unique entries,
    /// one entry per linked node, parent pointers, and zeroed bytes past
    /// every file's end. For tests and diagnostics; allocates.
    ///
    /// # Errors
    ///
    /// A description of the first inconsistency found.
    pub fn check(&self) -> Result<(), &'static str> {
        let mut named = vec![0u32; self.slots.len()];
        let mut usage = Usage::default();
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(node) = &slot.node else {
                continue;
            };
            let this = id(index, slot.generation);
            usage.nodes += 1;
            usage.pins += node.pins as usize;
            if !node.linked && node.pins == 0 {
                return Err("an unnamed node has no pins");
            }
            match &node.body {
                Body::File { size, blocks } => {
                    usage.files += 1;
                    if *size > self.limits.file_size {
                        return Err("a file exceeds the size limit");
                    }
                    for (number, block) in blocks.iter().enumerate() {
                        let Some(block) = block else {
                            continue;
                        };
                        usage.data_bytes += BLOCK_SIZE as u64;
                        if block.len() != BLOCK_SIZE {
                            return Err("a block has the wrong length");
                        }
                        let start = (number * BLOCK_SIZE) as u64;
                        let positions = start..;
                        let past_end = block
                            .iter()
                            .zip(positions)
                            .any(|(&byte, position)| position >= *size && byte != 0);
                        if past_end {
                            return Err("bytes past the end of a file are not zero");
                        }
                    }
                }
                Body::Directory { parent, entries } => {
                    usage.directories += 1;
                    if entries.len() > self.limits.entries_per_directory {
                        return Err("a directory exceeds the entry limit");
                    }
                    let sorted_and_unique = entries.is_sorted_by(|before, after| {
                        before.name.as_bytes() < after.name.as_bytes()
                    });
                    if !sorted_and_unique {
                        return Err("directory entries are not sorted and unique");
                    }
                    if this != self.root && node.linked {
                        let parent_has_it = self
                            .entries(*parent)
                            .is_ok_and(|siblings| siblings.iter().any(|e| e.node == this));
                        if !parent_has_it {
                            return Err("a directory's parent does not list it");
                        }
                    }
                    for entry in entries {
                        let child = self
                            .node(entry.node)
                            .map_err(|_| "an entry names a dead node")?;
                        if !child.linked {
                            return Err("an entry names an unlinked node");
                        }
                        let (child_index, _) = split(entry.node);
                        if let Some(count) = named.get_mut(child_index) {
                            *count += 1;
                        }
                    }
                }
            }
        }
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(node) = &slot.node {
                let expected = u32::from(node.linked && index != split(self.root).0);
                if named.get(index) != Some(&expected) {
                    return Err("a linked node is not named exactly once");
                }
            }
        }
        if usage != self.usage {
            return Err("usage counters disagree with the tree");
        }
        if usage.data_bytes > self.limits.data_bytes || usage.nodes > self.limits.nodes {
            return Err("usage exceeds the limits");
        }
        Ok(())
    }
}

impl FileSystem for RamFs {
    fn root(&self) -> NodeId {
        self.root
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        if !is_valid_name(name) {
            return Err(AxiomError::InvalidPath);
        }
        let entries = self.entries(dir)?;
        let position = search(entries, name).map_err(|_| AxiomError::NotFound)?;
        Ok(entries.get(position).ok_or(AxiomError::NotFound)?.node)
    }

    fn open(&mut self, node: NodeId) -> Result<(), AxiomError> {
        let target = self.node_mut(node)?;
        target.pins = target.pins.checked_add(1).ok_or(AxiomError::Busy)?;
        self.usage.pins += 1;
        Ok(())
    }

    fn close(&mut self, node: NodeId) {
        let destroy = match self.node_mut(node) {
            Ok(target) if target.pins > 0 => {
                target.pins -= 1;
                target.pins == 0 && !target.linked
            }
            _ => return,
        };
        self.usage.pins -= 1;
        if destroy {
            self.destroy(node);
        }
    }

    fn open_count(&self) -> usize {
        self.usage.pins
    }

    fn stat(&self, node: NodeId) -> Result<Stat, AxiomError> {
        let node = self.node(node)?;
        let size = match &node.body {
            Body::File { size, .. } => *size,
            Body::Directory { entries, .. } => entries.len() as u64,
        };
        Ok(Stat {
            kind: node.kind(),
            size,
        })
    }

    fn read(&self, at: Position, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        let Body::File { size, blocks } = &self.node(at.node)?.body else {
            return Err(AxiomError::IsDirectory);
        };

        let available = usize::try_from(size.saturating_sub(at.offset)).unwrap_or(usize::MAX);
        let count = buffer.len().min(available);
        let mut done = 0;
        while done < count {
            let (block, within) = locate(at.offset + done as u64)?;
            let take = (BLOCK_SIZE - within).min(count - done);
            let out = buffer
                .get_mut(done..done + take)
                .ok_or(AxiomError::InvalidArgument)?;
            match blocks.get(block).and_then(Option::as_ref) {
                Some(data) => {
                    out.copy_from_slice(
                        data.get(within..within + take)
                            .ok_or(AxiomError::InvalidArgument)?,
                    );
                }
                None => out.fill(0),
            }
            done += take;
        }
        Ok(count)
    }

    fn readdir(
        &self,
        at: Position,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
        let entries = match self.node(at.node)? {
            Node {
                body: Body::Directory { entries, .. },
                ..
            } => entries,
            _ => return Err(AxiomError::NotDirectory),
        };

        let Some(entry) = usize::try_from(at.offset)
            .ok()
            .and_then(|index| entries.get(index))
        else {
            return Ok(None);
        };
        let bytes = entry.name.as_bytes();
        name.get_mut(..bytes.len())
            .ok_or(AxiomError::InvalidArgument)?
            .copy_from_slice(bytes);
        Ok(Some((self.node(entry.node)?.kind(), bytes.len())))
    }

    fn create(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.create_node(EntryName::new(dir, name), NodeKind::File)
    }

    fn mkdir(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.create_node(EntryName::new(dir, name), NodeKind::Directory)
    }

    fn write(&mut self, at: Position, data: &[u8]) -> Result<usize, AxiomError> {
        let Position { node, offset } = at;
        let limits = self.limits;
        let used = self.usage.data_bytes;
        let provision = self.provision;
        let Body::File { size, blocks } = &mut self.node_mut(node)?.body else {
            return Err(AxiomError::IsDirectory);
        };
        if data.is_empty() {
            return Ok(0);
        }

        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= limits.file_size)
            .ok_or(AxiomError::NoSpace)?;
        let (first, last) = block_range(offset, end)?;
        let missing = (first..=last)
            .filter(|&block| blocks.get(block).is_none_or(Option::is_none))
            .count();
        let added = (missing * BLOCK_SIZE) as u64;
        if used + added > limits.data_bytes {
            return Err(AxiomError::NoSpace);
        }

        // Allocate everything before changing anything.
        let mut fresh: Vec<Vec<u8>> = Vec::new();
        reserve(provision, &mut fresh, missing)?;
        for _ in 0..missing {
            let mut block = Vec::new();
            reserve(provision, &mut block, BLOCK_SIZE)?;
            block.resize(BLOCK_SIZE, 0);
            fresh.push(block);
        }
        if last + 1 > blocks.len() {
            reserve_growing(provision, blocks, last + 1)?;
            blocks.resize_with(last + 1, || None);
        }

        let mut copied = 0;
        for block in first..=last {
            let slot = blocks.get_mut(block).ok_or(AxiomError::InvalidArgument)?;
            if slot.is_none() {
                *slot = fresh.pop();
            }
            let Some(target) = slot else {
                return Err(AxiomError::OutOfMemory);
            };

            let block_start = (block * BLOCK_SIZE) as u64;
            let from = to_usize(offset.max(block_start) - block_start)?;
            let to = to_usize(end.min(block_start + BLOCK_SIZE as u64) - block_start)?;
            let take = to - from;
            target
                .get_mut(from..to)
                .ok_or(AxiomError::InvalidArgument)?
                .copy_from_slice(
                    data.get(copied..copied + take)
                        .ok_or(AxiomError::InvalidArgument)?,
                );
            copied += take;
        }
        *size = (*size).max(end);
        self.usage.data_bytes += added;
        Ok(data.len())
    }

    fn truncate(&mut self, node: NodeId, new_size: u64) -> Result<(), AxiomError> {
        if new_size > self.limits.file_size {
            return Err(AxiomError::NoSpace);
        }
        let Body::File { size, blocks } = &mut self.node_mut(node)?.body else {
            return Err(AxiomError::IsDirectory);
        };
        if new_size < *size {
            let (whole_blocks, within) = locate(new_size)?;
            let keep = whole_blocks + usize::from(within != 0);
            let freed = blocks.iter().skip(keep).flatten().count() as u64;
            blocks.truncate(keep);
            if within != 0
                && let Some(Some(last)) = blocks.last_mut()
                && let Some(tail) = last.get_mut(within..)
            {
                tail.fill(0);
            }
            *size = new_size;
            self.usage.data_bytes -= freed * BLOCK_SIZE as u64;
        } else {
            // The bytes gained are zero: holes, or zeroed block tails.
            *size = new_size;
        }
        Ok(())
    }

    fn unlink(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.remove(EntryName::new(dir, name), NodeKind::File)
    }

    fn rmdir(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.remove(EntryName::new(dir, name), NodeKind::Directory)
    }

    fn rename(&mut self, from: EntryName<'_>, to: EntryName<'_>) -> Result<(), AxiomError> {
        let EntryName {
            dir: from_dir,
            name: from_name,
        } = from;
        let EntryName {
            dir: to_dir,
            name: to_name,
        } = to;

        let to_entry_name = Name::new(to_name).ok_or(AxiomError::InvalidPath)?;
        if !is_valid_name(from_name) {
            return Err(AxiomError::InvalidPath);
        }
        let from_entries = self.entries(from_dir)?;
        let source = from_entries
            .get(search(from_entries, from_name).map_err(|_| AxiomError::NotFound)?)
            .ok_or(AxiomError::NotFound)?
            .node;
        let to_entries = self.entries(to_dir)?;
        if from_dir == to_dir && from_name == to_name {
            return Ok(());
        }
        let source_kind = self.node(source)?.kind();
        if source_kind == NodeKind::Directory && self.is_within(to_dir, source) {
            // Moving a directory beneath itself would detach a cycle.
            return Err(AxiomError::InvalidArgument);
        }
        let replaced = match search(to_entries, to_name) {
            Ok(position) => {
                let existing = to_entries.get(position).ok_or(AxiomError::NotFound)?.node;
                match (source_kind, self.node(existing)?.kind()) {
                    (NodeKind::File, NodeKind::File) => Some(existing),
                    (NodeKind::File, NodeKind::Directory) => return Err(AxiomError::IsDirectory),
                    (NodeKind::Directory, _) => return Err(AxiomError::AlreadyExists),
                }
            }
            Err(_) => {
                if from_dir != to_dir {
                    let limit = self.limits.entries_per_directory;
                    let provision = self.provision;
                    let to_entries = self.entries_mut(to_dir)?;
                    if to_entries.len() >= limit {
                        return Err(AxiomError::NoSpace);
                    }
                    let capacity = to_entries.len() + 1;
                    reserve_growing(provision, to_entries, capacity)?;
                }
                None
            }
        };
        // Everything is checked and reserved; from here nothing fails.
        let from_entries = self.entries_mut(from_dir)?;
        let position = search(from_entries, from_name).map_err(|_| AxiomError::NotFound)?;
        from_entries.remove(position);
        let to_entries = self.entries_mut(to_dir)?;
        match search(to_entries, to_name) {
            Ok(position) => {
                if let Some(entry) = to_entries.get_mut(position) {
                    entry.node = source;
                }
            }
            Err(position) => to_entries.insert(
                position,
                Entry {
                    name: to_entry_name,
                    node: source,
                },
            ),
        }
        if let Ok(Node {
            body: Body::Directory { parent, .. },
            ..
        }) = self.node_mut(source)
        {
            *parent = to_dir;
        }
        if let Some(old) = replaced {
            self.unlinked(old);
        }
        Ok(())
    }
}
