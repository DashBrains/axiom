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

pub(crate) struct Entry<'a> {
    pub(crate) inode: InodeNumber,
    pub(crate) kind: Kind,
    pub(crate) name: &'a [u8],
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

/// What a position inside a record means.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Positions {
    /// It is invalid. The directory cannot change.
    Exact,
    /// The writer joined two records there. The listing goes on with the next.
    Settled,
}

/// The first block with room for a new entry.
pub(crate) struct Room {
    /// Bytes of the new record.
    pub(crate) needed: usize,
    pub(crate) block: Option<u64>,
}

struct Scan<'a> {
    logical: u64,
    position: usize,
    positions: Positions,
    name: Option<&'a [u8]>,
}

/// One block of a directory, with what its checks need.
pub(crate) struct Directory<'a> {
    pub(crate) inode: &'a Inode,
    pub(crate) sb: &'a CheckedSuperblock,
    /// The number of blocks of the directory.
    pub(crate) blocks: u64,
    pub(crate) block: u64,
    /// The checksum is known to be right.
    pub(crate) checked: bool,
}

pub(crate) struct Record<'a> {
    pub(crate) next: usize,
    pub(crate) entry: Option<Entry<'a>>,
}

impl Record<'_> {
    /// The bytes that the record needs. An unused one needs none.
    pub(crate) fn used(&self) -> usize {
        self.entry
            .as_ref()
            .map_or(0, |entry| record_bytes(entry.name))
    }
}

/// The size of the smallest record for a name.
pub(crate) fn record_bytes(name: &[u8]) -> usize {
    8 + name.len().next_multiple_of(4)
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
    let kind = kind_of(head.byte(7)?)?;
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

fn kind_of(code: u8) -> Option<Kind> {
    Some(match code {
        1 => Kind::File,
        2 => Kind::Directory,
        3 => Kind::CharacterDevice,
        4 => Kind::BlockDevice,
        5 => Kind::Fifo,
        6 => Kind::Socket,
        7 => Kind::Symlink,
        _ => return None,
    })
}

/// The type of an entry on the disk.
pub(crate) fn code_of(kind: Kind) -> u8 {
    match kind {
        Kind::File => 1,
        Kind::Directory => 2,
        Kind::CharacterDevice => 3,
        Kind::BlockDevice => 4,
        Kind::Fifo => 5,
        Kind::Socket => 6,
        Kind::Symlink => 7,
    }
}

pub(crate) fn valid_name(name: &[u8]) -> bool {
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
    /// The records of a leaf, without the checksum behind them.
    fn leaf_body<'a>(&self, bytes: &'a [u8]) -> Option<&'a [u8]> {
        let Some(seed) = self.inode.seed else {
            return Some(bytes);
        };
        let (body, tail) = bytes.split_at_checked(bytes.len().checked_sub(LEAF_TAIL)?)?;
        let tail = Bytes(tail);
        let valid = tail.u32(0) == Some(0)
            && tail.u16(4) == Some(12)
            && tail.u16(6) == Some(0xde00)
            && (self.checked || tail.u32(8) == Some(seed.block_prefix(body)));

        valid.then_some(body)
    }

    /// Checks a whole leaf, and gives each record with its offset. Returns the
    /// length of all records.
    pub(crate) fn each_record<'a>(
        &self,
        (bytes, logical): (&'a [u8], u64),
        mut each: impl FnMut(usize, Record<'a>),
    ) -> Result<usize, Error> {
        let invalid = Corruption::Directory(self.block);
        let records = self.leaf_body(bytes).ok_or(invalid)?;

        let mut offset = 0;
        let mut ordinal = if logical == 0 { 0 } else { 2 };
        while offset < records.len() {
            let record = record(records, offset, self.sb).ok_or(invalid)?;
            if !check_dots(record.entry.as_ref(), ordinal, self.inode.id.number) {
                return Err(invalid.into());
            }
            let next = record.next;
            each(offset, record);
            offset = next;
            ordinal += 1;
        }
        if ordinal < 2 {
            return Err(invalid.into());
        }

        Ok(records.len())
    }

    fn leaf(
        &self,
        bytes: &[u8],
        (scan, mut room): (&Scan<'_>, Option<&mut Room>),
    ) -> Result<Option<(DirEntry, usize)>, Error> {
        let mut reached = false;
        let mut found = None;
        let end = self.each_record((bytes, scan.logical), |offset, record| {
            if let Some(room) = &mut room
                && record.next - offset - record.used() >= room.needed
            {
                room.block.get_or_insert(scan.logical);
            }
            reached |= match scan.positions {
                Positions::Exact => scan.position == offset,
                Positions::Settled => scan.position <= offset,
            };
            if reached
                && found.is_none()
                && let Some(entry) = record.entry
                && scan.name.is_none_or(|name| name == entry.name)
            {
                found = Some((entry.owned(), record.next));
            }
        })?;
        if !reached && scan.positions == Positions::Exact {
            return Err(Error::InvalidPosition);
        }
        let Some((entry, next)) = found else {
            return Ok(None);
        };
        let entry = entry.ok_or(Corruption::Directory(self.block))?;

        Ok(Some((entry, if next == end { bytes.len() } else { next })))
    }

    pub(crate) fn index_root<'a>(&self, bytes: &'a [u8]) -> Result<IndexRoot<'a>, Error> {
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
                start: ROOT_INDEX,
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

    pub(crate) fn interior(&self, bytes: &[u8]) -> Result<(), Error> {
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

        Ok(())
    }
}

/// Bytes for the checksum at the end of a leaf.
pub(crate) const LEAF_TAIL: usize = 12;
/// Where the entries of the index start in its root.
pub(crate) const ROOT_INDEX: usize = 0x20;

pub(crate) struct IndexRoot<'a> {
    dot: Entry<'a>,
    pub(crate) parent: Entry<'a>,
    levels: u8,
    index: IndexChildren<'a>,
}

impl IndexRoot<'_> {
    /// The blocks between the root and the leaves.
    pub(crate) fn interiors(&self) -> impl Iterator<Item = u64> {
        let blocks = if self.levels == 1 { usize::MAX } else { 0 };

        self.index.numbers().take(blocks)
    }

    fn scan(&self, size: usize, scan: &Scan<'_>) -> Result<Option<(DirEntry, usize)>, Error> {
        match scan.positions {
            Positions::Settled if scan.position > 12 => return Ok(None),
            Positions::Exact if !matches!(scan.position, 0 | 12) => {
                return Err(Error::InvalidPosition);
            }
            Positions::Exact | Positions::Settled => {}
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

/// The new checksum of a block of the index, and its place. The entries start at
/// `start`.
pub(crate) fn index_checksum(bytes: &[u8], start: usize, seed: InodeSeed) -> Option<(usize, u32)> {
    let header = Bytes(bytes);
    let limit = usize::from(header.u16(start)?);
    let count = usize::from(header.u16(start + 2)?);
    let tail = start + limit * 8;
    let used = bytes.get(..start + count * 8)?;

    Some((tail + 4, seed.directory_index(used, &header.array(tail)?)))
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

    if let Some(seed) = context.seed
        && !context.checked
    {
        let (place, sum) = index_checksum(bytes, start, seed)?;
        if header.u32(place)? != sum {
            return None;
        }
    }
    let children = IndexChildren(bytes.get(start..start + count * 8)?);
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
                    positions: Positions::Exact,
                    room: None,
                    budget: &mut Budget::new(),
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
        self.scan_directory(
            dir,
            DirectoryQuery {
                from,
                name: None,
                positions: Positions::Exact,
                room: None,
                budget: &mut Budget::new(),
            },
        )
    }

    /// Goes on until the first matching entry, the end, or the end of the
    /// budget. Without an entry, it notes the first block with enough room.
    pub(crate) fn scan_directory(
        &mut self,
        dir: &Inode,
        query: DirectoryQuery<'_>,
    ) -> Result<DirStep, Error> {
        let DirectoryQuery {
            from,
            name,
            positions,
            mut room,
            budget,
        } = query;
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
        let mut offset = from.offset;
        while offset < dir.metadata.size {
            if !budget.fits(cost) {
                return Ok(DirStep::More(dir.dir_position(offset)));
            }

            let logical = offset / size;
            let scan = Scan {
                logical,
                position: usize::try_from(offset % size).map_err(|_| dir.corrupt())?,
                positions,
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
                    room: room.as_deref_mut(),
                    budget: &mut *budget,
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
            let interior = view.index_root(bytes)?.interiors().any(|at| at == lookup);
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
            view.index_root(bytes)?.scan(size, &context.scan)?
        } else if root {
            view.interior(bytes)?;
            if context.scan.position != 0 && context.scan.positions == Positions::Exact {
                return Err(Error::InvalidPosition);
            }
            None
        } else {
            view.leaf(bytes, (&context.scan, context.room))?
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
    room: Option<&'a mut Room>,
    budget: &'a mut Budget,
}

pub(crate) struct DirectoryQuery<'a> {
    pub(crate) from: DirPosition,
    /// Without a name, every entry matches.
    pub(crate) name: Option<&'a [u8]>,
    pub(crate) positions: Positions,
    pub(crate) room: Option<&'a mut Room>,
    pub(crate) budget: &'a mut Budget,
}
