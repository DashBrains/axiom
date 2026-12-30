//! Format source: "The Contents of inode.i_block", Linux ext4 documentation,
//! read 2026-12-29.

use core::ops::Range;

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::checksum::InodeSeed;
use crate::disk_bytes::Bytes;
use crate::geometry::Geometry;
use crate::{BlockRead, Corruption, Error, Inode, Kind, Unsupported, Volume};

pub(crate) const LOGICAL_END: u64 = 1 << 32;
/// The longest written extent. A longer raw length marks an unwritten one.
pub(crate) const INITIALIZED_MAX: u16 = 32_768;
const READ_BLOCKS: u64 = 64;
/// Interior nodes and a leaf on the longest path below a root.
pub(crate) const MAX_DEPTH: u8 = 5;
pub(crate) const HEADER: usize = 12;
pub(crate) const ENTRY: usize = 12;

/// A file and a byte offset for a bounded read.
pub struct ReadAt<'a> {
    pub file: &'a Inode,
    pub offset: u64,
}

pub(crate) struct Mapping {
    pub(crate) physical: Option<u64>,
    end: u64,
}

struct Child {
    block: u64,
    range: Range<u64>,
    depth: u8,
}

enum NodeResult {
    Mapped(Mapping),
    Descend(Child),
}

struct Query<'a> {
    geometry: &'a Geometry,
    logical: u64,
    range: Range<u64>,
    depth: u8,
    source: Source,
}

pub(crate) enum Source {
    Root {
        kind: Kind,
    },
    Block {
        seed: Option<InodeSeed>,
        checked: bool,
    },
}

fn parse_node(bytes: Bytes<'_>, query: Query<'_>) -> Option<NodeResult> {
    let entries = node_entries(bytes, query.depth, &query.source)?;
    if query.depth == 0 {
        parse_leaf(entries, query).map(NodeResult::Mapped)
    } else {
        parse_index(entries, query)
    }
}

pub(crate) fn node_entries<'a>(bytes: Bytes<'a>, depth: u8, source: &Source) -> Option<&'a [u8]> {
    if bytes.u16(0)? != 0xf30a || bytes.u16(6)? != u16::from(depth) {
        return None;
    }

    let maximum = usize::from(bytes.u16(4)?);
    let entries = usize::from(bytes.u16(2)?);
    let capacity = match *source {
        Source::Root { .. } => 4,
        Source::Block { seed, .. } => {
            let tail = if seed.is_some() { 4 } else { 0 };
            bytes.0.len().checked_sub(HEADER + tail)? / ENTRY
        }
    };
    if maximum == 0 || maximum > capacity || entries > maximum {
        return None;
    }
    if entries == 0 && !(depth == 0 && matches!(*source, Source::Root { kind: Kind::File })) {
        return None;
    }
    if let Source::Block {
        seed: Some(seed),
        checked: false,
    } = *source
    {
        let tail = HEADER + ENTRY * maximum;
        if seed.block_prefix(bytes.0.get(..tail)?) != bytes.u32(tail)? {
            return None;
        }
    }

    bytes.0.get(HEADER..HEADER + ENTRY * entries)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtentRun {
    pub(crate) logical: Range<u64>,
    pub(crate) physical: Range<u64>,
    pub(crate) unwritten: bool,
}

impl ExtentRun {
    pub(crate) fn parse(entry: Bytes<'_>, geometry: &Geometry) -> Option<Self> {
        let logical = u64::from(entry.u32(0)?);
        let raw_len = entry.u16(4)?;
        let unwritten = raw_len > INITIALIZED_MAX;
        let length = u64::from(if unwritten {
            raw_len - INITIALIZED_MAX
        } else {
            raw_len
        });
        let block = u64::from(entry.u32(8)?) | (u64::from(entry.u16(6)?) << 32);
        let physical = block..block + length;
        if !geometry.data_range(&physical) {
            return None;
        }

        Some(Self {
            logical: logical..logical + length,
            physical,
            unwritten,
        })
    }
}

pub(crate) fn index_entry(entry: Bytes<'_>, geometry: &Geometry) -> Option<(u64, u64)> {
    let logical = u64::from(entry.u32(0)?);
    let physical = u64::from(entry.u32(4)?) | (u64::from(entry.u16(8)?) << 32);
    geometry
        .data_range(&(physical..physical + 1))
        .then_some((logical, physical))
}

fn parse_leaf(entries: &[u8], query: Query<'_>) -> Option<Mapping> {
    let mut end = query.range.start;
    let mut next_key = query.range.end;
    let mut mapping = None;

    for entry in entries
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .map(|entry| Bytes(entry))
    {
        let run = ExtentRun::parse(entry, query.geometry)?;
        let logical = run.logical.start;
        if logical < end || run.logical.end > query.range.end {
            return None;
        }
        end = run.logical.end;

        if run.logical.contains(&query.logical) {
            mapping = Some(Mapping {
                physical: if run.unwritten {
                    None
                } else {
                    Some(run.physical.start + query.logical - logical)
                },
                end,
            });
        } else if logical > query.logical {
            next_key = next_key.min(logical);
        }
    }

    Some(mapping.unwrap_or(Mapping {
        physical: None,
        end: next_key,
    }))
}

fn parse_index(entries: &[u8], query: Query<'_>) -> Option<NodeResult> {
    let mut previous_key = None;
    let mut child = None;
    let mut next_key = query.range.end;

    for entry in entries
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .map(|entry| Bytes(entry))
    {
        let (logical, physical) = index_entry(entry, query.geometry)?;
        if !query.range.contains(&logical)
            || previous_key.is_some_and(|previous| previous >= logical)
        {
            return None;
        }
        previous_key = Some(logical);
        if logical <= query.logical {
            child = Some((logical, physical));
        } else {
            next_key = next_key.min(logical);
        }
    }

    Some(match child {
        Some((logical, block)) => NodeResult::Descend(Child {
            block,
            range: logical..next_key,
            depth: query.depth - 1,
        }),
        None => NodeResult::Mapped(Mapping {
            physical: None,
            end: next_key,
        }),
    })
}

impl Inode {
    pub(crate) fn extent_depth(&self) -> Result<u8, Error> {
        if !self.has_extents() {
            return Err(Unsupported::BlockMapped.into());
        }

        Bytes(&self.block_field)
            .u16(6)
            .and_then(|depth| u8::try_from(depth).ok())
            .filter(|&depth| depth <= MAX_DEPTH)
            .ok_or_else(|| self.corrupt().into())
    }
}

pub(crate) struct ExtentAt<'a> {
    pub(crate) inode: &'a Inode,
    pub(crate) logical: u64,
    pub(crate) depth: u8,
}

impl<D: BlockRead> Volume<D> {
    pub(crate) fn map(&mut self, at: ExtentAt<'_>, budget: &mut Budget) -> Result<Mapping, Error> {
        let mut node = parse_node(
            Bytes(&at.inode.block_field),
            Query {
                geometry: &self.sb.geometry,
                logical: at.logical,
                range: 0..LOGICAL_END,
                depth: at.depth,
                source: Source::Root {
                    kind: at.inode.metadata.kind,
                },
            },
        )
        .ok_or(at.inode.corrupt())?;

        loop {
            let child = match node {
                NodeResult::Mapped(mapping) => return Ok(mapping),
                NodeResult::Descend(child) => child,
            };

            let slot = self.visit(
                Block {
                    physical: child.block,
                    kind: BlockKind::Extent(at.inode.id),
                },
                budget,
            )?;
            let geometry = &self.sb.geometry;
            let data = self.cache.bytes(slot, geometry.block_bytes())?;
            node = parse_node(
                Bytes(data),
                Query {
                    geometry,
                    logical: at.logical,
                    range: child.range,
                    depth: child.depth,
                    source: Source::Block {
                        seed: at.inode.seed,
                        checked: slot.checked,
                    },
                },
            )
            .ok_or(Corruption::Extent(child.block))?;
            self.cache.confirm(slot);
        }
    }

    /// Reads up to the end of the file, the buffer limit, or the per-call work
    /// limit. Holes and unwritten extents produce zero bytes.
    ///
    /// # Errors
    ///
    /// A foreign inode, a non-file inode, unsupported data, or an I/O or
    /// metadata failure. The buffer has no valid content after an error.
    pub fn read(&mut self, at: ReadAt<'_>, buffer: &mut [u8]) -> Result<usize, Error> {
        let file = at.file;
        self.check_mount(file)?;
        if file.metadata.kind != Kind::File {
            return Err(Error::NotFile);
        }
        file.contents()?;
        let depth = file.extent_depth()?;
        if buffer.is_empty() || at.offset >= file.metadata.size {
            return Ok(0);
        }

        let mut budget = Budget::new();
        let bs = u64::from(self.sb.geometry.block_size);
        let end = file
            .metadata
            .size
            .min(at.offset.saturating_add(buffer.len() as u64))
            .min((at.offset / bs + READ_BLOCKS) * bs);
        let mut offset = at.offset;
        let mut written = 0;
        while offset < end && budget.fits(depth) {
            let logical = offset / bs;
            let mapping = self.map(
                ExtentAt {
                    inode: file,
                    logical,
                    depth,
                },
                &mut budget,
            )?;
            let extent_end = end.min(mapping.end * bs);
            let mut physical = mapping.physical;

            while offset < extent_end {
                let skip = offset % bs;
                let len = usize::try_from((extent_end - offset).min(bs - skip))
                    .map_err(|_| file.corrupt())?;
                let out = buffer
                    .get_mut(written..written + len)
                    .ok_or(file.corrupt())?;
                if let Some(block) = physical {
                    self.read_data(
                        DataAt {
                            block,
                            skip: usize::try_from(skip).map_err(|_| file.corrupt())?,
                        },
                        out,
                    )?;
                    physical = Some(block + 1);
                } else {
                    out.fill(0);
                }
                offset += len as u64;
                written += len;
            }
        }

        Ok(written)
    }

    fn read_data(&mut self, at: DataAt, out: &mut [u8]) -> Result<(), Error> {
        let size = self.sb.geometry.block_bytes();
        let offset = at.block.checked_mul(size as u64).ok_or(Error::Device)?;
        if at.skip == 0 && out.len() == size {
            self.device.read(offset, out).map_err(|_| Error::Device)?;
        } else {
            let bytes = self.cache.spare(size)?;
            self.device.read(offset, bytes).map_err(|_| Error::Device)?;
            let bytes = bytes
                .get(at.skip..at.skip + out.len())
                .ok_or(Error::Device)?;
            out.copy_from_slice(bytes);
        }

        Ok(())
    }

    /// Copies the complete symbolic link target as bytes.
    ///
    /// # Errors
    ///
    /// A foreign inode, a non-link inode, unsupported content, or an I/O or
    /// metadata failure. A short buffer is left unchanged.
    pub fn read_link(&mut self, link: &Inode, buffer: &mut [u8]) -> Result<usize, Error> {
        self.check_mount(link)?;
        if link.metadata.kind != Kind::Symlink {
            return Err(Error::NotSymlink);
        }
        link.contents()?;

        let size = self.sb.geometry.block_bytes();
        let len = usize::try_from(link.metadata.size).map_err(|_| link.corrupt())?;
        let target = if link.has_extents() {
            if !(1..=size).contains(&len) {
                return Err(link.corrupt().into());
            }
            if len > buffer.len() {
                return Err(Error::BufferTooSmall { needed: len });
            }

            let mut budget = Budget::new();
            let depth = link.extent_depth()?;
            let mapping = self.map(
                ExtentAt {
                    inode: link,
                    logical: 0,
                    depth,
                },
                &mut budget,
            )?;
            let physical = mapping.physical.ok_or(link.corrupt())?;
            let bytes = self.cache.spare(size)?;
            self.device
                .read(physical * size as u64, bytes)
                .map_err(|_| Error::Device)?;
            bytes.get(..len).ok_or(link.corrupt())?
        } else {
            if !link.is_inline(self.sb.geometry.block_size) {
                return Err(Unsupported::BlockMapped.into());
            }
            if !(1..=59).contains(&len) {
                return Err(link.corrupt().into());
            }

            link.block_field.get(..len).ok_or(link.corrupt())?
        };
        if target.contains(&0) {
            return Err(link.corrupt().into());
        }
        buffer
            .get_mut(..len)
            .ok_or(Error::BufferTooSmall { needed: len })?
            .copy_from_slice(target);

        Ok(len)
    }
}

struct DataAt {
    block: u64,
    skip: usize,
}
