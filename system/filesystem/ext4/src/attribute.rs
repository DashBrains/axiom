//! Format source: "Extended Attributes", Linux ext4 documentation, read 2026-12-29.

use crate::cache::{Block, Budget, Kind, Slot};
use crate::disk_bytes::Bytes;
use crate::inode::InodeContext;
use crate::{AccessList, BlockRead, Corruption, Error, Inode, InodeId, Volume};

const MAGIC: u32 = 0xea02_0000;

/// An attribute namespace and a byte name, without the namespace prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttributeName {
    pub prefix: u8,
    length: u8,
    bytes: [u8; 255],
}

impl AttributeName {
    pub fn bytes(&self) -> &[u8] {
        self.bytes
            .get(..usize::from(self.length))
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttributePosition {
    mount: u64,
    inode: InodeId,
    index: u16,
}

pub struct AttributeAt<'a> {
    pub inode: &'a Inode,
    pub at: AttributePosition,
}

#[expect(
    clippy::large_enum_variant,
    reason = "attribute names are fixed-size and must not allocate"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributeStep {
    Entry {
        name: AttributeName,
        value_len: usize,
        next: AttributePosition,
    },
    End,
}

impl Inode {
    pub fn attributes(&self) -> AttributePosition {
        AttributePosition {
            mount: self.mount,
            inode: self.id,
            index: 0,
        }
    }
}

struct Entry<'a> {
    prefix: u8,
    name: &'a [u8],
    value: &'a [u8],
}

impl<'a> Entry<'a> {
    fn key(&self) -> (u8, usize, &'a [u8]) {
        (self.prefix, self.name.len(), self.name)
    }
}

#[derive(Clone, Copy)]
struct Area<'a> {
    bytes: &'a [u8],
    first: usize,
    value_base: usize,
    end: usize,
}

impl<'a> Area<'a> {
    fn inline(bytes: &'a [u8], extra: u16) -> Option<Self> {
        if extra == 0 {
            return Some(Self::empty());
        }
        let header = 128 + usize::from(extra);
        match Bytes(bytes).u32(header) {
            None | Some(0) => Some(Self::empty()),
            Some(MAGIC) => Self::new(bytes, header + 4, header + 4).parse(Order::Unsorted),
            Some(_) => None,
        }
    }

    fn block(bytes: &'a [u8]) -> Option<Self> {
        let header = Bytes(bytes);
        if header.u32(0)? != MAGIC || header.u32(4)? == 0 || header.u32(8)? != 1 {
            return None;
        }

        Self::new(bytes, 32, 0).parse(Order::Sorted)
    }

    fn empty() -> Self {
        Self {
            bytes: &[],
            first: 0,
            value_base: 0,
            end: 0,
        }
    }

    fn new(bytes: &'a [u8], first: usize, value_base: usize) -> Self {
        Self {
            bytes,
            first,
            value_base,
            end: first,
        }
    }

    fn parse(mut self, order: Order) -> Option<Self> {
        let bytes = self.bytes;
        let mut value_start = bytes.len();
        let mut previous = None;
        loop {
            if Bytes(bytes).u32(self.end)? == 0 {
                return (self.end + 4 <= value_start).then_some(self);
            }
            let (entry, next, value_offset) = self.entry(self.end)?;
            let key = entry.key();
            match order {
                Order::Sorted => {
                    if previous.is_some_and(|previous| previous >= key) {
                        return None;
                    }
                }
                Order::Unsorted => {
                    if self.entries().any(|earlier| earlier.key() == key) {
                        return None;
                    }
                }
            }
            previous = Some(key);
            value_start = value_start.min(value_offset);
            self.end = next;
            if next > value_start {
                return None;
            }
        }
    }

    fn entry(self, offset: usize) -> Option<(Entry<'a>, usize, usize)> {
        let bytes = Bytes(self.bytes);
        let len = usize::from(bytes.byte(offset)?);
        let prefix = bytes.byte(offset + 1)?;
        if (len == 0 && !matches!(prefix, 2 | 3 | 8)) || bytes.u32(offset + 4)? != 0 {
            return None;
        }

        let name_at = offset + 16;
        let name = self.bytes.get(name_at..name_at + len)?;
        let next = name_at + len.next_multiple_of(4);
        let value_len = usize::try_from(bytes.u32(offset + 8)?).ok()?;
        let (value, value_offset) = if value_len == 0 {
            (&[][..], self.bytes.len())
        } else {
            let start = self.value_base + usize::from(bytes.u16(offset + 2)?);
            let end = start.checked_add(value_len)?;
            (self.bytes.get(start..end)?, start)
        };

        Some((
            Entry {
                prefix,
                name,
                value,
            },
            next,
            value_offset,
        ))
    }

    fn entries(self) -> impl Iterator<Item = Entry<'a>> {
        let mut offset = self.first;
        core::iter::from_fn(move || {
            if offset >= self.end {
                return None;
            }
            let (entry, next, _) = self.entry(offset)?;
            offset = next;
            Some(entry)
        })
    }
}

enum Order {
    Sorted,
    Unsorted,
}

struct Areas<'a> {
    inline: Area<'a>,
    block: Area<'a>,
}

impl<'a> Areas<'a> {
    fn entries(&self) -> impl Iterator<Item = Entry<'a>> {
        self.inline.entries().chain(self.block.entries())
    }

    fn access_lists(&self) -> (AccessList, AccessList) {
        let mut access = AccessList::Absent;
        let mut default = AccessList::Absent;
        for entry in self.entries().filter(|entry| entry.name.is_empty()) {
            match entry.prefix {
                2 => access = AccessList::Present,
                3 => default = AccessList::Present,
                _ => {}
            }
        }

        (access, default)
    }
}

impl<D: BlockRead> Volume<D> {
    pub(crate) fn read_access_lists(
        &mut self,
        inode: &mut Inode,
        visit: InlineVisit<'_>,
    ) -> Result<(), Error> {
        if inode.contents().is_err() {
            return Ok(());
        }

        let external = self.attribute_slot(inode, visit.budget)?;
        let areas = self.attribute_areas(
            inode,
            AttributeSlots {
                inline: visit.slot,
                external,
            },
        )?;
        (
            inode.metadata.access_list,
            inode.metadata.default_access_list,
        ) = areas.access_lists();
        if let Some(slot) = external {
            self.cache.confirm(slot);
        }

        Ok(())
    }

    /// Returns the next attribute and copies its entire value.
    ///
    /// # Errors
    ///
    /// A foreign inode, an invalid position, unsupported inode flags, or an
    /// I/O or metadata failure. A short buffer returns the required length
    /// and leaves the position usable for a retry.
    pub fn attribute(
        &mut self,
        at: AttributeAt<'_>,
        value: &mut [u8],
    ) -> Result<AttributeStep, Error> {
        let inode = at.inode;
        self.check_mount(inode)?;
        if at.at.mount != self.mount {
            return Err(Error::WrongVolume);
        }
        if at.at.inode != inode.id {
            return Err(Error::InvalidPosition);
        }
        inode.contents()?;

        let mut budget = Budget::new();
        let block = Block {
            physical: inode.location.block,
            kind: Kind::InodeTable,
        };
        let inline_slot = self.visit(block, &mut budget)?;
        let bytes = self
            .inode_bytes(inline_slot, inode.location)
            .ok_or(inode.corrupt())?;
        let checked = Inode::parse(
            bytes,
            InodeContext {
                mount: self.mount,
                number: inode.id.number,
                location: inode.location,
                sb: &self.sb,
                names: inode.names(),
            },
        )?;
        if checked.id != inode.id {
            return Err(Error::NotFound);
        }
        self.cache.confirm(inline_slot);
        let external = self.attribute_slot(inode, &mut budget)?;
        let areas = self.attribute_areas(
            inode,
            AttributeSlots {
                inline: inline_slot,
                external,
            },
        )?;
        let step = if let Some(entry) = areas.entries().nth(usize::from(at.at.index)) {
            let value_len = entry.value.len();
            let out = value
                .get_mut(..value_len)
                .ok_or(Error::BufferTooSmall { needed: value_len })?;
            let mut bytes = [0; 255];
            let length = u8::try_from(entry.name.len()).map_err(|_| inode.corrupt())?;
            bytes
                .get_mut(..entry.name.len())
                .ok_or(inode.corrupt())?
                .copy_from_slice(entry.name);
            out.copy_from_slice(entry.value);

            AttributeStep::Entry {
                name: AttributeName {
                    prefix: entry.prefix,
                    bytes,
                    length,
                },
                value_len,
                next: AttributePosition {
                    index: at.at.index + 1,
                    ..at.at
                },
            }
        } else {
            AttributeStep::End
        };
        if let Some(slot) = external {
            self.cache.confirm(slot);
        }

        Ok(step)
    }

    fn attribute_slot(
        &mut self,
        inode: &Inode,
        budget: &mut Budget,
    ) -> Result<Option<Slot>, Error> {
        let physical = inode.attribute_block;
        if physical == 0 {
            return Ok(None);
        }
        if !self.sb.geometry.data_range(&(physical..physical + 1)) {
            return Err(Corruption::AttributeBlock(physical).into());
        }

        self.visit(
            Block {
                physical,
                kind: Kind::Attribute,
            },
            budget,
        )
        .map(Some)
    }

    fn attribute_areas(&self, inode: &Inode, slots: AttributeSlots) -> Result<Areas<'_>, Error> {
        // The table slot was the most recent access before loading the
        // attribute block, so loading the second slot cannot evict it.
        let bytes = self
            .inode_bytes(slots.inline, inode.location)
            .ok_or(inode.corrupt())?;
        let inline = Area::inline(bytes, inode.extra).ok_or(inode.corrupt())?;
        let block = if let Some(slot) = slots.external {
            let invalid = Corruption::AttributeBlock(inode.attribute_block);
            let bytes = self.cache.bytes(slot, self.sb.geometry.block_bytes())?;
            let block = Area::block(bytes).ok_or(invalid)?;
            if !slot.checked
                && let Some(seed) = self.sb.checksums.seed()
                && seed.attribute_block(inode.attribute_block, bytes) != Bytes(bytes).u32(0x10)
            {
                return Err(invalid.into());
            }
            if inline
                .entries()
                .any(|a| block.entries().any(|b| a.key() == b.key()))
            {
                return Err(invalid.into());
            }
            block
        } else {
            Area::empty()
        };

        Ok(Areas { inline, block })
    }
}

struct AttributeSlots {
    inline: Slot,
    external: Option<Slot>,
}

pub(crate) struct InlineVisit<'a> {
    pub(crate) slot: Slot,
    pub(crate) budget: &'a mut Budget,
}
