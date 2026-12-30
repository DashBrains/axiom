//! Reads a whole volume and counts every block, link, and free bit. It is a
//! second parser, for volumes with the features that the writer accepts.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use super::bytes::{crc, le16, le32, split16};
use super::disk::{Image, span};
use super::history::{Key, visible};

pub(super) const RECORD: usize = 256;
const ROOT: u32 = 2;
const RESIZE: u32 = 7;
const JOURNAL: u32 = 8;
const LEAF_TAIL: [u8; 8] = [0, 0, 0, 0, 12, 0, 0, 0xde];

type Outcome<T> = Result<T, String>;

macro_rules! ensure {
    ($condition:expr, $($message:tt)*) => {
        if !$condition {
            return Err(format!($($message)*));
        }
    };
}

/// Where the fixed parts of a volume lie. The writer never changes them.
#[derive(Clone)]
pub(super) struct Layout {
    pub(super) block: usize,
    pub(super) first: usize,
    pub(super) blocks: usize,
    pub(super) per_group: usize,
    pub(super) inodes_per_group: u32,
    pub(super) groups: usize,
    pub(super) first_inode: u32,
    /// The extra size of a new inode.
    pub(super) new_extra: u16,
    pub(super) inode_tables: Vec<usize>,
    pub(super) seed: u32,
    pub(super) orphan_file: Option<u32>,
    pub(super) orphan_blocks: Vec<usize>,
    /// The physical place of each journal block.
    pub(super) journal: Vec<usize>,
    /// The logical place of each physical block that belongs to the journal.
    places: Vec<Option<usize>>,
}

impl Layout {
    pub(super) fn read(image: &Image) -> Self {
        let sb = image.bytes(1024, 1024);
        let block = 1024 << le32(&sb, 0x18);
        let first = le32(&sb, 0x14) as usize;
        let blocks = le32(&sb, 4) as usize;
        let per_group = le32(&sb, 0x20) as usize;
        let seed = if le32(&sb, 0x60) & 0x2000 != 0 {
            le32(&sb, 0x270)
        } else {
            crc(u32::MAX, &sb[0x68..0x78])
        };
        let mut layout = Self {
            block,
            first,
            blocks,
            per_group,
            inodes_per_group: le32(&sb, 0x28),
            groups: (blocks - first).div_ceil(per_group),
            first_inode: le32(&sb, 0x54),
            new_extra: le16(&sb, 0x15c).max(le16(&sb, 0x15e)).max(32),
            inode_tables: Vec::new(),
            seed,
            orphan_file: (le32(&sb, 0x5c) & 0x1000 != 0).then(|| le32(&sb, 0x280)),
            orphan_blocks: Vec::new(),
            journal: Vec::new(),
            places: vec![None; blocks],
        };
        layout.inode_tables = (0..layout.groups)
            .map(|group| le32(&layout.descriptor(image, group), 8) as usize)
            .collect();
        layout.journal = layout.blocks_of(image, JOURNAL);
        if let Some(number) = layout.orphan_file {
            layout.orphan_blocks = layout.blocks_of(image, number);
        }

        for (logical, &physical) in layout.journal.iter().enumerate() {
            layout.places[physical] = Some(logical);
        }

        layout
    }

    /// The blocks of an inode without holes, in logical order.
    pub(super) fn blocks_of(&self, image: &Image, number: u32) -> Vec<usize> {
        let record = self.record(image, number);
        let extents = self
            .extents(image, (number, &record))
            .unwrap_or_else(|error| panic!("inode {number}: {error}"));

        extents
            .runs
            .into_iter()
            .flat_map(|(_, physical, length, _)| physical..physical + length)
            .collect()
    }

    /// The blocks of an inode, those of its extent tree, and its attributes.
    pub(super) fn all_blocks_of(&self, image: &Image, number: u32) -> BTreeSet<usize> {
        let record = self.record(image, number);
        let mut blocks = BTreeSet::new();
        if le32(&record, 0x20) & 0x80000 != 0 {
            blocks.extend(self.blocks_of(image, number));
            blocks.extend(self.extents(image, (number, &record)).unwrap().nodes);
        }
        let attributes = le32(&record, 0x68) as usize;
        if attributes != 0 {
            blocks.insert(attributes);
        }

        blocks
    }

    /// The inodes that wait, from the entries on the disk.
    pub(super) fn orphans(&self, image: &Image) -> Vec<u32> {
        if self.orphan_file.is_some() {
            return self
                .orphan_blocks
                .iter()
                .flat_map(|block| {
                    let bytes = image.bytes(block * self.block, self.block);
                    let entries: Vec<_> = (0..self.block / 4 - 2)
                        .map(|place| le32(&bytes, place * 4))
                        .collect();
                    entries
                })
                .filter(|&inode| inode != 0)
                .collect();
        }

        let mut orphans = Vec::new();
        let mut next = le32(&image.bytes(1024, 1024), 0xe8);
        while next != 0 {
            assert!(!orphans.contains(&next), "inode {next} waits twice");
            orphans.push(next);
            next = le32(&self.record(image, next), 0x14);
        }

        orphans
    }

    /// The journal's block at this byte of the volume.
    pub(super) fn log_place(&self, offset: usize) -> Option<usize> {
        self.places[offset / self.block]
    }

    pub(super) fn descriptor_at(&self, group: usize) -> usize {
        (self.first + 1) * self.block + group * 64
    }

    pub(super) fn descriptor(&self, image: &Image, group: usize) -> Vec<u8> {
        let at = self.descriptor_at(group);

        image.bytes(at / 512 * 512, 512)[at % 512..][..64].to_vec()
    }

    pub(super) fn record_at(&self, number: u32) -> usize {
        let group = (number - 1) / self.inodes_per_group;
        let index = (number - 1) % self.inodes_per_group;

        self.inode_tables[group as usize] * self.block + index as usize * RECORD
    }

    pub(super) fn record(&self, image: &Image, number: u32) -> Vec<u8> {
        let at = self.record_at(number);

        image.bytes(at / 512 * 512, 512)[at % 512..][..RECORD].to_vec()
    }

    pub(super) fn inode_seed(&self, number: u32, record: &[u8]) -> u32 {
        crc(crc(self.seed, &number.to_le_bytes()), &record[0x64..0x68])
    }

    pub(super) fn log_block(&self, image: &Image, logical: usize) -> Vec<u8> {
        image.bytes(self.journal[logical] * self.block, self.block)
    }

    pub(super) fn last_inode(&self) -> u32 {
        u32::try_from(self.groups).unwrap() * self.inodes_per_group
    }

    pub(super) fn group_length(&self, group: usize) -> usize {
        (self.blocks - self.first - group * self.per_group).min(self.per_group)
    }

    fn table_blocks(&self) -> usize {
        self.inodes_per_group as usize * RECORD / self.block
    }

    /// True if the inode table of any group covers this byte.
    pub(super) fn in_inode_table(&self, offset: usize) -> Option<u32> {
        let block = offset / self.block;
        let group = self
            .inode_tables
            .iter()
            .position(|&table| (table..table + self.table_blocks()).contains(&block))?;
        let index = (offset - self.inode_tables[group] * self.block) / RECORD;

        Some(
            u32::try_from(group).unwrap() * self.inodes_per_group
                + u32::try_from(index).unwrap()
                + 1,
        )
    }

    fn extents(&self, image: &Image, inode: (u32, &[u8])) -> Outcome<Extents> {
        let (number, record) = inode;
        let mut reader = ExtentReader {
            image,
            block: self.block,
            seed: self.inode_seed(number, record),
            found: Extents::default(),
        };
        reader
            .node(ExtentNode {
                bytes: &record[0x28..0x64],
                depth: None,
                keys: 0..1 << 32,
            })
            .map_err(|error| format!("inode {number}: {error}"))?;

        Ok(reader.found)
    }
}

struct ExtentReader<'a> {
    image: &'a Image,
    block: usize,
    seed: u32,
    found: Extents,
}

impl ExtentReader<'_> {
    fn node(&mut self, node: ExtentNode<'_>) -> Outcome<()> {
        let bytes = node.bytes;
        ensure!(le16(bytes, 0) == 0xf30a, "extent magic");
        let count = usize::from(le16(bytes, 2));
        ensure!(count <= usize::from(le16(bytes, 4)), "extent count");
        let depth = le16(bytes, 6);
        ensure!(node.depth.is_none_or(|want| want == depth), "extent depth");
        self.found.untidy |= count == 0 && (node.depth.is_some() || depth > 0);
        let entries = &bytes[12..].as_chunks::<12>().0[..count];
        for (index, entry) in entries.iter().enumerate() {
            let logical = le32(entry, 0) as usize;
            self.found.untidy |= !node.keys.contains(&logical);
            // The key in the parent is the first one of its child.
            self.found.untidy |= node.depth.is_some() && index == 0 && logical != node.keys.start;
            if depth == 0 {
                let raw = le16(entry, 4);
                let unwritten = raw > 32768;
                let length = usize::from(if unwritten { raw - 32768 } else { raw });
                let physical = le32(entry, 8) as usize;
                let end = self.found.runs.last().map_or(0, |run| run.0 + run.2);
                ensure!(logical >= end, "extent order");
                self.found.untidy |= logical + length > node.keys.end;
                self.found.runs.push((logical, physical, length, unwritten));
                continue;
            }
            let child = le32(entry, 4) as usize;
            self.found.nodes.push(child);
            let block = self.image.bytes(child * self.block, self.block);
            let tail = 12 + 12 * usize::from(le16(&block, 4));
            ensure!(
                self.image.crc(self.seed, span(child * self.block, tail)) == le32(&block, tail),
                "extent block checksum"
            );
            let next = entries.get(index + 1);
            self.node(ExtentNode {
                bytes: &block,
                depth: Some(depth - 1),
                keys: logical..next.map_or(node.keys.end, |next| le32(next, 0) as usize),
            })?;
        }

        Ok(())
    }
}

struct ExtentNode<'a> {
    bytes: &'a [u8],
    depth: Option<u16>,
    /// The logical blocks that its entries may cover.
    keys: Range<usize>,
}

/// Logical start, physical start, length, and whether it is unwritten.
type Run = (usize, usize, usize, bool);

#[derive(Default)]
struct Extents {
    runs: Vec<Run>,
    nodes: Vec<usize>,
    /// A node is empty, or an entry lies outside the keys of its parents.
    untidy: bool,
}

/// One time as it lies on the disk: seconds and nanoseconds.
pub(super) type Time = (i64, u32);

/// What the tests compare for each inode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Node {
    pub(super) mode: u16,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) accessed: Time,
    pub(super) changed: Time,
    pub(super) modified: Time,
    pub(super) links: u16,
    pub(super) size: u64,
    pub(super) flags: u32,
    /// Each logical block that is not a hole, with the checksum of its bytes, or
    /// `None` if it is unwritten. The names of a directory are in the tree.
    pub(super) content: Vec<(usize, Option<u32>)>,
    /// The attribute block without its count of users.
    attributes: u32,
    /// All other bytes of the record. The walk checks the root of an extent tree
    /// and the number of blocks.
    rest: u32,
}

impl Node {
    /// The record of an inode, with its blocks and the checksum of its attributes.
    pub(super) fn new(
        record: &[u8],
        (content, attributes): (Vec<(usize, Option<u32>)>, u32),
    ) -> Self {
        let mode = le16(record, 0);
        let mut rest = record.to_vec();
        for field in [0..0x14, 0x18..0x24, 0x6c..0x70, 0x78..0x7e, 0x82..0x90] {
            rest[field].fill(0);
        }
        if le32(record, 0x20) & 0x80000 != 0 && [4, 8, 10].contains(&(mode >> 12)) {
            rest[0x28..0x64].fill(0);
        }

        Self {
            mode,
            uid: split16(record, 0x02, 0x78),
            gid: split16(record, 0x18, 0x7a),
            accessed: time(record, 0x08, 0x8c),
            changed: time(record, 0x0c, 0x84),
            modified: time(record, 0x10, 0x88),
            links: le16(record, 0x1a),
            size: u64::from(le32(record, 4)) | u64::from(le32(record, 0x6c)) << 32,
            flags: le32(record, 0x20),
            content,
            attributes,
            rest: crc(0, &rest),
        }
    }

    /// True if both are the same but for the bytes of their blocks.
    pub(super) fn same_metadata(&self, other: &Self) -> bool {
        let fields = |node: &Self| {
            (
                (node.mode, node.uid, node.gid, node.links, node.size),
                [node.accessed, node.changed, node.modified],
                [node.flags, node.attributes, node.rest],
            )
        };

        fields(self) == fields(other)
    }
}

/// The names and files of a volume.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Tree {
    pub(super) nodes: BTreeMap<u32, Rc<Node>>,
    pub(super) names: BTreeMap<(u32, Vec<u8>), u32>,
}

/// A checked volume.
pub(super) struct Walked {
    pub(super) tree: Tree,
    /// The owner of each block, or `None`.
    pub(super) owners: Vec<Option<u32>>,
    /// Blocks that an operation can change in place, apart from inode tables,
    /// descriptors, and the superblock.
    pub(super) metadata: BTreeSet<usize>,
    /// The place of each written block of a file.
    pub(super) places: BTreeMap<Key, usize>,
    /// The number of directories in each group.
    pub(super) directories: Vec<u32>,
    /// The recovery flag is set.
    pub(super) in_use: bool,
}

/// What a volume may still have to do.
#[derive(Clone, Copy, Eq, PartialEq)]
enum State {
    /// Files wait to be removed or shortened.
    Waiting,
    Finished,
}

/// Owns the blocks that belong to no inode.
const FIXED: u32 = 0;

pub(super) fn walk(image: &Image) -> Outcome<Walked> {
    walk_with(image, State::Finished)
}

/// Finds every owner that a name leads to, but does not look at bitmaps, counts,
/// and orphans.
pub(super) fn walk_owners(image: &Image) -> Outcome<Walked> {
    walk_with(image, State::Waiting)
}

fn walk_with(image: &Image, state: State) -> Outcome<Walked> {
    let layout = Layout::read(image);
    let mut walk = Walk {
        image,
        owners: vec![None; layout.blocks],
        layout: &layout,
        finished: state == State::Finished,
        tree: Tree::default(),
        directories: BTreeSet::new(),
        links: BTreeMap::new(),
        metadata: BTreeSet::new(),
        places: BTreeMap::new(),
        attributes: BTreeMap::new(),
    };
    let in_use = walk.superblock()?;
    walk.fixed_blocks()?;
    walk.reserved_inodes()?;
    walk.files()?;
    if walk.finished {
        walk.shared_attributes()?;
        walk.groups()?;
    }
    let directories = (0..layout.groups).map(|group| walk.directories_in(group));

    Ok(Walked {
        directories: directories.collect(),
        tree: walk.tree,
        owners: walk.owners,
        metadata: walk.metadata,
        places: walk.places,
        in_use,
    })
}

struct Walk<'a> {
    image: &'a Image,
    layout: &'a Layout,
    /// Free counts must be right, and no file may wait.
    finished: bool,
    owners: Vec<Option<u32>>,
    tree: Tree,
    directories: BTreeSet<u32>,
    /// The names that lead to each inode.
    links: BTreeMap<u32, u16>,
    metadata: BTreeSet<usize>,
    places: BTreeMap<Key, usize>,
    /// The number of inodes that use each attribute block.
    attributes: BTreeMap<usize, u32>,
}

/// What an inode holds.
struct Content {
    record: Vec<u8>,
    runs: Vec<Run>,
    blocks: Vec<(usize, Option<u32>)>,
    attributes: u32,
}

impl Walk<'_> {
    fn superblock(&self) -> Outcome<bool> {
        let sb = self.image.bytes(1024, 1024);
        ensure!(
            crc(u32::MAX, &sb[..0x3fc]) == le32(&sb, 0x3fc),
            "superblock checksum"
        );
        ensure!(le16(&sb, 0x3a) == 1, "superblock state");
        ensure!(le32(&sb, 0xe8) == 0 || !self.finished, "orphan list");
        let in_use = le32(&sb, 0x60) & 4 != 0;
        let present = le32(&sb, 0x64) & 0x10000 != 0;
        ensure!(
            present == (in_use && self.layout.orphan_file.is_some()),
            "the recovery flag and orphan_present differ"
        );

        Ok(in_use)
    }

    fn claim(&mut self, block: usize, owner: u32) -> Outcome<()> {
        let place = self
            .owners
            .get_mut(block)
            .ok_or_else(|| format!("inode {owner} has block {block}"))?;
        ensure!(
            place.is_none(),
            "block {block} belongs to {place:?} and {owner}"
        );
        *place = Some(owner);

        Ok(())
    }

    fn fixed_blocks(&mut self) -> Outcome<()> {
        let layout = self.layout;
        let reserved = usize::from(le16(&self.image.bytes(1024, 1024), 0xce));
        let descriptors = (layout.groups * 64).div_ceil(layout.block);
        for block in 0..layout.first {
            self.claim(block, FIXED)?;
        }
        for group in 0..layout.groups {
            let start = layout.first + group * layout.per_group;
            if group <= 1 || [3, 5, 7].iter().any(|&base| power(group, base)) {
                for block in start..=start + descriptors + reserved {
                    self.claim(block, FIXED)?;
                }
            }
            let raw = layout.descriptor(self.image, group);
            for at in [0, 4] {
                let bitmap = le32(&raw, at) as usize;
                self.claim(bitmap, FIXED)?;
                self.metadata.insert(bitmap);
            }
            let table = le32(&raw, 8) as usize;
            for block in table..table + layout.table_blocks() {
                self.claim(block, FIXED)?;
            }
        }

        Ok(())
    }

    fn reserved_inodes(&mut self) -> Outcome<()> {
        let resize = self.layout.record(self.image, RESIZE);
        let double = le32(&resize, 0x28 + 13 * 4);
        if double != 0 {
            self.claim(double as usize, RESIZE)?;
        }
        self.content(JOURNAL)?;
        let Some(number) = self.layout.orphan_file else {
            return Ok(());
        };

        let content = self.content(number)?;
        let seed = self.layout.inode_seed(number, &content.record);
        for (_, physical, length, _) in content.runs {
            for block in physical..physical + length {
                self.metadata.insert(block);
                let bytes = self
                    .image
                    .bytes(block * self.layout.block, self.layout.block);
                let (entries, tail) = bytes.split_at(bytes.len() - 8);
                let all = span(block * self.layout.block, entries.len());
                let start = crc(seed, &(block as u64).to_le_bytes());
                ensure!(
                    le32(tail, 0) == 0x0b10_ca04 && le32(tail, 4) == self.image.crc(start, all),
                    "orphan block {block}"
                );
                let empty = entries.iter().all(|&byte| byte == 0);
                ensure!(empty || !self.finished, "orphan entry");
            }
        }

        Ok(())
    }

    /// Checks the record, and claims every block of the inode.
    fn content(&mut self, number: u32) -> Outcome<Content> {
        let layout = self.layout;
        let record = layout.record(self.image, number);
        let seed = layout.inode_seed(number, &record);
        let mut plain = record.clone();
        plain[0x7c..0x7e].fill(0);
        plain[0x82..0x84].fill(0);
        ensure!(
            crc(seed, &plain) == split16(&record, 0x7c, 0x82),
            "inode {number} checksum"
        );
        let extra = usize::from(le16(&record, 0x80));
        ensure!(
            extra.is_multiple_of(4) && 128 + extra <= RECORD,
            "inode {number} has {extra} extra bytes"
        );

        let kind = le16(&record, 0) >> 12;
        let flags = le32(&record, 0x20);
        let mut blocks = 0;
        let size = u64::from(le32(&record, 4)) | u64::from(le32(&record, 0x6c)) << 32;
        let size = usize::try_from(size).unwrap();
        let mut content = Vec::new();
        let mut runs = Vec::new();
        if flags & 0x80000 != 0 {
            let extents = layout.extents(self.image, (number, &record))?;
            ensure!(!extents.untidy, "inode {number} has a wrong extent tree");
            for node in &extents.nodes {
                self.claim(*node, number)?;
                self.metadata.insert(*node);
                blocks += 1;
            }
            for &(logical, physical, length, unwritten) in &extents.runs {
                for block in physical..physical + length {
                    self.claim(block, number)?;
                    if kind == 4 {
                        self.metadata.insert(block);
                    }
                    blocks += 1;
                    let place = logical + block - physical;
                    // Other tools refuse a written block behind the end. If the
                    // tree has no node, they accept one that starts exactly
                    // there. The model knows of each.
                    let start = place * layout.block;
                    let accepted = start < size || start == size && extents.nodes.is_empty();
                    ensure!(
                        unwritten || accepted || !self.finished,
                        "inode {number} has block {place} behind its end"
                    );
                    let shown = visible(start, size, layout.block);
                    let sum = (!unwritten).then(|| match number {
                        JOURNAL => 0,
                        _ => self.image.crc(0, span(block * layout.block, shown)),
                    });
                    if kind == 10 {
                        let bytes = self.image.bytes(block * layout.block, layout.block);
                        ensure!(
                            bytes[shown..].iter().all(|&byte| byte == 0),
                            "bytes behind the target of link {number}"
                        );
                    }
                    if kind == 8 && !unwritten {
                        self.places.insert((number, place), block);
                    }
                    content.push((place, sum));
                }
            }
            runs = extents.runs;
        } else {
            ensure!(kind != 4 && kind != 8, "inode {number} has a block map");
        }
        let block = le32(&record, 0x68) as usize;
        let mut attributes = 0;
        if block != 0 {
            let users = self.attributes.entry(block).or_default();
            *users += 1;
            if *users == 1 {
                self.claim(block, number)?;
                self.metadata.insert(block);
            }
            blocks += 1;
            let mut bytes = self.image.bytes(block * layout.block, layout.block);
            let start = crc(layout.seed, &(block as u64).to_le_bytes());
            let start = crc(crc(start, &bytes[..0x10]), &[0; 4]);
            ensure!(
                crc(start, &bytes[0x14..]) == le32(&bytes, 0x10),
                "attribute block of {number}"
            );
            bytes[4..8].fill(0);
            bytes[0x10..0x14].fill(0);
            attributes = crc(0, &bytes);
        }
        let sectors = le32(&record, 0x1c) as usize;
        // The flag of an inode that counts whole blocks.
        let unit = if flags & 0x40000 == 0 {
            layout.block / 512
        } else {
            1
        };
        ensure!(
            sectors == blocks * unit,
            "inode {number} counts {sectors} sectors for {blocks} blocks"
        );

        Ok(Content {
            record,
            runs,
            blocks: content,
            attributes,
        })
    }

    fn shared_attributes(&self) -> Outcome<()> {
        for (&block, &users) in &self.attributes {
            let stored = le32(&self.image.bytes(block * self.layout.block, 512), 4);
            ensure!(
                stored == users,
                "attribute block {block} has {users} users and counts {stored}"
            );
        }

        Ok(())
    }

    fn files(&mut self) -> Outcome<()> {
        let features = le32(&self.image.bytes(1024, 1024), 0x64);
        let mut waiting = vec![(ROOT, ROOT)];
        while let Some((number, parent)) = waiting.pop() {
            let mut content = self.content(number)?;
            let record = content.record;
            let mode = le16(&record, 0);
            if mode >> 12 == 4 {
                self.directories.insert(number);
                let directory = Directory {
                    number,
                    parent,
                    record: &record,
                    runs: &content.runs,
                };
                waiting.extend(
                    self.entries(directory)?
                        .into_iter()
                        .map(|child| (child, number)),
                );
                for (_, sum) in &mut content.blocks {
                    *sum = Some(0);
                }
            }
            let node = Node::new(&record, (content.blocks, content.attributes));
            self.tree.nodes.insert(number, Rc::new(node));
        }
        for (number, node) in &self.tree.nodes {
            let names = self.links.get(number).copied().unwrap_or(0);
            let uncounted = features & 0x20 != 0 && node.mode >> 12 == 4 && node.links == 1;
            ensure!(
                names == node.links || uncounted,
                "inode {number} has {names} names and {} links",
                node.links
            );
        }

        Ok(())
    }

    /// Reads all entries and returns the inodes that were not seen before.
    fn entries(&mut self, directory: Directory<'_>) -> Outcome<Vec<u32>> {
        let layout = self.layout;
        let Directory {
            number,
            parent,
            record,
            runs,
        } = directory;
        let seed = layout.inode_seed(number, record);
        let indexed = le32(record, 0x20) & 0x1000 != 0;
        let blocks = le32(record, 4) as usize / layout.block;
        let mut index = Index::default();
        let mut found = Vec::new();
        let mut dots = 0;
        for &(first, physical, length, unwritten) in runs {
            for logical in (first..first + length).filter(|&logical| logical < blocks) {
                ensure!(!unwritten, "directory {number} has unwritten blocks");
                let physical = physical + logical - first;
                let bytes = self.image.bytes(physical * layout.block, layout.block);
                let root = indexed && logical == 0;
                let interior = indexed && !root && le32(&bytes, 0) == 0 && {
                    usize::from(le16(&bytes, 4)) == layout.block
                };
                let end = if root || interior {
                    index
                        .node((&bytes, seed), logical)
                        .map_err(|error| format!("directory {number}: {error}"))?;
                    if interior { 0 } else { 24 }
                } else {
                    let end = layout.block - 12;
                    ensure!(bytes[end..end + 8] == LEAF_TAIL, "directory {number} tail");
                    let all = span(physical * layout.block, end);
                    ensure!(
                        self.image.crc(seed, all) == le32(&bytes, end + 8),
                        "directory {number} checksum"
                    );
                    index.leaves.insert(logical);
                    end
                };
                let mut at = 0;
                while at < end {
                    let child = le32(&bytes, at);
                    let length = usize::from(le16(&bytes, at + 4));
                    let name = &bytes[at + 8..at + 8 + usize::from(bytes[at + 6])];
                    let whole = length >= 8 + name.len() && length.is_multiple_of(4);
                    ensure!(whole, "directory {number} entry");
                    at += length;
                    if child == 0 {
                        continue;
                    }
                    *self.links.entry(child).or_default() += 1;
                    if name == b"." || name == b".." {
                        dots += 1;
                        let want = if name == b"." { number } else { parent };
                        ensure!(child == want, "directory {number} dots");
                        continue;
                    }
                    let kind = le16(&layout.record(self.image, child), 0) >> 12;
                    let hint = [0, 5, 3, 0, 2, 0, 4, 0, 1, 0, 7, 0, 6][usize::from(kind)];
                    ensure!(bytes[at - length + 7] == hint, "type of inode {child}");
                    if self.links[&child] == 1 {
                        found.push(child);
                    }
                    let name = name.to_vec();
                    let twice = self.tree.names.insert((number, name), child);
                    ensure!(twice.is_none(), "directory {number} has a name twice");
                }
                ensure!(
                    at == end || end < layout.block - 12,
                    "directory {number} end"
                );
            }
        }
        ensure!(dots == 2, "directory {number} has {dots} dots");
        if indexed {
            index
                .leads_to_each_leaf()
                .map_err(|error| format!("directory {number}: {error}"))?;
        }

        Ok(found)
    }

    fn groups(&self) -> Outcome<()> {
        let layout = self.layout;
        let mut totals = [0, 0];
        for group in 0..layout.groups {
            let raw = layout.descriptor(self.image, group);
            let start = crc(layout.seed, &u32::try_from(group).unwrap().to_le_bytes());
            let start = crc(crc(start, &raw[..0x1e]), &[0; 2]);
            let sum = crc(start, &raw[0x20..]).to_le_bytes();
            ensure!(sum[..2] == raw[0x1e..0x20], "descriptor {group} checksum");
            totals[0] += self.group_blocks(group, &raw)?;
            totals[1] += self.group_inodes(group, &raw)?;
        }

        let sb = self.image.bytes(1024, 1024);
        ensure!(le32(&sb, 0x158) == 0, "high half of the free blocks");
        let stored = [le32(&sb, 0x0c), le32(&sb, 0x10)];
        ensure!(stored == totals, "totals {stored:?}, counted {totals:?}");

        Ok(())
    }

    fn group_blocks(&self, group: usize, raw: &[u8]) -> Outcome<u32> {
        let layout = self.layout;
        let first = layout.first + group * layout.per_group;
        let length = layout.group_length(group);
        let bitmap = self
            .image
            .bytes(le32(raw, 0) as usize * layout.block, layout.block);
        let uninitialized = le16(raw, 0x12) & 2 != 0;
        let mut free = 0;
        for (index, owner) in self.owners[first..first + length].iter().enumerate() {
            free += u32::from(owner.is_none());
            ensure!(
                !uninitialized || matches!(owner, None | Some(FIXED)),
                "a file has block {} in a group without a bitmap",
                first + index
            );
            let bit = bitmap[index / 8] & (1 << (index % 8)) != 0;
            ensure!(
                uninitialized || bit == owner.is_some(),
                "block {} is marked as {bit}",
                first + index
            );
        }
        // No block belongs to the bits behind the group. They are set.
        let (last, behind) = (length.div_ceil(8), length % 8);
        let padded = behind == 0 || bitmap[last - 1] >> behind == 0xff >> behind;
        let set = padded && bitmap[last..].iter().all(|&byte| byte == 0xff);
        ensure!(uninitialized || set, "the end of block bitmap {group}");
        if !uninitialized {
            ensure!(
                crc(layout.seed, &bitmap[..layout.per_group / 8]) == split16(raw, 0x18, 0x38),
                "block bitmap {group} checksum"
            );
        }
        let stored = split16(raw, 0x0c, 0x2c);
        ensure!(
            stored == free,
            "group {group}: {stored} free, counted {free}"
        );

        Ok(free)
    }

    fn group_inodes(&self, group: usize, raw: &[u8]) -> Outcome<u32> {
        let layout = self.layout;
        let count = layout.inodes_per_group;
        let first = u32::try_from(group).unwrap() * count + 1;
        let bitmap = self
            .image
            .bytes(le32(raw, 4) as usize * layout.block, layout.block);
        let uninitialized = le16(raw, 0x12) & 1 != 0;
        let unused = split16(raw, 0x1c, 0x32);
        let mut free = 0;
        for index in 0..count {
            let number = first + index;
            let used = number < layout.first_inode
                || self.tree.nodes.contains_key(&number)
                || layout.orphan_file == Some(number);
            free += u32::from(!used);
            let bit = bitmap[index as usize / 8] & (1 << (index % 8)) != 0;
            ensure!(
                uninitialized || bit == used,
                "inode {number} is marked as {bit}"
            );
            ensure!(
                !uninitialized || !used || number < layout.first_inode,
                "inode {number} is in a group without a bitmap"
            );
            ensure!(!used || index < count - unused, "inode {number} is unused");
        }
        if !uninitialized {
            ensure!(
                crc(layout.seed, &bitmap[..count as usize / 8]) == split16(raw, 0x1a, 0x3a),
                "inode bitmap {group} checksum"
            );
            ensure!(
                bitmap[count as usize / 8..]
                    .iter()
                    .all(|&byte| byte == 0xff),
                "the end of inode bitmap {group}"
            );
        }
        let stored = split16(raw, 0x0e, 0x2e);
        ensure!(stored == free, "group {group}: {stored} free inodes");
        ensure!(
            split16(raw, 0x10, 0x30) == self.directories_in(group),
            "group {group}: directories"
        );

        Ok(free)
    }

    fn directories_in(&self, group: usize) -> u32 {
        let count = self.layout.inodes_per_group;
        let first = u32::try_from(group).unwrap() * count + 1;
        let directories = self.directories.range(first..first + count).count();

        u32::try_from(directories).unwrap()
    }
}

struct Directory<'a> {
    number: u32,
    parent: u32,
    record: &'a [u8],
    runs: &'a [Run],
}

/// What the hash index of a directory has.
#[derive(Default)]
struct Index {
    levels: u8,
    /// The children of each block of the index.
    children: BTreeMap<usize, Vec<usize>>,
    leaves: BTreeSet<usize>,
}

impl Index {
    fn node(&mut self, (bytes, seed): (&[u8], u32), logical: usize) -> Outcome<()> {
        let start = if logical == 0 { 32 } else { 8 };
        if logical == 0 {
            ensure!(le16(bytes, 16) as usize == bytes.len() - 12, "root record");
            ensure!(bytes[24..28] == [0; 4] && bytes[29] == 8, "index root");
            self.levels = bytes[30];
        }
        let limit = usize::from(le16(bytes, start));
        let count = usize::from(le16(bytes, start + 2));
        ensure!(
            limit == (bytes.len() - start - 8) / 8,
            "index limit {limit}"
        );
        ensure!((1..=limit).contains(&count), "index count {count}");
        let sum = crc(seed, &bytes[..start + 8 * count]);
        let tail = start + 8 * limit;
        let sum = crc(crc(sum, &bytes[tail..tail + 4]), &[0; 4]);
        ensure!(sum == le32(bytes, tail + 4), "index checksum of {logical}");

        let entries = (0..count).map(|entry| start + 8 * entry);
        let hashes: Vec<_> = entries.clone().skip(1).map(|at| le32(bytes, at)).collect();
        ensure!(hashes.is_sorted(), "index order in {logical}");
        let children = entries.map(|at| le32(bytes, at + 4) as usize).collect();
        self.children.insert(logical, children);

        Ok(())
    }

    fn leads_to_each_leaf(&self) -> Outcome<()> {
        let mut level = vec![0];
        let mut nodes = 0;
        for _ in 0..=self.levels {
            nodes += level.len();
            let below: Option<Vec<_>> = level.iter().map(|at| self.children.get(at)).collect();
            level = below
                .ok_or("index depth")?
                .into_iter()
                .flatten()
                .copied()
                .collect();
        }
        ensure!(nodes == self.children.len(), "a lost block of the index");
        let count = level.len();
        let reached: BTreeSet<_> = level.into_iter().collect();
        ensure!(
            count == reached.len() && reached == self.leaves,
            "the index does not lead to each leaf once"
        );

        Ok(())
    }
}

pub(super) fn time(record: &[u8], low: usize, extra: usize) -> Time {
    let seconds = i64::from(i32::from_le_bytes(record[low..low + 4].try_into().unwrap()));
    let extra = le32(record, extra);

    (seconds + (i64::from(extra & 3) << 32), extra >> 2)
}

fn power(mut number: usize, base: usize) -> bool {
    while number > 1 && number.is_multiple_of(base) {
        number /= base;
    }

    number == 1
}

#[test]
fn the_walk_accepts_the_volumes_that_e2fsck_accepts() {
    use super::files::{INDEX, NOBLE, RESOLUTE, VOLUMES, unpack};

    let clean = [NOBLE, RESOLUTE, INDEX];
    for packed in clean.into_iter().chain(VOLUMES.map(|(_, packed)| packed)) {
        let image = Image::new(unpack(packed));
        let walked = walk(&image).unwrap();
        assert!(!walked.in_use && walked.tree.nodes.len() > 2);
    }
}

#[test]
fn the_walk_finds_one_changed_bit_in_every_kind_of_block() {
    use super::files::{VOLUMES, unpack};

    let image = Image::new(unpack(VOLUMES[1].1));
    let layout = Layout::read(&image);
    let raw = layout.descriptor(&image, 0);
    let orphan = layout.record_at(layout.orphan_file.unwrap());
    let orphan_block = le32(&image.bytes(orphan / 512 * 512, 512), orphan % 512 + 0x3c) as usize;
    let root = layout.record_at(ROOT);
    let root_block = le32(&image.bytes(root / 512 * 512, 512), root % 512 + 0x3c) as usize;
    for (name, offset) in [
        ("superblock", 1024 + 0x78),
        ("descriptor", layout.descriptor_at(3) + 0x0c),
        ("block bitmap", le32(&raw, 0) as usize * layout.block + 20),
        ("inode bitmap", le32(&raw, 4) as usize * layout.block + 3),
        ("inode", root + 2),
        ("orphan block", orphan_block * layout.block + 9),
        ("directory", root_block * layout.block + 40),
    ] {
        let mut damaged = image.clone();
        damaged.edit(span(offset, 1), |byte| byte[0] ^= 1);
        assert!(walk(&damaged).is_err(), "{name}");
    }
}
