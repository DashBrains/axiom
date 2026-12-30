//! What a volume has on the disk and in its log, read by code that the library
//! does not share. It takes damaged volumes, so it checks no checksum, and says
//! rather too much than too little about what belongs to a file.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;

use ext4::checksum::{InodeSeed, MetadataSeed};

pub(crate) const RECORD: usize = 256;
pub(crate) const DESCRIPTOR: usize = 64;
pub(crate) const MAGIC: u32 = 0xc03b_3998;
const EXTENTS: u32 = 0x8_0000;
const INDEX: u32 = 0x1000;
/// The flag of an inode that counts whole blocks and not sectors.
const WHOLE_BLOCKS: u32 = 0x4_0000;
const JOURNAL: u32 = 8;
const RESIZE: u32 = 7;

pub(crate) type Bytes = Arc<[u8]>;

pub(crate) fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub(crate) fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap())
}

pub(crate) fn split(bytes: &[u8], [low, high]: [usize; 2]) -> u32 {
    u32::from(le16(bytes, low)) | (u32::from(le16(bytes, high)) << 16)
}

/// The number of a block, whose low half has 32 bits. The high one has 16 bits
/// or 32.
fn place(low: u32, high: u32) -> usize {
    usize::try_from(u64::from(high) << 32 | u64::from(low)).unwrap()
}

/// The checksum of these bytes, which starts from `state`.
pub(crate) fn crc(state: u32, bytes: &[u8]) -> u32 {
    MetadataSeed::from_stored(state).inode_bitmap(bytes)
}

/// The checksum of a journal block whose field has zeros.
pub(crate) fn crc_without(state: u32, block: &[u8], field: usize) -> u32 {
    crc(
        crc(crc(state, &block[..field]), &[0; 4]),
        &block[field + 4..],
    )
}

/// The blocks of a volume. Copies share all that no write changed.
#[derive(Clone)]
pub(crate) struct Disk {
    pub(crate) block: usize,
    pub(crate) count: usize,
    base: Arc<HashMap<usize, Bytes>>,
    changed: BTreeMap<usize, Bytes>,
    zeros: Bytes,
}

impl Disk {
    pub(crate) fn new(block: usize, blocks: impl Iterator<Item = Vec<u8>>) -> Self {
        let mut count = 0;
        let mut base = HashMap::new();
        for bytes in blocks {
            if bytes.iter().any(|&byte| byte != 0) {
                base.insert(count, Bytes::from(bytes));
            }
            count += 1;
        }

        Self {
            block,
            count,
            base: Arc::new(base),
            changed: BTreeMap::new(),
            zeros: vec![0; block].into(),
        }
    }

    pub(crate) fn read(&self, block: usize) -> &Bytes {
        assert!(block < self.count, "block {block} is outside the volume");
        self.changed
            .get(&block)
            .or_else(|| self.base.get(&block))
            .unwrap_or(&self.zeros)
    }

    pub(crate) fn write(&mut self, block: usize, bytes: &[u8]) {
        assert!(block < self.count && bytes.len() == self.block);
        self.changed.insert(block, bytes.into());
    }

    /// Makes the changes a part of what later copies share.
    pub(crate) fn settle(&mut self) {
        let changed = std::mem::take(&mut self.changed);
        Arc::make_mut(&mut self.base).extend(changed);
    }
}

/// An image in the log, and the tag that names it.
#[derive(Clone)]
pub(crate) struct Logged {
    pub(crate) bytes: Bytes,
    pub(crate) image: usize,
    pub(crate) descriptor: usize,
    pub(crate) tag: usize,
    pub(crate) sequence: u32,
}

/// The disk, and the images that wait in the log.
#[derive(Clone)]
pub(crate) struct State {
    pub(crate) disk: Disk,
    pub(crate) logged: BTreeMap<usize, Logged>,
}

impl State {
    /// The block as a mount would find it.
    pub(crate) fn read(&self, block: usize) -> &Bytes {
        match self.logged.get(&block) {
            Some(logged) => &logged.bytes,
            None => self.disk.read(block),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Header {
    pub(crate) uuid: [u8; 16],
    pub(crate) start: u32,
    pub(crate) sequence: u32,
}

impl Header {
    pub(crate) fn of(block: &[u8]) -> Self {
        Self {
            uuid: block[0x30..0x40].try_into().unwrap(),
            start: be32(block, 0x1c),
            sequence: be32(block, 0x18),
        }
    }

    pub(crate) fn seed(&self) -> u32 {
        crc(u32::MAX, &self.uuid)
    }
}

/// What a block of fixed metadata is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fixed {
    Super,
    Descriptors,
    /// Copies of both, and blocks that let the volume grow.
    Spare,
    BlockBitmap(usize),
    InodeBitmap(usize),
    /// The first inode of the block.
    Table(u32),
    /// The place in the log.
    Journal(usize),
    OrphanFile,
}

/// The numbers in the superblock that never change, and the places that follow
/// from them.
pub(crate) struct Layout {
    pub(crate) block: usize,
    pub(crate) first: usize,
    pub(crate) blocks: usize,
    pub(crate) per_group: usize,
    pub(crate) inodes_per_group: u32,
    pub(crate) groups: usize,
    pub(crate) first_inode: u32,
    pub(crate) seed: MetadataSeed,
    pub(crate) journal: Vec<usize>,
    pub(crate) orphan_file: Option<u32>,
    pub(crate) orphan_blocks: Vec<usize>,
    /// The fixed blocks that no descriptor names.
    places: HashMap<usize, Fixed>,
}

/// The blocks that an inode says it has.
#[derive(Default)]
pub(crate) struct Claims {
    pub(crate) nodes: Vec<usize>,
    /// The first logical block, and the physical ones.
    pub(crate) runs: Vec<(usize, Range<usize>)>,
    pub(crate) attributes: Option<usize>,
}

impl Claims {
    pub(crate) fn has(&self, block: usize) -> bool {
        self.has_metadata(block) || self.has_data(block)
    }

    pub(crate) fn has_metadata(&self, block: usize) -> bool {
        self.nodes.contains(&block) || self.attributes == Some(block)
    }

    pub(crate) fn has_data(&self, block: usize) -> bool {
        self.runs.iter().any(|(_, run)| run.contains(&block))
    }
}

/// A name in a directory.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) directory: u32,
    pub(crate) name: Vec<u8>,
    pub(crate) inode: u32,
}

impl Layout {
    pub(crate) fn read(state: &State) -> Self {
        let block = state.disk.block;
        let first = usize::from(block == 1024);
        let sb = state.read(first)[1024 % block..][..1024].to_vec();
        let blocks = place(le32(&sb, 4), le32(&sb, 0x150));
        let per_group = le32(&sb, 0x20) as usize;
        let stored = le32(&sb, 0x60) & 0x2000 != 0;
        let groups = (blocks - first).div_ceil(per_group);
        let mut layout = Self {
            block,
            first,
            blocks,
            per_group,
            inodes_per_group: le32(&sb, 0x28),
            groups,
            first_inode: le32(&sb, 0x54),
            seed: if stored {
                MetadataSeed::from_stored(le32(&sb, 0x270))
            } else {
                MetadataSeed::from_uuid(&sb[0x68..0x78].try_into().unwrap())
            },
            journal: Vec::new(),
            orphan_file: (le32(&sb, 0x5c) & 0x1000 != 0).then(|| le32(&sb, 0x280)),
            orphan_blocks: Vec::new(),
            places: HashMap::new(),
        };
        layout.journal = layout.file_blocks(state, JOURNAL);
        if let Some(number) = layout.orphan_file {
            layout.orphan_blocks = layout.file_blocks(state, number);
        }

        let table = (groups * DESCRIPTOR).div_ceil(block);
        let spare = table + usize::from(le16(&sb, 0xce));
        for group in 0..groups {
            if !has_copy(group) {
                continue;
            }
            let start = first + group * per_group;
            for at in start..=(start + spare).min(blocks - 1) {
                let kind = match (group, at - start) {
                    (0, 0) => Fixed::Super,
                    (0, at) if at <= table => Fixed::Descriptors,
                    _ => Fixed::Spare,
                };
                layout.places.insert(at, kind);
            }
        }
        // The resize inode names one block with pointers, which has no extents.
        let resize = le32(&layout.record(state, RESIZE), 0x28 + 13 * 4) as usize;
        if resize != 0 {
            layout.places.insert(resize, Fixed::Spare);
        }
        for (place, &at) in layout.journal.iter().enumerate() {
            layout.places.insert(at, Fixed::Journal(place));
        }
        for &at in &layout.orphan_blocks {
            layout.places.insert(at, Fixed::OrphanFile);
        }

        layout
    }

    fn file_blocks(&self, state: &State, number: u32) -> Vec<usize> {
        let claims = self.claims(state, number);
        claims.runs.into_iter().flat_map(|(_, run)| run).collect()
    }

    /// The superblock in its block.
    pub(crate) fn superblock_at(&self) -> (usize, usize) {
        (self.first, 1024 % self.block)
    }

    pub(crate) fn superblock(&self, state: &State) -> Vec<u8> {
        let (block, at) = self.superblock_at();

        state.read(block)[at..at + 1024].to_vec()
    }

    pub(crate) fn descriptor_at(&self, group: usize) -> (usize, usize) {
        let at = group * DESCRIPTOR;

        (self.first + 1 + at / self.block, at % self.block)
    }

    pub(crate) fn descriptor(&self, state: &State, group: usize) -> [u8; DESCRIPTOR] {
        let (block, at) = self.descriptor_at(group);

        state.read(block)[at..at + DESCRIPTOR].try_into().unwrap()
    }

    pub(crate) fn last_inode(&self) -> u32 {
        u32::try_from(self.groups).unwrap() * self.inodes_per_group
    }

    /// `None` if the number or the place of its table is outside the volume.
    pub(crate) fn record_at(&self, state: &State, number: u32) -> Option<(usize, usize)> {
        if number == 0 || number > self.last_inode() {
            return None;
        }
        let group = (number - 1) / self.inodes_per_group;
        let at = ((number - 1) % self.inodes_per_group) as usize * RECORD;
        let raw = self.descriptor(state, group as usize);
        let table = place(le32(&raw, 8), le32(&raw, 0x28));
        let block = table.checked_add(at / self.block)?;

        (block < self.blocks).then_some((block, at % self.block))
    }

    pub(crate) fn record(&self, state: &State, number: u32) -> [u8; RECORD] {
        self.record_at(state, number)
            .map_or([0; RECORD], |(block, at)| {
                state.read(block)[at..at + RECORD].try_into().unwrap()
            })
    }

    pub(crate) fn inode_seed(&self, number: u32, record: &[u8]) -> InodeSeed {
        self.seed.inode(number, le32(record, 0x64))
    }

    /// Everything that an inode says it has, however wrong that is.
    pub(crate) fn claims(&self, state: &State, number: u32) -> Claims {
        let record = self.record(state, number);
        let mut claims = Claims::default();
        let attributes = place(le32(&record, 0x68), le16(&record, 0x76).into());
        if attributes != 0 {
            claims.attributes = Some(attributes);
        }
        if le32(&record, 0x20) & EXTENTS != 0 {
            self.node((state, &record[0x28..0x64]), &mut claims);
        }

        claims
    }

    fn node(&self, (state, bytes): (&State, &[u8]), claims: &mut Claims) {
        let (entries, _) = bytes[12..].as_chunks::<12>();
        for entry in entries.iter().take(usize::from(le16(bytes, 2))) {
            let logical = le32(entry, 0) as usize;
            if le16(bytes, 6) == 0 {
                let raw = usize::from(le16(entry, 4));
                let length = if raw > 32768 { raw - 32768 } else { raw };
                let start = place(le32(entry, 8), le16(entry, 6).into());
                claims.runs.push((logical, start..start + length));
                continue;
            }
            let child = place(le32(entry, 4), le16(entry, 8).into());
            // A tree that names a node twice can have a cycle.
            if child < self.blocks && !claims.nodes.contains(&child) {
                claims.nodes.push(child);
                self.node((state, state.read(child)), claims);
            }
        }
    }

    /// The nodes that a call reads on its way to a logical block. A tree with
    /// damage can have more than one way, and the first is taken.
    pub(crate) fn way(&self, state: &State, (number, logical): (u32, usize)) -> Vec<usize> {
        let record = self.record(state, number);
        let mut nodes = Vec::new();
        if le32(&record, 0x20) & EXTENTS == 0 {
            return nodes;
        }
        let mut node = &record[0x28..0x64];
        while le16(node, 6) > 0 {
            let (entries, _) = node[12..].as_chunks::<12>();
            let child = entries
                .iter()
                .take(usize::from(le16(node, 2)))
                .take_while(|entry| le32(*entry, 0) as usize <= logical)
                .last()
                .map(|entry| place(le32(entry, 4), le16(entry, 8).into()));
            let Some(child) = child.filter(|child| *child < self.blocks) else {
                break;
            };
            if nodes.contains(&child) {
                break;
            }
            nodes.push(child);
            node = state.read(child);
        }

        nodes
    }

    /// True if the bitmap says that the block is free.
    pub(crate) fn is_free(&self, state: &State, block: usize) -> bool {
        if !(self.first..self.blocks).contains(&block) {
            return false;
        }
        let group = self.group_of(block);
        let raw = self.descriptor(state, group);
        if le16(&raw, 0x12) & 2 != 0 {
            return true;
        }
        let index = block - self.first - group * self.per_group;
        let bitmap = place(le32(&raw, 0), le32(&raw, 0x20));

        bitmap < self.blocks && state.read(bitmap)[index / 8] & (1 << (index % 8)) == 0
    }

    pub(crate) fn is_indexed(&self, state: &State, number: u32) -> bool {
        le32(&self.record(state, number), 0x20) & INDEX != 0
    }

    /// The checksum of a block of the orphan file.
    pub(crate) fn orphan_sum(&self, state: &State, (block, bytes): (usize, &[u8])) -> u32 {
        let file = self.orphan_file.unwrap();
        let mut covered = (block as u64).to_le_bytes().to_vec();
        covered.extend_from_slice(&bytes[..bytes.len() - 8]);

        self.inode_seed(file, &self.record(state, file))
            .block_prefix(&covered)
    }

    /// True if the bitmap says that the inode is in use.
    pub(crate) fn uses_inode(&self, state: &State, number: u32) -> bool {
        let group = ((number - 1) / self.inodes_per_group) as usize;
        let index = ((number - 1) % self.inodes_per_group) as usize;
        let raw = self.descriptor(state, group);
        let bitmap = place(le32(&raw, 4), le32(&raw, 0x24));

        le16(&raw, 0x12) & 1 == 0
            && bitmap < self.blocks
            && state.read(bitmap)[index / 8] & (1 << (index % 8)) != 0
    }

    pub(crate) fn group_of(&self, block: usize) -> usize {
        block.saturating_sub(self.first) / self.per_group
    }

    /// The fixed metadata of the volume with the places that its descriptors
    /// name now.
    pub(crate) fn fixed(&self, state: &State) -> HashMap<usize, Fixed> {
        let mut fixed = self.places.clone();
        let table_blocks = self.inodes_per_group as usize * RECORD / self.block;
        for group in 0..self.groups {
            let raw = self.descriptor(state, group);
            let [blocks, inodes, table] =
                [0, 4, 8].map(|field| place(le32(&raw, field), le32(&raw, field + 0x20)));
            fixed.insert(blocks, Fixed::BlockBitmap(group));
            fixed.insert(inodes, Fixed::InodeBitmap(group));
            let first = u32::try_from(group).unwrap() * self.inodes_per_group + 1;
            for index in 0..table_blocks {
                let inodes = u32::try_from(index * self.block / RECORD).unwrap();
                // A damaged place can be the last number there is.
                if let Some(block) = table.checked_add(index) {
                    fixed.insert(block, Fixed::Table(first + inodes));
                }
            }
        }

        fixed
    }

    /// Every inode that a mount must finish, whether or not it can.
    pub(crate) fn orphans(&self, state: &State) -> BTreeSet<u32> {
        let mut found: BTreeSet<_> = self
            .orphan_blocks
            .iter()
            .flat_map(|&block| orphan_entries(state.read(block)))
            .filter(|&inode| inode != 0)
            .collect();
        let mut next = le32(&self.superblock(state), 0xe8);
        while next != 0 && next <= self.last_inode() && found.insert(next) {
            next = le32(&self.record(state, next), 0x14);
        }

        found
    }

    /// The names of the volume, without `.` and `..`.
    pub(crate) fn entries(&self, state: &State) -> Vec<Entry> {
        let mut entries = Vec::new();
        for directory in self.inodes(state) {
            if le16(&self.record(state, directory), 0) >> 12 != 4 {
                continue;
            }
            for block in self.claimed_data(state, directory) {
                let bytes = state.read(block);
                for at in records(bytes) {
                    let inode = le32(bytes, at);
                    let end = at + 8 + usize::from(bytes[at + 6]);
                    let name = bytes.get(at + 8..end).unwrap_or_default();
                    if inode != 0 && !matches!(name, b"" | b"." | b"..") {
                        entries.push(Entry {
                            directory,
                            name: name.to_vec(),
                            inode,
                        });
                    }
                }
            }
        }

        entries
    }

    /// The root and every other inode in use that is not reserved, except for
    /// the orphan file.
    pub(crate) fn inodes(&self, state: &State) -> Vec<u32> {
        [2].into_iter()
            .chain(self.first_inode..=self.last_inode())
            .filter(|&number| Some(number) != self.orphan_file && self.uses_inode(state, number))
            .collect()
    }

    /// Compares every bitmap and count of a whole volume with what its inodes and
    /// directories have. No file waits.
    pub(crate) fn audit(&self, state: &State) -> Result<(), String> {
        let mut owners: HashMap<usize, u32> = HashMap::new();
        let mut shared: HashMap<usize, u32> = HashMap::new();
        let mut names: HashMap<u32, u32> = HashMap::new();
        for entry in self.entries(state) {
            let is_directory = le16(&self.record(state, entry.inode), 0) >> 12 == 4;
            *names.entry(entry.inode).or_default() += 1;
            // The entry `..` of the lower one.
            *names.entry(entry.directory).or_default() += u32::from(is_directory);
        }
        let all: Vec<_> = (1..=self.last_inode())
            .filter(|&number| self.uses_inode(state, number))
            .collect();
        for &number in &all {
            let record = self.record(state, number);
            let claims = self.claims(state, number);
            let data = claims.runs.iter().flat_map(|(_, run)| run.clone());
            for block in data.chain(claims.nodes.iter().copied()) {
                if let Some(other) = owners.insert(block, number) {
                    return Err(format!("inodes {other} and {number} have block {block}"));
                }
            }
            if let Some(block) = claims.attributes {
                *shared.entry(block).or_default() += 1;
            }

            if number == RESIZE {
                continue;
            }
            let data: usize = claims.runs.iter().map(|(_, run)| run.len()).sum();
            let count = data + claims.nodes.len() + usize::from(claims.attributes.is_some());
            let unit = if le32(&record, 0x20) & WHOLE_BLOCKS == 0 {
                self.block / 512
            } else {
                1
            };
            let stored = place(le32(&record, 0x1c), le16(&record, 0x74).into());
            if stored != count * unit {
                return Err(format!("inode {number} has {count} blocks, not {stored}"));
            }
            if number != 2 && number < self.first_inode || Some(number) == self.orphan_file {
                continue;
            }
            // A directory also has the entry `.`, and the root has `..`.
            let own = match (number, le16(&record, 0) >> 12) {
                (2, _) => 2,
                (_, 4) => 1,
                _ => 0,
            };
            let links = own + names.get(&number).copied().unwrap_or(0);
            let stored = u32::from(le16(&record, 0x1a));
            if stored != links {
                return Err(format!("inode {number} has {links} links, not {stored}"));
            }
        }
        for (block, users) in shared {
            if le32(state.read(block), 4) != users || owners.insert(block, 0).is_some() {
                return Err(format!(
                    "the attributes in block {block} have {users} users"
                ));
            }
        }

        self.audit_groups(state, &owners)
    }

    fn audit_groups(&self, state: &State, owners: &HashMap<usize, u32>) -> Result<(), String> {
        let fixed = self.fixed(state);
        let mut totals = [0; 2];
        for group in 0..self.groups {
            let raw = self.descriptor(state, group);
            let start = self.first + group * self.per_group;
            let mut free = [0; 3];
            for block in start..(start + self.per_group).min(self.blocks) {
                let is_used = owners.contains_key(&block) || fixed.contains_key(&block);
                let is_free = self.is_free(state, block)
                    && !(le16(&raw, 0x12) & 2 != 0 && fixed.contains_key(&block));
                if is_used == is_free {
                    return Err(format!("block {block}: in use {is_used}, free {is_free}"));
                }
                free[0] += u32::from(is_free);
            }
            let first = u32::try_from(group).unwrap() * self.inodes_per_group + 1;
            for number in first..first + self.inodes_per_group {
                let is_used = self.uses_inode(state, number);
                let kind = le16(&self.record(state, number), 0) >> 12;
                free[1] += u32::from(!is_used);
                free[2] += u32::from(is_used && kind == 4);
            }
            let stored = [[0x0c, 0x2c], [0x0e, 0x2e], [0x10, 0x30]].map(|at| split(&raw, at));
            if stored != free {
                return Err(format!("group {group} has {free:?}, not {stored:?}"));
            }
            totals[0] += free[0];
            totals[1] += free[1];
        }
        let sb = self.superblock(state);
        let stored = [le32(&sb, 0x0c), le32(&sb, 0x10)];
        if stored != totals || le32(&sb, 0x158) != 0 {
            return Err(format!("the volume has {totals:?}, not {stored:?}"));
        }

        Ok(())
    }

    /// The blocks with the content of a file, at most 256 of them.
    pub(crate) fn claimed_data(&self, state: &State, number: u32) -> Vec<usize> {
        self.claims(state, number)
            .runs
            .into_iter()
            .flat_map(|(_, run)| run)
            .filter(|&block| block < self.blocks)
            .take(256)
            .collect()
    }
}

/// Where the records of a directory block start, as far as they can be read.
pub(crate) fn records(bytes: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 12 <= bytes.len() {
        starts.push(at);
        let length = usize::from(le16(bytes, at + 4));
        if length < 8 {
            break;
        }
        at += length;
    }

    starts
}

pub(crate) fn orphan_entries(block: &[u8]) -> impl Iterator<Item = u32> {
    (0..block.len() / 4 - 2).map(|place| le32(block, place * 4))
}

/// Groups with a copy of the superblock.
fn has_copy(group: usize) -> bool {
    group <= 1
        || [3, 5, 7].iter().any(|&base| {
            let mut power = base;
            while power < group {
                power *= base;
            }
            power == group
        })
}
