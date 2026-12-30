//! Format source: "Directory Entries", Linux ext4 documentation, read 2026-12-29.

use crate::cache::{Block, Budget, Kind as BlockKind, Slot};
use crate::checksum::InodeSeed;
use crate::disk_bytes::Bytes;
use crate::extent::ExtentAt;
use crate::superblock::CheckedSuperblock;
use crate::{BlockRead, Corruption, Error, Inode, InodeId, InodeNumber, Kind, Volume};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirPosition {
    mount: u64,
    inode: InodeId,
    offset: u64,
}

impl DirPosition {
    pub fn offset(&self) -> u64 {
        self.offset
    }
}

impl Inode {
    /// Builds a position from a byte offset. Reading validates the boundary.
    pub fn dir_position(&self, offset: u64) -> DirPosition {
        DirPosition {
            mount: self.mount,
            inode: self.id,
            offset,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub inode: InodeNumber,
    pub kind: Kind,
    length: u8,
    name: [u8; 255],
}

impl DirEntry {
    pub fn name(&self) -> &[u8] {
        self.name
            .get(..usize::from(self.length))
            .unwrap_or_default()
    }
}

pub struct LookupQuery<'a> {
    pub dir: &'a Inode,
    pub name: &'a [u8],
    pub from: DirPosition,
}

#[expect(
    clippy::large_enum_variant,
    reason = "directory names are fixed-size and must not allocate"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Found(DirEntry),
    More(DirPosition),
    NotFound,
}

#[expect(
    clippy::large_enum_variant,
    reason = "directory names are fixed-size and must not allocate"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirStep {
    Entry { entry: DirEntry, next: DirPosition },
    More(DirPosition),
    End,
}

struct Entry<'a> {
    inode: InodeNumber,
    kind: Kind,
    name: &'a [u8],
}

impl Entry<'_> {
    fn owned(&self) -> Option<DirEntry> {
        let mut name = [0; 255];
        name.get_mut(..self.name.len())?.copy_from_slice(self.name);

        Some(DirEntry {
            inode: self.inode,
            kind: self.kind,
            length: u8::try_from(self.name.len()).ok()?,
            name,
        })
    }
}

struct Scan<'a> {
    logical: u64,
    position: usize,
    name: Option<&'a [u8]>,
}

struct Directory<'a> {
    inode: &'a Inode,
    sb: &'a CheckedSuperblock,
    blocks: u64,
    block: u64,
    checked: bool,
}

struct Record<'a> {
    next: usize,
    entry: Option<Entry<'a>>,
}

fn record<'a>(bytes: &'a [u8], offset: usize, sb: &CheckedSuperblock) -> Option<Record<'a>> {
    let head = Bytes(bytes.get(offset..)?);
    let inode = head.u32(0)?;
    let length = usize::from(head.u16(4)?);
    let next = offset + length;
    if length < 8 || !length.is_multiple_of(4) || next > bytes.len() {
        return None;
    }
    if inode == 0 {
        return Some(Record { next, entry: None });
    }
    if !sb.visible(inode) {
        return None;
    }

    let len = usize::from(head.byte(6)?);
    if len == 0 || 8 + len.next_multiple_of(4) > length {
        return None;
    }
    let kind = match head.byte(7)? {
        1 => Kind::File,
        2 => Kind::Directory,
        3 => Kind::CharacterDevice,
        4 => Kind::BlockDevice,
        5 => Kind::Fifo,
        6 => Kind::Socket,
        7 => Kind::Symlink,
        _ => return None,
    };
    let name = head.0.get(8..8 + len)?;
    if !valid_name(name) {
        return None;
    }

    Some(Record {
        next,
        entry: Some(Entry {
            name,
            kind,
            inode: InodeNumber(inode),
        }),
    })
}

fn valid_name(name: &[u8]) -> bool {
    (1..=255).contains(&name.len()) && !name.contains(&b'/') && !name.contains(&0)
}

fn check_dots(entry: Option<&Entry<'_>>, ordinal: usize, number: InodeNumber) -> bool {
    match (ordinal, entry) {
        (0, Some(entry)) => {
            entry.name == b"." && entry.kind == Kind::Directory && entry.inode == number
        }
        (1, Some(entry)) => entry.name == b".." && entry.kind == Kind::Directory,
        (_, Some(entry)) => entry.name != b"." && entry.name != b"..",
        (0 | 1, None) => false,
        (_, None) => true,
    }
}

impl Directory<'_> {
    fn leaf(&self, bytes: &[u8], scan: Scan<'_>) -> Result<Option<(DirEntry, usize)>, Error> {
        let invalid = Corruption::Directory(self.block);
        let records = if let Some(seed) = self.inode.seed {
            let (body, tail) = bytes.split_at_checked(bytes.len() - 12).ok_or(invalid)?;
            let tail = Bytes(tail);
            if tail.u32(0) != Some(0)
                || tail.u16(4) != Some(12)
                || tail.u16(6) != Some(0xde00)
                || (!self.checked && tail.u32(8) != Some(seed.block_prefix(body)))
            {
                return Err(invalid.into());
            }
            body
        } else {
            bytes
        };

        let mut boundary = false;
        let mut found = None;
        let mut offset = 0;
        let mut ordinal = if scan.logical == 0 { 0 } else { 2 };
        while offset < records.len() {
            let record = record(records, offset, self.sb).ok_or(invalid)?;
            if !check_dots(record.entry.as_ref(), ordinal, self.inode.id.number) {
                return Err(invalid.into());
            }
            if scan.position == offset {
                boundary = true;
            }
            if boundary
                && found.is_none()
                && let Some(entry) = record.entry
                && scan.name.is_none_or(|name| name == entry.name)
            {
                let next = if record.next == records.len() {
                    bytes.len()
                } else {
                    record.next
                };
                found = Some((entry.owned().ok_or(invalid)?, next));
            }
            offset = record.next;
            ordinal += 1;
        }
        if ordinal < 2 {
            return Err(invalid.into());
        }
        if !boundary {
            return Err(Error::InvalidPosition);
        }

        Ok(found)
    }

    fn index_root<'a>(&self, bytes: &'a [u8]) -> Result<IndexRoot<'a>, Error> {
        let invalid = Corruption::Directory(self.block);
        let dot = record(bytes, 0, self.sb).ok_or(invalid)?;
        let parent = record(bytes, 12, self.sb).ok_or(invalid)?;
        let dot_entry = dot.entry.ok_or(invalid)?;
        let parent_entry = parent.entry.ok_or(invalid)?;
        let header = Bytes(bytes);
        let levels = header.byte(0x1e).ok_or(invalid)?;
        if dot.next != 12
            || parent.next != bytes.len()
            || !check_dots(Some(&dot_entry), 0, self.inode.id.number)
            || !check_dots(Some(&parent_entry), 1, self.inode.id.number)
            || header.u32(0x18) != Some(0)
            || header.byte(0x1d) != Some(8)
            || levels > 1
            || header.byte(0x1f) != Some(0)
        {
            return Err(invalid.into());
        }
        let index = index_children(
            bytes,
            IndexContext {
                start: 0x20,
                seed: self.inode.seed,
                checked: self.checked,
                blocks: self.blocks,
            },
        )
        .ok_or(invalid)?;

        Ok(IndexRoot {
            dot: dot_entry,
            parent: parent_entry,
            levels,
            index,
        })
    }

    fn interior(&self, bytes: &[u8], position: usize) -> Result<(), Error> {
        let invalid = Corruption::Directory(self.block);
        let header = Bytes(bytes);
        if header.u32(0) != Some(0)
            || header.u16(4).map(usize::from) != Some(bytes.len())
            || header.byte(6) != Some(0)
        {
            return Err(invalid.into());
        }
        index_children(
            bytes,
            IndexContext {
                start: 8,
                seed: self.inode.seed,
                checked: self.checked,
                blocks: self.blocks,
            },
        )
        .ok_or(invalid)?;
        if position != 0 {
            return Err(Error::InvalidPosition);
        }

        Ok(())
    }
}

struct IndexRoot<'a> {
    dot: Entry<'a>,
    parent: Entry<'a>,
    levels: u8,
    index: IndexChildren<'a>,
}

impl IndexRoot<'_> {
    fn interior(&self, logical: u64) -> bool {
        self.levels == 1 && self.index.numbers().any(|child| child == logical)
    }

    fn scan(&self, size: usize, scan: Scan<'_>) -> Result<Option<(DirEntry, usize)>, Error> {
        if !matches!(scan.position, 0 | 12) {
            return Err(Error::InvalidPosition);
        }
        if scan.position == 0 && scan.name.is_none_or(|name| name == self.dot.name) {
            return Ok(Some((self.dot.owned().ok_or(Error::InvalidPosition)?, 12)));
        }
        if scan.name.is_none_or(|name| name == self.parent.name) {
            return Ok(Some((
                self.parent.owned().ok_or(Error::InvalidPosition)?,
                size,
            )));
        }

        Ok(None)
    }
}

struct IndexContext {
    start: usize,
    seed: Option<InodeSeed>,
    checked: bool,
    blocks: u64,
}

struct IndexChildren<'a>(&'a [u8]);

impl IndexChildren<'_> {
    fn numbers(&self) -> impl Iterator<Item = u64> {
        self.0
            .as_chunks::<8>()
            .0
            .iter()
            .filter_map(|entry| Bytes(entry).u32(4).map(u64::from))
    }
}

fn index_children(bytes: &[u8], context: IndexContext) -> Option<IndexChildren<'_>> {
    let start = context.start;
    let header = Bytes(bytes);
    let limit = usize::from(header.u16(start)?);
    let count = usize::from(header.u16(start + 2)?);
    let capacity = (bytes.len() - start) / 8 - usize::from(context.seed.is_some());
    if count == 0 || count > limit || limit > capacity {
        return None;
    }

    let used = start + count * 8;
    if let Some(seed) = context.seed
        && !context.checked
    {
        let tail = start + limit * 8;
        let tail = header.array::<8>(tail)?;
        if Bytes(&tail).u32(4)? != seed.directory_index(bytes.get(..used)?, &tail) {
            return None;
        }
    }
    let children = IndexChildren(bytes.get(start..used)?);
    if children
        .numbers()
        .any(|child| child == 0 || child >= context.blocks)
    {
        return None;
    }

    Some(children)
}

impl<D: BlockRead> Volume<D> {
    /// Looks for the first matching name in scan order.
    ///
    /// # Errors
    ///
    /// An invalid name or position, an unsupported or foreign directory, or
    /// an I/O or metadata failure.
    pub fn lookup(&mut self, query: LookupQuery<'_>) -> Result<Lookup, Error> {
        if !valid_name(query.name) {
            return Err(Error::InvalidName);
        }

        Ok(
            match self.scan_directory(
                query.dir,
                DirectoryQuery {
                    from: query.from,
                    name: Some(query.name),
                },
            )? {
                DirStep::Entry { entry, .. } => Lookup::Found(entry),
                DirStep::More(position) => Lookup::More(position),
                DirStep::End => Lookup::NotFound,
            },
        )
    }

    /// Lists one entry, including the directory's dot entries.
    ///
    /// # Errors
    ///
    /// An invalid position, an unsupported or foreign directory, or an I/O or
    /// metadata failure.
    pub fn read_dir(&mut self, dir: &Inode, from: DirPosition) -> Result<DirStep, Error> {
        self.scan_directory(dir, DirectoryQuery { from, name: None })
    }

    fn scan_directory(&mut self, dir: &Inode, query: DirectoryQuery<'_>) -> Result<DirStep, Error> {
        let DirectoryQuery { from, name } = query;
        self.check_mount(dir)?;
        if from.mount != self.mount {
            return Err(Error::WrongVolume);
        }
        if dir.metadata.kind != Kind::Directory {
            return Err(Error::NotDirectory);
        }
        if from.inode != dir.id || from.offset > dir.metadata.size {
            return Err(Error::InvalidPosition);
        }
        dir.contents()?;

        let size = u64::from(self.sb.geometry.block_size);
        if dir.metadata.size == 0 || !dir.metadata.size.is_multiple_of(size) {
            return Err(dir.corrupt().into());
        }
        let depth = dir.extent_depth()?;
        let blocks = dir.metadata.size / size;
        let cost = (depth + 1) * if dir.is_indexed() { 2 } else { 1 };
        let mut budget = Budget::new();
        let mut offset = from.offset;
        while offset < dir.metadata.size {
            if !budget.fits(cost) {
                return Ok(DirStep::More(dir.dir_position(offset)));
            }

            let logical = offset / size;
            let scan = Scan {
                logical,
                position: usize::try_from(offset % size).map_err(|_| dir.corrupt())?,
                name,
            };
            let at = ExtentAt {
                inode: dir,
                logical,
                depth,
            };
            if let Some((entry, next)) = self.scan_block(
                at,
                BlockScan {
                    blocks,
                    scan,
                    budget: &mut budget,
                },
            )? {
                return Ok(DirStep::Entry {
                    entry,
                    next: dir.dir_position(logical * size + next as u64),
                });
            }
            offset = (logical + 1) * size;
        }

        Ok(DirStep::End)
    }

    fn scan_block(
        &mut self,
        at: ExtentAt<'_>,
        context: BlockScan<'_>,
    ) -> Result<Option<(DirEntry, usize)>, Error> {
        let dir = at.inode;
        let lookup = context.scan.logical;
        let size = self.sb.geometry.block_bytes();
        let root = if dir.is_indexed() && lookup != 0 {
            let (slot, physical) = self.directory_block(
                ExtentAt {
                    inode: dir,
                    logical: 0,
                    depth: at.depth,
                },
                context.budget,
            )?;
            let view = Directory {
                inode: dir,
                sb: &self.sb,
                blocks: context.blocks,
                block: physical,
                checked: slot.checked,
            };
            let bytes = self.cache.bytes(slot, size)?;
            let interior = view.index_root(bytes)?.interior(lookup);
            self.cache.confirm(slot);
            interior
        } else {
            false
        };

        let (slot, physical) = self.directory_block(at, context.budget)?;
        let view = Directory {
            inode: dir,
            sb: &self.sb,
            blocks: context.blocks,
            block: physical,
            checked: slot.checked,
        };
        let bytes = self.cache.bytes(slot, size)?;
        let result = if dir.is_indexed() && lookup == 0 {
            view.index_root(bytes)?.scan(size, context.scan)?
        } else if root {
            view.interior(bytes, context.scan.position)?;
            None
        } else {
            view.leaf(bytes, context.scan)?
        };
        self.cache.confirm(slot);

        Ok(result)
    }

    fn directory_block(
        &mut self,
        at: ExtentAt<'_>,
        budget: &mut Budget,
    ) -> Result<(Slot, u64), Error> {
        let (id, logical) = (at.inode.id, at.logical);
        let invalid = at.inode.corrupt();
        let physical = self.map(at, budget)?.physical.ok_or(invalid)?;
        let slot = self.visit(
            Block {
                physical,
                kind: BlockKind::Directory(id, logical),
            },
            budget,
        )?;

        Ok((slot, physical))
    }
}

struct BlockScan<'a> {
    blocks: u64,
    scan: Scan<'a>,
    budget: &'a mut Budget,
}

struct DirectoryQuery<'a> {
    from: DirPosition,
    name: Option<&'a [u8]>,
}
