use alloc::vec::Vec;
use core::ops::Range;

use crate::descriptor::{Descriptor, DescriptorContext};
use crate::disk_bytes::Bytes;
use crate::extent::{ENTRY, ExtentRun, Source, index_entry, node_entries};
use crate::features::FLEX_BG;
use crate::geometry::Geometry;
use crate::inode::{InodeContext, InodeLocation};
use crate::superblock::CheckedSuperblock;
use crate::{BlockRead, Corruption, Inode, InodeNumber, Kind};

use super::{Refusal, read_block};

pub(crate) struct Locations {
    blocks: u64,
    runs: Vec<ExtentRun>,
    nodes: Vec<u64>,
}

impl Locations {
    pub(super) fn read(
        device: &mut impl BlockRead,
        geo: &Geometry,
        file: ExtentFile<'_>,
    ) -> Result<Self, Refusal> {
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
        let mut locations = Self {
            blocks,
            runs: Vec::new(),
            nodes: Vec::new(),
        };
        locations.runs.try_reserve_exact(max_runs)?;
        let max_nodes = max_runs * usize::from(depth);
        locations.nodes.try_reserve_exact(max_nodes)?;
        let mut scratch = Vec::new();
        let scratch_bytes = geo.block_bytes() * usize::from(depth);
        scratch.try_reserve_exact(scratch_bytes)?;
        scratch.resize(scratch_bytes, 0);
        let mut walk = Walk {
            device,
            geo,
            inode,
            locations: &mut locations,
            max_runs,
            max_nodes,
            outside_profile,
        };
        walk.node(
            Node {
                bytes: &inode.block_field,
                depth,
                range: 0..blocks,
                source: Source::Root { kind: Kind::File },
            },
            &mut scratch,
        )?;
        if locations.runs.last().map(|run| run.logical.end) != Some(blocks) {
            return Err(outside_profile);
        }

        Ok(locations)
    }

    pub(super) fn blocks(&self) -> u64 {
        self.blocks
    }

    pub(crate) fn physical(&self, logical: u32) -> Option<u64> {
        let logical = u64::from(logical);
        let index = self.runs.partition_point(|run| run.logical.end <= logical);
        let run = self.runs.get(index)?;

        Some(run.physical.start + logical - run.logical.start)
    }

    pub(super) fn intersects(&self, range: &Range<u64>) -> bool {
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

struct Node<'a> {
    bytes: &'a [u8],
    depth: u8,
    range: Range<u64>,
    source: Source,
}

struct Walk<'a, D> {
    device: &'a mut D,
    geo: &'a Geometry,
    inode: &'a Inode,
    locations: &'a mut Locations,
    max_runs: usize,
    max_nodes: usize,
    outside_profile: Refusal,
}

impl<D: BlockRead> Walk<'_, D> {
    fn node(&mut self, node: Node<'_>, scratch: &mut [u8]) -> Result<(), Refusal> {
        let Node {
            bytes,
            depth,
            range,
            source,
        } = node;
        let invalid = Refusal::Metadata(self.inode.corrupt());
        let entries = node_entries(Bytes(bytes), depth, &source).ok_or(invalid)?;
        let entries = entries.as_chunks::<ENTRY>().0;
        if depth == 0 {
            for entry in entries {
                let run = ExtentRun::parse(Bytes(entry), self.geo).ok_or(invalid)?;
                let next = self.locations.runs.last().map_or(0, |run| run.logical.end);
                if run.logical.start < next
                    || run.logical.start < range.start
                    || run.logical.end > range.end
                    || self.locations.intersects(&run.physical)
                {
                    return Err(invalid);
                }
                if run.logical.start > next
                    || run.unwritten
                    || self.locations.runs.len() == self.max_runs
                {
                    return Err(self.outside_profile);
                }
                self.locations.runs.push(run);
            }
            return Ok(());
        }

        let (block, child_scratch) = scratch
            .split_at_mut_checked(self.geo.block_bytes())
            .ok_or(invalid)?;
        let mut children = entries.iter().peekable();
        let mut expected = range.start;
        for _ in 0..entries.len() {
            let entry = children.next().ok_or(invalid)?;
            let (logical, physical) = index_entry(Bytes(entry), self.geo).ok_or(invalid)?;
            let end = match children.peek() {
                Some(next) => u64::from(Bytes(*next).u32(0).ok_or(invalid)?),
                None => range.end,
            };
            if logical != expected
                || !(logical + 1..=range.end).contains(&end)
                || self.locations.protect(physical)
                || self.locations.nodes.len() == self.max_nodes
            {
                return Err(invalid);
            }

            self.locations.nodes.push(physical);
            read_block(self.device, physical, block)?;
            self.node(
                Node {
                    bytes: block,
                    depth: depth - 1,
                    range: logical..end,
                    source: Source::Block {
                        seed: self.inode.seed,
                        checked: false,
                    },
                },
                child_scratch,
            )?;
            expected = end;
        }

        Ok(())
    }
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

pub(super) fn descriptor_block(geo: &Geometry, group: u32) -> u64 {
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
