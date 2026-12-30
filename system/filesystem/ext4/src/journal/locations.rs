use alloc::vec::{IntoIter, Vec};
use core::mem;
use core::ops::Range;

use crate::checksum::InodeSeed;
use crate::descriptor::{Descriptor, DescriptorContext};
use crate::disk_bytes::Bytes;
use crate::extent::{ENTRY, ExtentRun, Source, index_entry, node_entries};
use crate::features::FLEX_BG;
use crate::geometry::Geometry;
use crate::inode::{InodeContext, InodeLocation, Names};
use crate::superblock::CheckedSuperblock;
use crate::{BlockRead, Corruption, Inode, InodeNumber, Kind};

use super::{Refusal, read_block};

#[derive(Default)]
pub(crate) struct Locations {
    blocks: u64,
    runs: Vec<ExtentRun>,
    nodes: Vec<u64>,
}

impl Locations {
    pub(crate) fn blocks(&self) -> u64 {
        self.blocks
    }

    pub(crate) fn physical(&self, logical: u32) -> Option<u64> {
        let logical = u64::from(logical);
        let index = self.runs.partition_point(|run| run.logical.end <= logical);
        let run = self.runs.get(index)?;

        Some(run.physical.start + logical - run.logical.start)
    }

    pub(crate) fn intersects(&self, range: &Range<u64>) -> bool {
        self.runs.iter().any(|run| overlaps(&run.physical, range))
            || self.nodes.iter().any(|block| range.contains(block))
    }

    pub(super) fn protect(&self, block: u64) -> bool {
        self.intersects(&(block..block + 1))
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        other.runs.iter().any(|run| self.intersects(&run.physical))
            || other.nodes.iter().any(|&block| self.protect(block))
    }
}

fn overlaps(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

pub(super) struct ExtentFile<'a> {
    pub(super) inode: &'a Inode,
    pub(super) max_runs: usize,
    pub(super) max_blocks: u64,
    pub(super) outside_profile: Refusal,
}

/// Reads the whole extent tree of a file in bounded steps.
pub(super) struct TreeWalk {
    locations: Locations,
    invalid: Refusal,
    outside_profile: Refusal,
    max_runs: usize,
    max_nodes: usize,
    seed: Option<InodeSeed>,
    /// The interior nodes from the root to the next child.
    levels: Vec<Level>,
}

/// One interior node.
struct Level {
    /// The entries that were not visited yet.
    entries: IntoIter<[u8; ENTRY]>,
    /// Of the children.
    depth: u8,
    /// The logical blocks that the unvisited entries cover.
    range: Range<u64>,
}

struct Node<'a> {
    bytes: &'a [u8],
    depth: u8,
    range: Range<u64>,
    source: Source,
}

impl TreeWalk {
    pub(super) fn new(geo: &Geometry, file: ExtentFile<'_>) -> Result<Self, Refusal> {
        let ExtentFile {
            inode,
            max_runs,
            max_blocks,
            outside_profile,
        } = file;
        let invalid = Refusal::Metadata(inode.corrupt());
        let size = u64::from(geo.block_size);
        let blocks = inode.metadata.size / size;
        if inode.metadata.kind != Kind::File
            || !inode.metadata.size.is_multiple_of(size)
            || !(1..=max_blocks).contains(&blocks)
        {
            return Err(invalid);
        }

        inode.contents().map_err(|_| outside_profile)?;
        if !inode.has_extents() {
            return Err(outside_profile);
        }
        let depth = inode.extent_depth().map_err(|_| invalid)?;
        let mut locations = Locations {
            blocks,
            runs: Vec::new(),
            nodes: Vec::new(),
        };
        locations.runs.try_reserve_exact(max_runs)?;
        let max_nodes = max_runs * usize::from(depth);
        locations.nodes.try_reserve_exact(max_nodes)?;
        let mut levels = Vec::new();
        levels.try_reserve_exact(usize::from(depth))?;

        let mut walk = Self {
            locations,
            invalid,
            outside_profile,
            max_runs,
            max_nodes,
            seed: inode.seed,
            levels,
        };
        walk.enter(
            geo,
            Node {
                bytes: &inode.block_field,
                depth,
                range: 0..blocks,
                source: Source::Root { kind: Kind::File },
            },
        )?;

        Ok(walk)
    }

    /// Reads at most `visits` blocks of the tree. After the last one, returns
    /// the places of the whole file.
    pub(super) fn advance(
        &mut self,
        tree: TreeRead<'_, impl BlockRead>,
        visits: usize,
    ) -> Result<Option<Locations>, Refusal> {
        let TreeRead { device, geo, block } = tree;
        let invalid = self.invalid;
        let mut left = visits;
        while let Some(level) = self.levels.last_mut() {
            let Some(entry) = level.entries.as_slice().first() else {
                self.levels.pop();
                continue;
            };
            if left == 0 {
                return Ok(None);
            }
            left -= 1;

            let (logical, physical) = index_entry(Bytes(entry), geo).ok_or(invalid)?;
            let end = match level.entries.as_slice().get(1) {
                Some(next) => u64::from(Bytes(next).u32(0).ok_or(invalid)?),
                None => level.range.end,
            };
            if logical != level.range.start
                || !(logical + 1..=level.range.end).contains(&end)
                || self.locations.protect(physical)
                || self.locations.nodes.len() == self.max_nodes
            {
                return Err(invalid);
            }
            level.entries.next();
            level.range.start = end;
            let depth = level.depth;

            self.locations.nodes.push(physical);
            read_block(device, physical, block)?;
            self.enter(
                geo,
                Node {
                    bytes: block,
                    depth,
                    range: logical..end,
                    source: Source::Block {
                        seed: self.seed,
                        checked: false,
                    },
                },
            )?;
        }

        let end = self.locations.runs.last().map(|run| run.logical.end);
        if end != Some(self.locations.blocks) {
            return Err(self.outside_profile);
        }

        Ok(Some(mem::take(&mut self.locations)))
    }

    /// Adds the runs of a leaf, or the level of an interior node.
    fn enter(&mut self, geo: &Geometry, node: Node<'_>) -> Result<(), Refusal> {
        let Node {
            bytes,
            depth,
            range,
            source,
        } = node;
        let entries = node_entries(Bytes(bytes), depth, &source).ok_or(self.invalid)?;
        let entries = entries.as_chunks::<ENTRY>().0;
        if let Some(depth) = depth.checked_sub(1) {
            let mut copy = Vec::new();
            copy.try_reserve_exact(entries.len())?;
            copy.extend_from_slice(entries);
            self.levels.push(Level {
                entries: copy.into_iter(),
                depth,
                range,
            });
            return Ok(());
        }

        for entry in entries {
            let run = ExtentRun::parse(Bytes(entry), geo).ok_or(self.invalid)?;
            let next = self.locations.runs.last().map_or(0, |run| run.logical.end);
            if run.logical.start < next
                || run.logical.start < range.start
                || run.logical.end > range.end
                || self.locations.intersects(&run.physical)
            {
                return Err(self.invalid);
            }
            if run.logical.start > next
                || run.unwritten
                || self.locations.runs.len() == self.max_runs
            {
                return Err(self.outside_profile);
            }
            self.locations.runs.push(run);
        }

        Ok(())
    }
}

pub(super) struct TreeRead<'a, D> {
    pub(super) device: &'a mut D,
    pub(super) geo: &'a Geometry,
    /// Room for one block.
    pub(super) block: &'a mut [u8],
}

pub(super) struct InodeRecord<'a> {
    pub(super) sb: &'a CheckedSuperblock,
    pub(super) descriptor: &'a Descriptor,
    pub(super) number: u32,
}

pub(super) fn read_inode(
    device: &mut impl BlockRead,
    record: InodeRecord<'_>,
    block: &mut [u8],
) -> Result<Inode, Refusal> {
    let InodeRecord {
        sb,
        descriptor,
        number,
    } = record;
    let invalid = Refusal::Metadata(Corruption::Inode(number));
    let geo = &sb.geometry;
    let index = (number - 1) % geo.inodes_per_group;
    if !inode_visible(descriptor, geo, index) {
        return Err(invalid);
    }

    let byte = u64::from(index) * u64::from(geo.inode_size);
    let size = u64::from(geo.block_size);
    let location = InodeLocation {
        block: descriptor.inode_table + byte / size,
        offset: usize::try_from(byte % size).map_err(|_| invalid)?,
    };
    read_block(device, location.block, block)?;

    Inode::parse(
        inode_record(geo, location, block).ok_or(invalid)?,
        InodeContext {
            mount: 0,
            number: InodeNumber(number),
            location,
            sb,
            names: Names::Required,
        },
    )
    .map_err(|_| invalid)
}

pub(super) fn inode_visible(descriptor: &Descriptor, geo: &Geometry, index: u32) -> bool {
    !descriptor.inode_uninitialized && index < geo.inodes_per_group - descriptor.unused
}

pub(super) fn inode_record<'a>(
    geo: &Geometry,
    location: InodeLocation,
    block: &'a [u8],
) -> Option<&'a [u8]> {
    block.get(location.offset..location.offset + usize::from(geo.inode_size))
}

/// The block with the descriptor of this group.
pub(crate) fn descriptor_block(geo: &Geometry, group: u32) -> u64 {
    geo.first_data_block
        + 1
        + u64::from(group) * u64::from(geo.descriptor_size) / u64::from(geo.block_size)
}

#[derive(Clone, Copy)]
pub(super) struct Groups<'a> {
    pub(super) sb: &'a CheckedSuperblock,
    pub(super) per_flex: u32,
}

/// The free counts of one group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct GroupNumbers {
    pub(crate) free_blocks: u32,
    pub(crate) free_inodes: u32,
}

pub(super) struct GroupDescriptor {
    pub(super) descriptor: Descriptor,
    pub(super) block: u64,
    pub(super) numbers: GroupNumbers,
}

impl GroupDescriptor {
    pub(super) fn check_counts(&self, group: u32, geo: &Geometry) -> Result<(), Refusal> {
        let range = geo.group_range(group);
        if u64::from(self.numbers.free_blocks) > range.end - range.start
            || self.numbers.free_inodes > geo.inodes_per_group
        {
            return Err(Refusal::Metadata(Corruption::Descriptor(self.block)));
        }

        Ok(())
    }
}

impl Groups<'_> {
    pub(super) fn descriptor_at(
        self,
        group: u32,
        bytes: &[u8],
    ) -> Result<GroupDescriptor, Refusal> {
        let sb = self.sb;
        let geo = &sb.geometry;
        let block = descriptor_block(geo, group);
        let invalid = Refusal::Metadata(Corruption::Descriptor(block));
        let width = usize::from(geo.descriptor_size);
        let row = usize::try_from(group % (geo.block_size / u32::from(geo.descriptor_size)))
            .map_err(|_| invalid)?;
        let start = row * width;
        let raw = bytes.get(start..start + width).ok_or(invalid)?;
        let descriptor = Descriptor::parse(
            raw,
            DescriptorContext {
                geometry: geo,
                checksums: sb.checksums,
                group,
                block,
                flex: sb.info.features.incompatible & FLEX_BG != 0,
            },
        )
        .map_err(|_| invalid)?;
        let first = group / self.per_flex * self.per_flex;
        let last = (first.saturating_add(self.per_flex)).min(geo.group_count) - 1;
        let flex = geo.group_range(first).start..geo.group_range(last).end;
        let table_blocks =
            u64::from(geo.inodes_per_group) * u64::from(geo.inode_size) / u64::from(geo.block_size);
        if !flex.contains(&descriptor.block_bitmap)
            || !flex.contains(&descriptor.inode_bitmap)
            || !flex.contains(&descriptor.inode_table)
            || !flex.contains(&(descriptor.inode_table + table_blocks - 1))
        {
            return Err(Refusal::Unsupported);
        }

        let fields = Bytes(raw);
        let free_blocks = count(fields, 0x0c).ok_or(invalid)?;
        let free_inodes = count(fields, 0x0e).ok_or(invalid)?;

        Ok(GroupDescriptor {
            descriptor,
            block,
            numbers: GroupNumbers {
                free_blocks,
                free_inodes,
            },
        })
    }
}

fn count(fields: Bytes<'_>, offset: usize) -> Option<u32> {
    let low = u32::from(fields.u16(offset)?);
    let high = u32::from(fields.u16(offset + 0x20)?);

    Some(low | (high << 16))
}
