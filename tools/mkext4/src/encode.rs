//! Inodes, extents, directory entries, and attributes.
//! Format sources: "Index Nodes", "The Contents of inode.i_block", "Directory
//! Entries", "Extended Attributes", and "Checksums", Linux ext4 documentation,
//! read 2026-12-29.
//!
//! Those pages give no rule for the hash of an attribute entry. It was found
//! from the hashes that e2fsprogs 1.47.0 stores for chosen names and values.
//! `fixtures/attribute-hash.md` has the commands, the observations, and the
//! values that check the rule.

use std::fmt::Write as _;

use crc::{Algorithm, CRC_32_ISCSI, Crc};

use crate::BlockSize;
use crate::image::{Builder, TIME};

const CRC32C: Crc<u32> = Crc::<u32>::new(&Algorithm {
    xorout: 0,
    ..CRC_32_ISCSI
});

pub(crate) fn crc32c<const N: usize>(initial: u32, pieces: [&[u8]; N]) -> u32 {
    let mut digest = CRC32C.digest_with_initial(initial.reverse_bits());
    for piece in pieces {
        digest.update(piece);
    }

    digest.finalize()
}

pub(crate) fn u16_at(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

pub(crate) fn u32_at(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[derive(Clone, Copy)]
pub(crate) struct Extent {
    pub(crate) logical: u32,
    pub(crate) physical: u32,
    pub(crate) len: u16,
    pub(crate) unwritten: bool,
}

impl Extent {
    pub(crate) fn data(logical: u32, physical: u32, len: u16) -> Self {
        Self {
            logical,
            physical,
            len,
            unwritten: false,
        }
    }

    fn encode(self, bytes: &mut [u8]) {
        u32_at(bytes, 0, self.logical);
        u16_at(bytes, 4, self.len + if self.unwritten { 32768 } else { 0 });
        u32_at(bytes, 8, self.physical);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Time {
    pub(crate) low: u32,
    pub(crate) extra: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct NodeContext {
    pub(crate) size: BlockSize,
    pub(crate) seed: u32,
}

pub(crate) enum Kind {
    Directory,
    Regular,
    Symlink,
    Character { major: u32, minor: u32 },
    Block { major: u32, minor: u32 },
    Fifo,
    Socket,
}

impl Kind {
    fn mode(&self) -> u16 {
        match self {
            Self::Directory => 0o40000,
            Self::Regular => 0o100000,
            Self::Symlink => 0o120000,
            Self::Character { .. } => 0o20000,
            Self::Block { .. } => 0o60000,
            Self::Fifo => 0o10000,
            Self::Socket => 0o140000,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::Regular => "regular",
            Self::Symlink => "symlink",
            Self::Character { .. } => "character",
            Self::Block { .. } => "block",
            Self::Fifo => "FIFO",
            Self::Socket => "socket",
        }
    }
}

pub(crate) struct Node {
    pub(crate) number: u32,
    pub(crate) kind: Kind,
    pub(crate) mode: u16,
    pub(crate) size: u64,
    pub(crate) links: u16,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) generation: u32,
    pub(crate) times: [Time; 4],
    pub(crate) inline: Vec<Attribute>,
    pub(crate) external: Vec<Attribute>,
    pub(crate) attribute_block: u32,
    pub(crate) extents: Vec<Extent>,
    pub(crate) fast_link: Option<Vec<u8>>,
    extent_root: [u8; 60],
    tree_blocks: u32,
}

impl Node {
    pub(crate) fn new(number: u32, kind: Kind, mode: u16) -> Self {
        Self {
            number,
            kind,
            mode,
            links: 1,
            size: 0,
            uid: 0,
            gid: 0,
            generation: 0,
            times: [Time {
                low: TIME,
                extra: 0,
            }; 4],
            inline: Vec::new(),
            external: Vec::new(),
            attribute_block: 0,
            extents: Vec::new(),
            fast_link: None,
            extent_root: [0; 60],
            tree_blocks: 0,
        }
    }

    pub(crate) fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Directory)
    }

    fn uses_extents(&self) -> bool {
        matches!(self.kind, Kind::Directory | Kind::Regular | Kind::Symlink)
            && self.fast_link.is_none()
    }

    pub(crate) fn seed(&self, seed: u32) -> u32 {
        crc32c(
            seed,
            [&self.number.to_le_bytes(), &self.generation.to_le_bytes()],
        )
    }

    pub(crate) fn store(&mut self, builder: &mut Builder) {
        if !self.external.is_empty() {
            self.external.sort_by(|a, b| a.key().cmp(&b.key()));
            self.attribute_block = builder.allocate(1);
            let seed = builder.seed;
            let block = builder.block_mut(self.attribute_block);
            u32_at(block, 0, 0xea02_0000);
            u32_at(block, 4, 1);
            u32_at(block, 8, 1);
            // The external attribute blocks created by debugfs leave the
            // block hash zero, including blocks with several entries.
            attribute_entries(block, &self.external, AttrStorage::Block);
            let checksum = crc32c(
                seed,
                [&u64::from(self.attribute_block).to_le_bytes(), block],
            );
            u32_at(block, 0x10, checksum);
        }
        if self.uses_extents() {
            self.write_tree(builder);
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the fixed image recipes bound extent counts and tree depth"
    )]
    fn write_tree(&mut self, builder: &mut Builder) {
        let seed = self.seed(builder.seed);
        if self.extents.len() <= 4 {
            let count = u16::try_from(self.extents.len()).expect("at most four extents");
            extent_header(
                &mut self.extent_root,
                ExtentHeader {
                    count,
                    maximum: 4,
                    depth: 0,
                },
            );
            for (entry, extent) in self.extent_root[12..].chunks_mut(12).zip(&self.extents) {
                extent.encode(entry);
            }
            return;
        }

        let capacity = (builder.size.bytes() - 16) / 12;
        let mut level = Vec::new();
        for group in self.extents.chunks(usize::from(capacity)) {
            let physical = builder.allocate(1);
            let bytes = builder.block_mut(physical);
            extent_header(
                bytes,
                ExtentHeader {
                    count: u16::try_from(group.len()).expect("extent block capacity fits"),
                    maximum: capacity,
                    depth: 0,
                },
            );
            for (entry, extent) in bytes[12..].chunks_mut(12).zip(group) {
                extent.encode(entry);
            }
            write_extent_sum(bytes, capacity, seed);
            level.push((group[0].logical, physical));
            self.tree_blocks += 1;
        }

        let mut depth = 1;
        while level.len() > 4 {
            let mut parents = Vec::new();
            for group in level.chunks(usize::from(capacity)) {
                let physical = builder.allocate(1);
                let bytes = builder.block_mut(physical);
                write_index(
                    bytes,
                    group,
                    ExtentHeader {
                        count: u16::try_from(group.len()).expect("extent index capacity fits"),
                        maximum: capacity,
                        depth,
                    },
                );
                write_extent_sum(bytes, capacity, seed);
                parents.push((group[0].0, physical));
                self.tree_blocks += 1;
            }
            level = parents;
            depth += 1;
        }
        write_index(
            &mut self.extent_root,
            &level,
            ExtentHeader {
                count: u16::try_from(level.len()).expect("extent root count fits"),
                maximum: 4,
                depth,
            },
        );
    }

    pub(crate) fn encode(&self, ctx: NodeContext) -> [u8; 256] {
        let mut bytes = [0; 256];
        u16_at(&mut bytes, 0, self.mode | self.kind.mode());
        bytes[2..4].copy_from_slice(&self.uid.to_le_bytes()[..2]);
        bytes[0x78..0x7a].copy_from_slice(&self.uid.to_le_bytes()[2..]);
        bytes[0x18..0x1a].copy_from_slice(&self.gid.to_le_bytes()[..2]);
        bytes[0x7a..0x7c].copy_from_slice(&self.gid.to_le_bytes()[2..]);
        let size = self.size.to_le_bytes();
        bytes[0x04..0x08].copy_from_slice(&size[..4]);
        bytes[0x6c..0x70].copy_from_slice(&size[4..]);
        for ((low, extra), time) in [(0x08, 0x8c), (0x0c, 0x84), (0x10, 0x88), (0x90, 0x94)]
            .into_iter()
            .zip(self.times)
        {
            u32_at(&mut bytes, low, time.low);
            u32_at(&mut bytes, extra, time.extra);
        }

        u16_at(&mut bytes, 0x1a, self.links);
        let allocated = self
            .extents
            .iter()
            .map(|extent| u32::from(extent.len))
            .sum::<u32>()
            + self.tree_blocks
            + u32::from(self.attribute_block != 0);
        u32_at(
            &mut bytes,
            0x1c,
            allocated * (u32::from(ctx.size.bytes()) / 512),
        );
        u32_at(&mut bytes, 0x64, self.generation);
        u32_at(&mut bytes, 0x68, self.attribute_block);
        u16_at(&mut bytes, 0x80, 32);
        if self.uses_extents() {
            u32_at(&mut bytes, 0x20, 0x80000);
            bytes[0x28..0x64].copy_from_slice(&self.extent_root);
        } else if let Some(target) = &self.fast_link {
            bytes[0x28..0x28 + target.len()].copy_from_slice(target);
        } else if let Kind::Character { major, minor } | Kind::Block { major, minor } = self.kind {
            u32_at(
                &mut bytes,
                0x2c,
                (major << 8) | (minor & 0xff) | ((minor & 0xfff00) << 12),
            );
        }
        if !self.inline.is_empty() {
            u32_at(&mut bytes, 160, 0xea02_0000);
            attribute_entries(&mut bytes[164..], &self.inline, AttrStorage::Inline);
        }

        let checksum = crc32c(self.seed(ctx.seed), [&bytes]).to_le_bytes();
        bytes[0x7c..0x7e].copy_from_slice(&checksum[..2]);
        bytes[0x82..0x84].copy_from_slice(&checksum[2..]);

        bytes
    }

    #[expect(clippy::expect_used, reason = "writing into a String cannot fail")]
    pub(crate) fn describe(&self, manifest: &mut String) {
        let kind = self.kind.name();
        let flags = if self.uses_extents() { 0x80000 } else { 0 };
        let (major, minor) = match self.kind {
            Kind::Character { major, minor } | Kind::Block { major, minor } => (major, minor),
            Kind::Directory | Kind::Regular | Kind::Symlink | Kind::Fifo | Kind::Socket => (0, 0),
        };
        write!(
            manifest,
            "inode {} {} {:04o} {} {} {} {} {} {flags:#x} {} {major} {minor}",
            self.number,
            kind,
            self.mode,
            self.generation,
            self.uid,
            self.gid,
            self.size,
            self.links,
            self.attribute_block
        )
        .expect("String");
        for time in self.times {
            write!(manifest, " {:08x}:{:08x}", time.low, time.extra).expect("String");
        }
        manifest.push('\n');
        for extent in &self.extents {
            let state = if extent.unwritten {
                "unwritten"
            } else {
                "data"
            };
            writeln!(
                manifest,
                "extent {} {} {} {} {state}",
                self.number, extent.logical, extent.physical, extent.len
            )
            .expect("String");
        }
        for attr in self.inline.iter().chain(&self.external) {
            let expected = if attr.value.is_empty() {
                "-".to_string()
            } else {
                hex(&attr.value)
            };
            writeln!(
                manifest,
                "attribute {} {} {expected}",
                self.number,
                attr.full_name()
            )
            .expect("String");
        }
    }
}

struct ExtentHeader {
    count: u16,
    maximum: u16,
    depth: u16,
}

fn extent_header(bytes: &mut [u8], header: ExtentHeader) {
    u16_at(bytes, 0, 0xf30a);
    u16_at(bytes, 2, header.count);
    u16_at(bytes, 4, header.maximum);
    u16_at(bytes, 6, header.depth);
}

fn write_index(bytes: &mut [u8], children: &[(u32, u32)], header: ExtentHeader) {
    extent_header(bytes, header);
    for (entry, &(logical, physical)) in bytes[12..].chunks_mut(12).zip(children) {
        u32_at(entry, 0, logical);
        u32_at(entry, 4, physical);
    }
}

fn write_extent_sum(bytes: &mut [u8], maximum: u16, seed: u32) {
    let tail = 12 + 12 * usize::from(maximum);
    let checksum = crc32c(seed, [&bytes[..tail]]);
    u32_at(bytes, tail, checksum);
}

pub(crate) struct Attribute {
    pub(crate) prefix: u8,
    pub(crate) name: &'static [u8],
    pub(crate) value: Vec<u8>,
}

impl Attribute {
    fn key(&self) -> (u8, usize, &[u8]) {
        (self.prefix, self.name.len(), self.name)
    }

    fn full_name(&self) -> String {
        let prefix = match self.prefix {
            1 => "user.",
            2 => "system.posix_acl_access",
            3 => "system.posix_acl_default",
            4 => "trusted.",
            _ => unreachable!("test recipe uses known attribute prefixes"),
        };

        format!("{prefix}{}", String::from_utf8_lossy(self.name))
    }
}

#[derive(Clone, Copy)]
enum AttrStorage {
    Block,
    Inline,
}

#[expect(
    clippy::expect_used,
    reason = "attribute recipe sizes fit the chosen storage"
)]
fn attribute_entries(bytes: &mut [u8], attrs: &[Attribute], storage: AttrStorage) {
    let mut next_entry = if matches!(storage, AttrStorage::Block) {
        32
    } else {
        0
    };
    let mut next_value = bytes.len();
    for attr in attrs {
        next_value -= attr.value.len().next_multiple_of(4);
        bytes[next_value..next_value + attr.value.len()].copy_from_slice(&attr.value);
        bytes[next_entry] = u8::try_from(attr.name.len()).expect("attribute name fits");
        bytes[next_entry + 1] = attr.prefix;
        if !attr.value.is_empty() {
            u16_at(
                bytes,
                next_entry + 2,
                u16::try_from(next_value).expect("offset fits"),
            );
        }
        u32_at(
            bytes,
            next_entry + 8,
            u32::try_from(attr.value.len()).expect("value fits"),
        );
        let start = next_entry + 16;
        bytes[start..start + attr.name.len()].copy_from_slice(attr.name);
        if matches!(storage, AttrStorage::Block) {
            u32_at(
                bytes,
                next_entry + 12,
                attribute_hash(attr.name, &attr.value),
            );
        }
        next_entry = start + attr.name.len().next_multiple_of(4);
    }
    assert!(
        next_entry + 4 <= next_value,
        "attribute entries and values overlap"
    );
}

// The rule follows from the observations in fixtures/attribute-hash.md.
fn attribute_hash(name: &[u8], value: &[u8]) -> u32 {
    let mut hash = name
        .iter()
        .fold(0_u32, |sum, &byte| sum.rotate_left(5) ^ u32::from(byte));
    for bytes in value.chunks(4) {
        let mut word = [0; 4];
        if let Some(destination) = word.get_mut(..bytes.len()) {
            destination.copy_from_slice(bytes);
        }
        hash = hash.rotate_left(16) ^ u32::from_le_bytes(word);
    }

    hash
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(char::from(DIGITS[usize::from(byte >> 4)]));
        text.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(text: &str) -> Vec<u8> {
        if text == "-" {
            return Vec::new();
        }
        text.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let pair = str::from_utf8(pair).unwrap();
                u8::from_str_radix(pair, 16).unwrap()
            })
            .collect()
    }

    #[test]
    fn attribute_hashes_match_the_words_that_e2fsprogs_stores() {
        let mut holdouts = 0;
        let mut observations = 0;
        for row in include_str!("../fixtures/attribute-hash.tsv")
            .lines()
            .filter(|row| !row.starts_with('#'))
        {
            let fields: Vec<_> = row.split_whitespace().collect();
            let name = hex_bytes(fields[2]);
            let value = hex_bytes(fields[3]);
            let expected = u32::from_str_radix(fields[4], 16).unwrap();
            assert_eq!(attribute_hash(&name, &value), expected, "{row}");
            assert_eq!(fields[5], "00000000", "{row}");
            if fields[0].starts_with("holdout-") {
                holdouts += 1;
            } else {
                observations += 1;
            }
        }
        assert_eq!((observations, holdouts), (13, 12));
    }
}
