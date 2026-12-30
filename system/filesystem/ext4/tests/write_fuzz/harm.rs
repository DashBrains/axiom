//! Damage to one place of a volume. Most of it gets right checksums, because the
//! library finds everything else at once.

use ext4::checksum;

use super::ground::{
    Claims, DESCRIPTOR, Entry, Fixed, Layout, MAGIC, RECORD, State, crc, crc_without, le16, le32,
    records,
};
use super::log::WORD;
use crate::rng::Rng;

/// What is damaged, for the counts of the test.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Harm {
    Superblock,
    Descriptor,
    /// Blocks of a file or fixed metadata that the bitmap calls free.
    FreedBlocks,
    /// Free blocks that the bitmap calls used.
    LostBlocks,
    InodeBitmap,
    Inode,
    Extent,
    Directory,
    Attributes,
    Orphans,
    JournalHeader,
    Log,
    /// Bits or a whole block, without new checksums.
    Raw,
}

/// Inodes whose metadata was damaged. The calls prefer them.
pub(crate) type Hurt = Vec<u32>;

/// A volume before the damage, with what the damage needs to know about it.
pub(crate) struct Ground<'a> {
    pub(crate) layout: &'a Layout,
    pub(crate) entries: &'a [Entry],
    pub(crate) state: &'a mut State,
    pub(crate) rng: &'a mut Rng,
}

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

fn put_split(bytes: &mut [u8], [low, high]: [usize; 2], value: u32) {
    let value = value.to_le_bytes();
    put(bytes, low, &value[..2]);
    put(bytes, high, &value[2..]);
}

/// A field, its bytes, and a value at the edge of what is valid.
type Field = (usize, usize, u64);

const SUPERBLOCK: &[Field] = &[
    (0x04, 4, 2048),
    (0x08, 4, 100),
    (0x0c, 4, 100),
    (0x10, 4, 11),
    (0x14, 4, 1),
    (0x20, 4, 8192),
    (0x28, 4, 128),
    (0x3a, 2, 3),
    (0x54, 4, 11),
    (0x58, 2, 256),
    (0x60, 4, 0x2c6),
    (0x64, 4, 0x46b),
    (0xe8, 4, 12),
    (0x158, 4, 0),
    (0x15c, 2, 32),
    (0x15e, 2, 32),
    (0x174, 1, 4),
    (0x280, 4, 12),
];
const GROUP: &[Field] = &[
    (0x00, 4, 40),
    (0x04, 4, 41),
    (0x08, 4, 42),
    (0x0c, 2, 100),
    (0x0e, 2, 100),
    (0x10, 2, 3),
    (0x12, 2, 4),
    (0x1c, 2, 100),
    (0x20, 4, 1),
    (0x24, 4, 1),
    (0x28, 4, 1),
    (0x2c, 2, 0),
    (0x32, 2, 0),
];
const INODE: &[Field] = &[
    (0x00, 2, 0x81a4),
    (0x00, 2, 0x41ed),
    (0x00, 2, 0xa1ff),
    (0x04, 4, 5000),
    (0x14, 4, 12),
    (0x1a, 2, 2),
    (0x1c, 4, 8),
    (0x20, 4, 0x8_0000),
    (0x20, 4, 0x8_1000),
    (0x28, 2, 0xf30a),
    (0x2a, 2, 2),
    (0x2e, 2, 2),
    (0x64, 4, 7),
    (0x68, 4, 60),
    (0x6c, 4, 0),
    (0x76, 2, 1),
    (0x80, 2, 32),
];

impl Ground<'_> {
    /// Damages one place. Returns what it was, and the inodes that it hurt.
    pub(crate) fn harm(&mut self) -> Option<(Harm, Hurt)> {
        let harm = match self.rng.below(32) {
            0 => Harm::Superblock,
            1..4 => Harm::Descriptor,
            4..7 => Harm::FreedBlocks,
            7 => Harm::LostBlocks,
            8..11 => Harm::InodeBitmap,
            11..15 => Harm::Inode,
            15..21 => Harm::Extent,
            21..26 => Harm::Directory,
            26 => Harm::Attributes,
            27 | 28 => Harm::Orphans,
            29 => Harm::JournalHeader,
            30 => Harm::Log,
            _ => Harm::Raw,
        };
        let hurt = match harm {
            Harm::Superblock => {
                self.superblock(|sb, rng| field(sb, SUPERBLOCK, rng));
                Some(Hurt::new())
            }
            Harm::Descriptor => {
                let group = self.rng.below(self.layout.groups);
                self.descriptor(group, |raw, rng| field(raw, GROUP, rng));
                Some(Hurt::new())
            }
            Harm::FreedBlocks => self.free_blocks(),
            Harm::LostBlocks => self.lose_blocks(),
            Harm::InodeBitmap => self.inode_bits(),
            Harm::Inode => {
                let number = self.any_inode();
                self.record(number, |record, rng| field(record, INODE, rng));
                Some(vec![number])
            }
            Harm::Extent => self.extent(),
            Harm::Directory => self.directory(),
            Harm::Attributes => self.attributes(),
            Harm::Orphans => self.orphans(),
            Harm::JournalHeader => {
                self.journal_header();
                Some(Hurt::new())
            }
            Harm::Log => self.log(),
            Harm::Raw => {
                self.raw();
                Some(Hurt::new())
            }
        };

        hurt.map(|hurt| (harm, hurt))
    }

    /// The root, an inode with a name, or rarely any other one in use.
    fn any_inode(&mut self) -> u32 {
        if self.rng.below(8) == 0 || self.entries.is_empty() {
            // Earlier damage can hide them all.
            let all = self.layout.inodes(self.state);
            return match all.len() {
                0 => 2,
                count => all[self.rng.below(count)],
            };
        }

        self.entries[self.rng.below(self.entries.len())].inode
    }

    fn any_directory(&mut self) -> u32 {
        if self.entries.is_empty() {
            return 2;
        }

        self.entries[self.rng.below(self.entries.len())].directory
    }

    /// An inode with blocks, most often another one than the first try finds.
    fn with_blocks(&mut self) -> Option<(u32, Claims)> {
        (0..12).find_map(|_| {
            let number = self.any_inode();
            let claims = self.layout.claims(self.state, number);

            (!claims.runs.is_empty()).then_some((number, claims))
        })
    }

    /// A block that an extent, a pointer, or an entry must not name.
    fn wrong_block(&mut self) -> usize {
        match self.rng.below(8) {
            0 => self.layout.blocks,
            1 => 0,
            2 => self.rng.below(self.layout.blocks),
            3 | 4 => {
                let fixed = self.layout.fixed(self.state);
                let mut blocks: Vec<_> = fixed.into_iter().collect();
                blocks.sort_unstable_by_key(|&(block, _)| block);
                // Most of them belong to the journal.
                if self.rng.below(4) != 0 {
                    blocks.retain(|(_, kind)| !matches!(kind, Fixed::Journal(_)));
                }
                blocks[self.rng.below(blocks.len())].0
            }
            _ => self.with_blocks().map_or(0, |(_, claims)| {
                let named = self.rng.below(claims.nodes.len() + claims.runs.len());
                match claims.nodes.get(named) {
                    Some(&node) => node,
                    None => {
                        let run = &claims.runs[named - claims.nodes.len()].1;
                        run.start + self.rng.below(run.len().max(1))
                    }
                }
            }),
        }
    }

    /// Changes a block, in the log if it has an image there.
    fn edit(&mut self, block: usize, change: impl FnOnce(&mut [u8])) {
        let mut bytes = self.state.read(block).to_vec();
        change(&mut bytes);
        let Some(logged) = self.state.logged.get_mut(&block) else {
            self.state.disk.write(block, &bytes);
            return;
        };

        logged.bytes = bytes.clone().into();
        let logged = logged.clone();
        let mut flags = 0;
        if bytes[..4] == MAGIC.to_be_bytes() {
            bytes[..4].fill(0);
            flags = 1;
        }
        let header = self.state.disk.read(self.layout.journal[0]);
        let seed = crc(u32::MAX, &header[0x30..0x40]);
        let sum = crc(crc(seed, &logged.sequence.to_be_bytes()), &bytes);
        let [image, descriptor] =
            [logged.image, logged.descriptor].map(|place| self.layout.journal[place]);
        self.state.disk.write(image, &bytes);
        let mut block = self.state.disk.read(descriptor).to_vec();
        block[logged.tag + 7] = block[logged.tag + 7] & !1 | flags;
        put(&mut block, logged.tag + 12, &sum.to_be_bytes());
        let tail = block.len() - 4;
        let sum = crc_without(seed, &block, tail);
        put(&mut block, tail, &sum.to_be_bytes());
        self.state.disk.write(descriptor, &block);
    }

    fn superblock(&mut self, change: impl FnOnce(&mut [u8], &mut Rng)) {
        let (block, at) = self.layout.superblock_at();
        let mut bytes = self.state.read(block).to_vec();
        let sb: &mut [u8; 1024] = (&mut bytes[at..at + 1024]).try_into().unwrap();
        change(sb, self.rng);
        let sum = checksum::superblock(sb);
        put(sb, 0x3fc, &sum.to_le_bytes());
        self.edit(block, |block| block.copy_from_slice(&bytes));
    }

    fn descriptor(&mut self, group: usize, change: impl FnOnce(&mut [u8], &mut Rng)) {
        let (block, at) = self.layout.descriptor_at(group);
        let mut raw = self.layout.descriptor(self.state, group);
        change(&mut raw, self.rng);
        let number = u32::try_from(group).unwrap();
        let sum = self.layout.seed.descriptor(number, &raw).unwrap();
        put(&mut raw, 0x1e, &sum.to_le_bytes());
        self.edit(block, |block| put(block, at, &raw));
    }

    fn record(&mut self, number: u32, change: impl FnOnce(&mut [u8], &mut Rng)) {
        let Some((block, at)) = self.layout.record_at(self.state, number) else {
            return;
        };
        let mut record = self.layout.record(self.state, number);
        change(&mut record, self.rng);
        let extra = le16(&record, 0x80);
        let seed = self.layout.inode_seed(number, &record);
        if let Some(sum) = seed.record(&record, extra) {
            put_split(&mut record, [0x7c, 0x82], sum);
        }
        self.edit(block, |block| put(block, at, &record));
    }

    /// Changes one bitmap of a group, and maybe the count of what is free.
    fn bitmap(&mut self, of: Bitmap, change: impl FnOnce(&mut [u8])) {
        let Bitmap { group, field, bits } = of;
        let raw = self.layout.descriptor(self.state, group);
        let block = le32(&raw, field) as usize;
        if block >= self.layout.blocks {
            return;
        }
        let set = |bytes: &[u8]| {
            bytes[..bits / 8]
                .iter()
                .map(|byte| byte.count_ones())
                .sum::<u32>()
        };
        let before = set(self.state.read(block));
        self.edit(block, change);
        let bytes = self.state.read(block).clone();
        let sum = self.layout.seed.inode_bitmap(&bytes[..bits / 8]);
        let counts = self.rng.below(2) == 0;
        self.descriptor(group, |raw, _| {
            // The fields of the inode bitmap follow those of the other one.
            let next = field / 2;
            put_split(raw, [0x18 + next, 0x38 + next], sum);
            if counts {
                let count = [0x0c + next, 0x2c + next];
                let free = super::ground::split(raw, count);
                let free = (free + before).saturating_sub(set(&bytes));
                put_split(raw, count, free);
            }
        });
    }

    /// The bitmap calls a part of a file free, or some fixed metadata.
    fn free_blocks(&mut self) -> Option<Hurt> {
        let (block, hurt) = if self.rng.below(4) == 0 {
            (self.wrong_block(), Hurt::new())
        } else {
            let (number, claims) = self.with_blocks()?;
            // Half of them metadata, of which even a large file has little.
            let mut metadata = claims.nodes;
            metadata.extend(claims.attributes);
            let block = if metadata.is_empty() || self.rng.below(2) == 0 {
                claims.runs[self.rng.below(claims.runs.len())].1.start
            } else {
                metadata[self.rng.below(metadata.len())]
            };
            (block, vec![number])
        };
        self.block_bits(block, |byte, bit| byte & !bit)
            .then_some(hurt)
    }

    fn lose_blocks(&mut self) -> Option<Hurt> {
        let block = self.rng.below(self.layout.blocks);

        self.block_bits(block, |byte, bit| byte | bit)
            .then_some(Hurt::new())
    }

    /// Changes the bits of one to eight blocks in a row.
    fn block_bits(&mut self, block: usize, change: impl Fn(u8, u8) -> u8) -> bool {
        if !(self.layout.first..self.layout.blocks).contains(&block) {
            return false;
        }
        let group = self.layout.group_of(block);
        let index = block - self.layout.first - group * self.layout.per_group;
        let count = 1 + self.rng.below(8);
        let per_group = self.layout.per_group;
        let bitmap = Bitmap {
            group,
            field: 0,
            bits: per_group,
        };
        self.bitmap(bitmap, |bytes| {
            for index in index..(index + count).min(per_group) {
                bytes[index / 8] = change(bytes[index / 8], 1 << (index % 8));
            }
        });

        true
    }

    /// An inode in use that is free, or a free one that is in use.
    fn inode_bits(&mut self) -> Option<Hurt> {
        let number = if self.rng.below(3) == 0 {
            1 + u32::try_from(self.rng.below(self.layout.last_inode() as usize)).unwrap()
        } else {
            self.any_inode()
        };
        let per_group = self.layout.inodes_per_group;
        let index = ((number - 1) % per_group) as usize;
        let bitmap = Bitmap {
            group: ((number - 1) / per_group) as usize,
            field: 4,
            bits: per_group as usize,
        };
        self.bitmap(bitmap, |bytes| bytes[index / 8] ^= 1 << (index % 8));

        Some(vec![number])
    }

    /// One field in a node of the extent tree of a file.
    fn extent(&mut self) -> Option<Hurt> {
        let (number, claims) = self.with_blocks()?;
        let block = self.wrong_block();
        let place = self.rng.below(claims.nodes.len() + 1);
        let change = |node: &mut [u8], rng: &mut Rng| extent_field(node, block, rng);
        if place == 0 {
            self.record(number, |record, rng| change(&mut record[0x28..0x64], rng));
            return Some(vec![number]);
        }

        let node = claims.nodes[place - 1];
        let mut bytes = self.state.read(node).to_vec();
        change(&mut bytes, self.rng);
        let end = 12 + 12 * usize::from(le16(&bytes, 4));
        if end + 4 <= bytes.len() {
            let record = self.layout.record(self.state, number);
            let seed = self.layout.inode_seed(number, &record);
            let sum = seed.block_prefix(&bytes[..end]);
            put(&mut bytes, end, &sum.to_le_bytes());
        }
        self.edit(node, |node| node.copy_from_slice(&bytes));

        Some(vec![number])
    }

    /// One field of a record in a directory, or of its index.
    fn directory(&mut self) -> Option<Hurt> {
        let number = self.any_directory();
        let blocks = self.layout.claimed_data(self.state, number);
        if self.layout.is_indexed(self.state, number) && self.rng.below(3) == 0 {
            self.index(number, &blocks);
            return Some(vec![number]);
        }
        let block = *blocks.get(self.rng.below(blocks.len().max(1)))?;
        let mut bytes = self.state.read(block).to_vec();
        let starts = records(&bytes);
        let at = starts[self.rng.below(starts.len())];
        let other = self.any_inode();
        let name = self.entries.get(self.rng.below(self.entries.len().max(1)));
        let end = bytes.len();
        match self.rng.below(9) {
            0 | 1 => put(&mut bytes, at, &other.to_le_bytes()),
            2 => {
                let number = [0, 1, 8, self.layout.last_inode() + 1][self.rng.below(4)];
                put(&mut bytes, at, &number.to_le_bytes());
            }
            3 => {
                let length = [0, 8, 12, 13, 24, 1020, 4084, 65535][self.rng.below(8)];
                put(&mut bytes, at + 4, &u16::to_le_bytes(length));
            }
            4 => bytes[at + 6] = [0, 1, 4, 255][self.rng.below(4)],
            5 => bytes[at + 7] = [0, 1, 2, 7, 9][self.rng.below(5)],
            6 => bytes[at + 8] = [0, b'/', b'.', b'a'][self.rng.below(4)],
            // The same name twice, if it fits.
            7 => {
                let name = &name?.name;
                let room = usize::from(bytes[at + 6]);
                if name.len() <= room && at + 8 + name.len() <= end {
                    bytes[at + 6] = u8::try_from(name.len()).unwrap();
                    put(&mut bytes, at + 8, name);
                }
            }
            // The fields of an index root.
            _ => {
                let at = [0x1c, 0x1d, 0x1e, 0x20, 0x22, 0x24, 0x2c][self.rng.below(7)];
                bytes[at] = [0, 1, 2, 0xff][self.rng.below(4)];
            }
        }
        self.seal_directory(number, &mut bytes);
        self.edit(block, |block| block.copy_from_slice(&bytes));

        Some(vec![number, other])
    }

    /// One field of an index: in its root, or in a block between that and the
    /// leaves.
    fn index(&mut self, number: u32, blocks: &[usize]) {
        let is_node = |block: &usize| {
            let bytes = self.state.read(*block);
            le32(bytes, 0) == 0 && usize::from(le16(bytes, 4)) == bytes.len()
        };
        let Some((&root, others)) = blocks.split_first() else {
            return;
        };
        let mut nodes = vec![root];
        nodes.extend(others.iter().copied().filter(is_node));
        // The root is one of many.
        let index = self.rng.below(2 * nodes.len()) % nodes.len();
        let start = if index == 0 { 0x20 } else { 8 };
        let mut bytes = self.state.read(nodes[index]).to_vec();
        // The limit, the count, and the logical blocks of the first two children.
        let fields = [(0, 2, 5), (2, 2, 1), (4, 4, 1), (12, 4, 1)]
            .map(|(at, length, edge)| (start + at, length, edge));
        field(&mut bytes, &fields, self.rng);
        self.seal_directory(number, &mut bytes);
        self.edit(nodes[index], |block| block.copy_from_slice(&bytes));
    }

    fn seal_directory(&self, number: u32, bytes: &mut [u8]) {
        let record = self.layout.record(self.state, number);
        let seed = self.layout.inode_seed(number, &record);
        let end = bytes.len();
        if bytes[end - 5] == 0xde && le16(bytes, end - 8) == 12 {
            let sum = seed.block_prefix(&bytes[..end - 12]);
            put(bytes, end - 4, &sum.to_le_bytes());
            return;
        }
        // The counts of an index lie behind its header, or at the start of a node.
        let at = if le16(bytes, 4) == 12 { 0x20 } else { 8 };
        let tail = at + 8 * usize::from(le16(bytes, at));
        let used = at + 8 * usize::from(le16(bytes, at + 2));
        if tail + 8 <= end && used <= tail {
            let reserved = bytes[tail..tail + 8].try_into().unwrap();
            let sum = seed.directory_index(&bytes[..used], &reserved);
            put(bytes, tail + 4, &sum.to_le_bytes());
        }
    }

    fn attributes(&mut self) -> Option<Hurt> {
        let (number, block) = (0..12).find_map(|_| {
            let number = self.any_inode();
            let block = self.layout.claims(self.state, number).attributes?;
            (block < self.layout.blocks).then_some((number, block))
        })?;
        let mut bytes = self.state.read(block).to_vec();
        let (at, length) = [(0, 4), (4, 4), (8, 4), (32, 1), (34, 2), (40, 4)][self.rng.below(6)];
        let value = [0, 1, 2, u32::MAX][self.rng.below(4)].to_le_bytes();
        put(&mut bytes, at, &value[..length]);
        let sum = self.layout.seed.attribute_block(block as u64, &bytes)?;
        put(&mut bytes, 0x10, &sum.to_le_bytes());
        self.edit(block, |block| block.copy_from_slice(&bytes));

        Some(vec![number])
    }

    /// An entry for an inode that does not wait.
    fn orphans(&mut self) -> Option<Hurt> {
        let number = match self.rng.below(4) {
            0 => [1, 7, 8, self.layout.last_inode() + 1][self.rng.below(4)],
            1 => 1 + u32::try_from(self.rng.below(self.layout.last_inode() as usize)).unwrap(),
            _ => self.any_inode(),
        };
        if self.layout.orphan_file.is_some() {
            let block = self.layout.orphan_blocks[self.rng.below(self.layout.orphan_blocks.len())];
            let mut bytes = self.state.read(block).to_vec();
            let at = self.rng.below(8) * 4;
            put(&mut bytes, at, &number.to_le_bytes());
            let sum = self.layout.orphan_sum(self.state, (block, &bytes));
            let end = bytes.len();
            put(&mut bytes, end - 4, &sum.to_le_bytes());
            self.edit(block, |block| block.copy_from_slice(&bytes));
            return Some(vec![number]);
        }

        // At the start of the list, or behind one that waits.
        let waiting = self.layout.orphans(self.state);
        match waiting.iter().nth(self.rng.below(waiting.len() + 1)) {
            Some(&before) => {
                self.record(before, |record, _| put(record, 0x14, &number.to_le_bytes()));
            }
            None => self.superblock(|sb, _| put(sb, 0xe8, &number.to_le_bytes())),
        }

        Some(vec![number])
    }

    fn journal_header(&mut self) {
        let place = self.layout.journal[0];
        let mut bytes = self.state.disk.read(place).to_vec();
        let (at, value) = [
            (0x0c, 512),
            (0x10, 1000),
            (0x10, 1025),
            (0x14, 2),
            (0x18, 1),
            (0x1c, 0),
            (0x1c, 1),
            (0x1c, 2),
            (0x20, 5),
            (0x28, 0x32),
            (0x3c, u32::MAX),
        ][self.rng.below(11)];
        put(&mut bytes, at, &value.to_be_bytes());
        let sb = self.layout.superblock(self.state);
        if bytes[0xf4..0xf8] == WORD.to_be_bytes() {
            let mark = crc(
                crc(crc(u32::MAX, &bytes[..0xf8]), &sb[0x2c..0x36]),
                &sb[0x40..0x44],
            );
            put(&mut bytes, 0xf8, &mark.to_be_bytes());
        }
        let sum = crc_without(u32::MAX, &bytes[..1024], 0xfc);
        put(&mut bytes, 0xfc, &sum.to_be_bytes());
        self.state.disk.write(place, &bytes);
    }

    /// The tag of an image names another block.
    fn log(&mut self) -> Option<Hurt> {
        let count = self.state.logged.len();
        let logged = self
            .state
            .logged
            .values()
            .nth(self.rng.below(count.max(1)))?;
        let (tag, place) = (logged.tag, self.layout.journal[logged.descriptor]);
        // Only the low half has a place in this field.
        let target = self.wrong_block().to_le_bytes();
        let target = [target[3], target[2], target[1], target[0]];
        let mut bytes = self.state.disk.read(place).to_vec();
        put(&mut bytes, tag, &target);
        let header = self.state.disk.read(self.layout.journal[0]);
        let seed = crc(u32::MAX, &header[0x30..0x40]);
        let tail = bytes.len() - 4;
        let sum = crc_without(seed, &bytes, tail);
        put(&mut bytes, tail, &sum.to_be_bytes());
        self.state.disk.write(place, &bytes);

        Some(Hurt::new())
    }

    /// Some bits of metadata, or a whole block of it.
    fn raw(&mut self) {
        let block = self.wrong_block().min(self.layout.blocks - 1);
        if self.rng.below(3) == 0 {
            let other = self.rng.below(self.layout.blocks);
            let bytes = self.state.read(other).clone();
            self.edit(block, |block| block.copy_from_slice(&bytes));
            return;
        }
        let bits: Vec<_> = (0..1 + self.rng.below(4))
            .map(|_| (self.rng.below(self.layout.block), self.rng.below(8)))
            .collect();
        self.edit(block, |block| {
            for (at, bit) in bits {
                block[at] ^= 1 << bit;
            }
        });
    }
}

struct Bitmap {
    group: usize,
    /// The place of its address in the descriptor.
    field: usize,
    bits: usize,
}

/// Gives a field another value: the lowest, the highest, or one near the edge.
fn field(record: &mut [u8], fields: &[Field], rng: &mut Rng) {
    let (at, length, edge) = fields[rng.below(fields.len())];
    let mut old = [0; 8];
    old[..length].copy_from_slice(&record[at..at + length]);
    let old = u64::from_le_bytes(old);
    let value = match rng.below(6) {
        0 => 0,
        1 => u64::MAX,
        2 => edge,
        3 => old.wrapping_add(1),
        4 => old.wrapping_sub(1),
        _ => old ^ (1 << rng.below(length * 8)),
    };
    put(record, at, &value.to_le_bytes()[..length]);
}

fn extent_field(node: &mut [u8], block: usize, rng: &mut Rng) {
    let count = usize::from(le16(node, 2)).min((node.len() - 12) / 12);
    if count == 0 || rng.below(8) == 0 {
        let fields = [(0, 2, 0xf30a), (2, 2, 4), (4, 2, 4), (6, 2, 1)];
        field(node, &fields, rng);
        return;
    }
    let at = 12 + 12 * rng.below(count);
    let is_leaf = le16(node, 6) == 0;
    let [a, b, c, d, ..] = block.to_le_bytes();
    let block = [a, b, c, d];
    match rng.below(6) {
        0..3 => put(node, at + if is_leaf { 8 } else { 4 }, &block),
        3 => {
            let logical = le32(node, at);
            let logical = [
                0,
                logical.wrapping_add(1),
                logical.saturating_sub(1),
                logical.wrapping_add(5),
                u32::MAX,
            ][rng.below(5)];
            put(node, at, &logical.to_le_bytes());
        }
        // The length of an extent. Unwritten ones have the highest bit.
        4 if is_leaf => {
            let length = le16(node, at + 4);
            let length = [0, length.wrapping_add(1), length ^ 0x8000, 32768, 60][rng.below(5)];
            put(node, at + 4, &length.to_le_bytes());
        }
        _ => put(node, at + if is_leaf { 6 } else { 8 }, &[1, 0]),
    }
}

const _: () = assert!(RECORD == 256 && DESCRIPTOR == 64);
