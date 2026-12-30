//! The bytes that the files of a model have in each of its states, and those
//! that a cut may show.
//!
//! A write in place is not a part of a transaction. After a cut, each sector
//! that lay below the old size has its old or its new bytes. All else belongs to
//! the state of the model that the metadata shows.

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use super::bytes::crc;
use super::cuts::Cut;
use super::disk::{Image, SECTOR};
use super::walk::{Node, Tree, Walked};

/// A block of a file: its inode, and its logical number.
pub(super) type Key = (u32, usize);

#[derive(Clone)]
struct Base {
    image: Image,
    places: Rc<BTreeMap<Key, usize>>,
}

/// All bytes of a block from this state on.
#[derive(Clone)]
struct Version {
    state: usize,
    bytes: Rc<[u8]>,
    /// The state in which the block got its place on the disk.
    born: usize,
}

/// Bytes that a write put in the place of older ones.
#[derive(Clone)]
struct Patch {
    state: usize,
    born: usize,
    span: Range<usize>,
    bytes: Rc<[u8]>,
}

#[derive(Clone)]
pub(super) struct History {
    block: usize,
    /// The start, if the test knows more than its checksums.
    base: Option<Base>,
    versions: BTreeMap<Key, Vec<Version>>,
    patches: BTreeMap<Key, Vec<Patch>>,
}

/// New bytes for a file.
#[derive(Clone, Copy)]
pub(super) struct NewBytes<'a> {
    pub(super) inode: u32,
    pub(super) offset: usize,
    pub(super) data: &'a [u8],
    /// The state after the write.
    pub(super) state: usize,
}

/// What a recovery found.
pub(super) struct Found {
    pub(super) tree: Tree,
    /// The bytes of the blocks that a write changed in place.
    loose: BTreeMap<Key, Vec<u8>>,
}

impl History {
    pub(super) fn new(block: usize) -> Self {
        Self {
            block,
            base: None,
            versions: BTreeMap::new(),
            patches: BTreeMap::new(),
        }
    }

    pub(super) fn start(&mut self, image: &Image, walked: &Walked) {
        self.base = Some(Base {
            image: image.clone(),
            places: Rc::new(walked.places.clone()),
        });
    }

    /// The history of another life that starts like this one.
    pub(super) fn again(&self) -> Self {
        Self {
            base: self.base.clone(),
            ..Self::new(self.block)
        }
    }

    /// The bytes of a block that was written, and the state that placed it.
    fn at(&self, key: Key, state: usize) -> Option<(Rc<[u8]>, usize)> {
        let version = self
            .versions
            .get(&key)
            .and_then(|versions| versions.iter().rfind(|version| version.state <= state));
        if let Some(version) = version {
            return Some((version.bytes.clone(), version.born));
        }
        let base = self.base.as_ref()?;
        let place = base.places.get(&key)?;

        Some((
            Rc::from(base.image.bytes(place * self.block, self.block)),
            0,
        ))
    }

    /// The bytes of a file in its last state.
    pub(super) fn read(&self, (inode, node): (u32, &Node), span: Range<usize>) -> Vec<u8> {
        let size = usize::try_from(node.size).unwrap();
        let mut bytes = vec![0; span.end.min(size).saturating_sub(span.start)];
        for (logical, block) in blocks_of(span.start..span.start + bytes.len(), self.block) {
            if !is_written(node, logical) {
                continue;
            }
            let (from, _) = self.at((inode, logical), usize::MAX).unwrap();
            let at = logical * self.block + block.start - span.start;
            bytes[at..at + block.len()].copy_from_slice(&from[block]);
        }

        bytes
    }

    /// Changes the size of a file that keeps its blocks. New bytes are zeros.
    pub(super) fn resize(&mut self, (inode, node): (u32, &mut Node), (size, state): (u64, usize)) {
        self.clear_tail((inode, node), (size, state));
        node.size = size;
        self.sum(inode, node);
    }

    /// Clears what lies behind the end of a file that grows.
    fn clear_tail(&mut self, (inode, node): (u32, &Node), (size, state): (u64, usize)) {
        let old = usize::try_from(node.size).unwrap();
        let (logical, keep) = (old / self.block, old % self.block);
        if size <= node.size || !is_written(node, logical) {
            return;
        }
        let key = (inode, logical);
        let (bytes, born) = self.at(key, usize::MAX).unwrap();
        let mut bytes = bytes.to_vec();
        bytes[keep..].fill(0);
        self.push(key, (bytes, born, state));
    }

    fn push(&mut self, key: Key, (bytes, born, state): (Vec<u8>, usize, usize)) {
        self.versions.entry(key).or_default().push(Version {
            state,
            bytes: Rc::from(bytes),
            born,
        });
    }

    /// Writes to a file. Returns true if it is longer now or has a new block.
    pub(super) fn write(&mut self, node: &mut Node, new: NewBytes<'_>) -> bool {
        let NewBytes {
            inode,
            offset,
            data,
            state,
        } = new;
        let end = offset + data.len();
        let size = node.size.max(end as u64);
        let mut changed = size > node.size;
        self.patch(node, new);
        self.clear_tail((inode, node), (size, state));
        for (logical, span) in blocks_of(offset..end, self.block) {
            let key = (inode, logical);
            let (mut bytes, born) = if is_written(node, logical) {
                let (bytes, born) = self.at(key, usize::MAX).unwrap();
                (bytes.to_vec(), born)
            } else {
                changed = true;
                let place = node.content.partition_point(|&(other, _)| other < logical);
                match node.content.get_mut(place) {
                    Some(entry) if entry.0 == logical => entry.1 = Some(0),
                    _ => node.content.insert(place, (logical, Some(0))),
                }
                (vec![0; self.block], state)
            };
            let from = logical * self.block + span.start - offset;
            let length = span.len();
            bytes[span].copy_from_slice(&data[from..from + length]);
            self.push(key, (bytes, born, state));
        }
        node.size = size;
        self.sum(inode, node);

        changed
    }

    /// Notes what a write puts in the place of older bytes, also one that fails.
    pub(super) fn patch(&mut self, node: &Node, new: NewBytes<'_>) {
        let NewBytes {
            inode,
            offset,
            data,
            state,
        } = new;
        let end = (offset + data.len()).min(usize::try_from(node.size).unwrap());
        for (logical, span) in blocks_of(offset..end, self.block) {
            if !is_written(node, logical) {
                continue;
            }
            let key = (inode, logical);
            let (_, born) = self.at(key, usize::MAX).unwrap();
            let from = logical * self.block + span.start - offset;
            let bytes = Rc::from(&data[from..from + span.len()]);
            self.patches.entry(key).or_default().push(Patch {
                state,
                born,
                span,
                bytes,
            });
        }
    }

    /// Computes the checksums of the blocks that this file has known bytes for.
    fn sum(&self, inode: u32, node: &mut Node) {
        let size = usize::try_from(node.size).unwrap();
        for (logical, sum) in &mut node.content {
            if sum.is_none() {
                continue;
            }
            // A file that is as long as before keeps the others.
            let key = (inode, *logical);
            let start = *logical * self.block;
            let last = start < size && size < start + self.block;
            if (self.versions.contains_key(&key) || last)
                && let Some((bytes, _)) = self.at(key, usize::MAX)
            {
                *sum = Some(crc(0, &bytes[..visible(start, size, self.block)]));
            }
        }
    }

    /// Keeps the bytes of a walked volume that [`Self::shows`] needs.
    pub(super) fn found(&self, image: &Image, walked: Walked) -> Found {
        let loose = self
            .patches
            .keys()
            .filter_map(|key| Some((*key, walked.places.get(key)?)))
            .map(|(key, place)| (key, image.bytes(place * self.block, self.block)))
            .collect();

        Found {
            tree: walked.tree,
            loose,
        }
    }

    /// True if one of the states that the cut allows can look like this.
    pub(super) fn allows(&self, (states, cut): (&[Tree], &Cut<'_>), found: &Found) -> bool {
        (cut.low..=cut.high.min(states.len() - 1))
            .any(|state| self.shows((&states[state], state), (cut, found)))
    }

    fn shows(&self, (tree, state): (&Tree, usize), (cut, found): (&Cut<'_>, &Found)) -> bool {
        if tree.nodes.len() != found.tree.nodes.len() || tree.names != found.tree.names {
            return false;
        }

        tree.nodes
            .iter()
            .zip(&found.tree.nodes)
            .all(|((inode, node), (other, found_node))| {
                inode == other
                    && node.same_metadata(found_node)
                    && node.content.len() == found_node.content.len()
                    && node
                        .content
                        .iter()
                        .zip(&found_node.content)
                        .all(|(block, found_block)| {
                            let key = (*inode, block.0);
                            // Only files are written in place.
                            let loose = node.mode >> 12 == 8 && self.patches.contains_key(&key);
                            if block.1.is_none() || !loose {
                                return block == found_block;
                            }
                            block.0 == found_block.0
                                && found_block.1.is_some()
                                && self.shows_sectors((key, node.size, state), (cut, found))
                        })
            })
    }

    /// Every sector has the bytes of this state, with the first of the later
    /// writes in place. Those that a sync made durable are not optional.
    fn shows_sectors(
        &self,
        (key, size, state): (Key, u64, usize),
        (cut, found): (&Cut<'_>, &Found),
    ) -> bool {
        let (bytes, born) = self.at(key, state).unwrap();
        let mut bytes = bytes.to_vec();
        let later: Vec<_> = self.patches[&key]
            .iter()
            .filter(|patch| patch.born == born && (state + 1..=cut.high).contains(&patch.state))
            .collect();
        let (durable, optional) =
            later.split_at(later.partition_point(|patch| patch.state <= cut.data));
        for patch in durable {
            bytes[patch.span.clone()].copy_from_slice(&patch.bytes);
        }

        let end = visible(
            key.1 * self.block,
            usize::try_from(size).unwrap(),
            self.block,
        );
        let found = &found.loose[&key];
        let mut open: Vec<_> = (0..end)
            .step_by(SECTOR)
            .map(|start| start..(start + SECTOR).min(end))
            .filter(|sector| bytes[sector.clone()] != found[sector.clone()])
            .collect();
        for patch in optional {
            bytes[patch.span.clone()].copy_from_slice(&patch.bytes);
            open.retain(|sector| bytes[sector.clone()] != found[sector.clone()]);
        }

        open.is_empty()
    }
}

/// The bytes of a block at `start` that a file of this size shows.
pub(super) fn visible(start: usize, size: usize, block: usize) -> usize {
    size.saturating_sub(start).min(block)
}

pub(super) fn is_written(node: &Node, logical: usize) -> bool {
    node.content
        .binary_search_by_key(&logical, |&(logical, _)| logical)
        .is_ok_and(|at| node.content[at].1.is_some())
}

/// The logical blocks of these bytes, each with its part of them.
fn blocks_of(
    span: Range<usize>,
    block: usize,
) -> impl Iterator<Item = (usize, Range<usize>)> + use<> {
    let last = if span.is_empty() {
        span.start / block
    } else {
        span.end.div_ceil(block)
    };

    (span.start / block..last).map(move |logical| {
        let start = logical * block;
        (
            logical,
            span.start.max(start) - start..span.end.min(start + block) - start,
        )
    })
}
