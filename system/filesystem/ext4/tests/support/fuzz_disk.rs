// Format sources: "Super Block", "Block Group Descriptors", "Index Nodes",
// "The Contents of inode.i_block", "Directory Entries", and "Extended
// Attributes", Linux ext4 documentation, read 2026-12-29.
use std::cell::Cell;
use std::collections::BTreeMap;

use ext4::checksum::{self, InodeSeed, MetadataSeed};
use ext4::{BlockRead, DeviceError};
use mkext4::{BlockSize, Image, Set, generate};

use crate::sparse::{Sparse, fixture};

pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap_or_else(|_| panic!("index fits usize"))
    }
}

enum Medium {
    Generated(Image),
    Fixture(Sparse),
}

impl Medium {
    fn size(&self) -> u64 {
        match self {
            Self::Generated(image) => image.size(),
            Self::Fixture(image) => image.counts().0,
        }
    }

    fn read(&self, offset: u64, bytes: &mut [u8]) -> Result<(), DeviceError> {
        match self {
            Self::Generated(image) => image.read(offset, bytes).map_err(|_| DeviceError),
            Self::Fixture(image) => image.read_at(offset, bytes),
        }
    }
}

#[derive(Clone, Copy)]
enum Structure {
    Super,
    Descriptor,
    Bitmap,
    Inode(u32),
    Extent(Option<InodeSeed>),
    Leaf(Option<InodeSeed>),
    Index(Option<InodeSeed>),
    Attribute,
    Data,
}

#[derive(Clone, Copy)]
struct Region {
    block: u64,
    offset: usize,
    structure: Structure,
}

#[derive(Clone, Copy)]
enum Checksums {
    None,
    Legacy([u8; 16]),
    Metadata(MetadataSeed),
}

impl Checksums {
    fn seed(self) -> Option<MetadataSeed> {
        match self {
            Self::Metadata(seed) => Some(seed),
            Self::None | Self::Legacy(_) => None,
        }
    }
}

pub(crate) struct Base {
    medium: Medium,
    pub(crate) label: String,
    pub(crate) block_size: usize,
    regions: Vec<Region>,
    pub(crate) files: Vec<u32>,
    checksums: Checksums,
    inode_size: usize,
    bitmap_size: usize,
    descriptor_size: usize,
    descriptor: u64,
}

impl Base {
    fn new(label: String, medium: Medium) -> Self {
        let mut sb = vec![0; 1024];
        medium
            .read(1024, &mut sb)
            .unwrap_or_else(|_| panic!("unreadable corpus superblock"));
        let block_size = 1024 << word(&sb, 0x18);
        let uuid: [u8; 16] = array(&sb, 0x68);
        let read_only = word(&sb, 0x64);
        let incompatible = word(&sb, 0x60);
        let checksums = if read_only & 0x400 != 0 {
            Checksums::Metadata(if incompatible & 0x2000 == 0 {
                MetadataSeed::from_uuid(&uuid)
            } else {
                MetadataSeed::from_stored(word(&sb, 0x270))
            })
        } else if read_only & 0x10 != 0 {
            Checksums::Legacy(uuid)
        } else {
            Checksums::None
        };
        let descriptor = u64::from(word(&sb, 0x14)) + 1;
        let inode_size = usize::from(half(&sb, 0x58));
        let bitmap_size = (word(&sb, 0x28) / 8) as usize;
        let descriptor_size = if incompatible & 0x80 == 0 { 32 } else { 64 };
        let mut base = Self {
            medium,
            label,
            block_size,
            regions: Vec::new(),
            files: Vec::new(),
            checksums,
            inode_size,
            bitmap_size,
            descriptor_size,
            descriptor,
        };
        base.catalog();

        base
    }

    fn catalog(&mut self) {
        let block = u64::from(self.block_size == 1024);
        let offset = if block == 1 { 0 } else { 1024 };
        self.regions.push(Region {
            block,
            offset,
            structure: Structure::Super,
        });
        self.regions.push(Region {
            block: self.descriptor,
            offset: 0,
            structure: Structure::Descriptor,
        });
        let descriptor = self.block(self.descriptor);
        let bitmap = u64::from(word(&descriptor, 4));
        let inode_table = u64::from(word(&descriptor, 8));
        self.regions.push(Region {
            block: bitmap,
            offset: 0,
            structure: Structure::Bitmap,
        });
        let allocated = self.block(bitmap);

        for number in [2].into_iter().chain(11..=26) {
            let index = number as usize - 1;
            if index / 8 >= self.bitmap_size || allocated[index / 8] & (1 << (index % 8)) == 0 {
                continue;
            }
            let at = index * self.inode_size;
            let block = inode_table + (at / self.block_size) as u64;
            let offset = at % self.block_size;
            let bytes = self.block(block);
            let inode = &bytes[offset..offset + self.inode_size];
            self.regions.push(Region {
                block,
                offset,
                structure: Structure::Inode(number),
            });

            let mode = half(inode, 0) >> 12;
            let flags = word(inode, 0x20);
            if mode == 8 && flags & 0x80000 != 0 {
                // Prioritize files with external extent blocks.
                if half(inode, 0x2e) != 0 {
                    self.files.insert(0, number);
                } else {
                    self.files.push(number);
                }
            }
            let attr = u64::from(word(inode, 0x68)) | (u64::from(half(inode, 0x76)) << 32);
            if attr != 0 {
                self.regions.push(Region {
                    block: attr,
                    offset: 0,
                    structure: Structure::Attribute,
                });
            }
            if flags & 0x80000 == 0 || half(inode, 0x2a) == 0 {
                continue;
            }
            self.catalog_extents(
                &inode[0x28..0x64],
                Node {
                    seed: self
                        .checksums
                        .seed()
                        .map(|seed| seed.inode(number, word(inode, 0x64))),
                    directory: mode == 4,
                    indexed: flags & 0x1000 != 0,
                },
            );
        }
    }

    fn catalog_extents(&mut self, root: &[u8], node: Node) {
        let mut bytes = root.to_vec();
        let depth = half(root, 6).min(5);
        for _ in 0..depth {
            let block = u64::from(word(&bytes, 16)) | (u64::from(half(&bytes, 20)) << 32);
            self.regions.push(Region {
                block,
                offset: 0,
                structure: Structure::Extent(node.seed),
            });
            bytes = self.block(block);
        }

        let physical = u64::from(word(&bytes, 20)) | (u64::from(half(&bytes, 18)) << 32);
        let structure = match (node.directory, node.indexed) {
            (true, true) => Structure::Index(node.seed),
            (true, false) => Structure::Leaf(node.seed),
            (false, _) => Structure::Data,
        };
        self.regions.push(Region {
            block: physical,
            offset: 0,
            structure,
        });
    }

    /// The bytes that the reader looks at, so a random bit is rarely wasted.
    fn length(&self, structure: Structure) -> usize {
        match structure {
            Structure::Super => 1024,
            Structure::Descriptor => self.descriptor_size,
            Structure::Bitmap => self.bitmap_size,
            Structure::Inode(_) => self.inode_size,
            Structure::Extent(_)
            | Structure::Leaf(_)
            | Structure::Index(_)
            | Structure::Attribute
            | Structure::Data => self.block_size,
        }
    }

    fn block(&self, block: u64) -> Vec<u8> {
        let mut bytes = vec![0; self.block_size];
        self.medium
            .read(block * self.block_size as u64, &mut bytes)
            .unwrap_or_else(|_| panic!("corpus {} contains an invalid location", self.label));
        bytes
    }
}

struct Node {
    seed: Option<InodeSeed>,
    directory: bool,
    indexed: bool,
}

pub(crate) fn corpus() -> Vec<Base> {
    let mut sources = Vec::new();
    for size in [BlockSize::KiB1, BlockSize::KiB2, BlockSize::KiB4] {
        for set in [
            Set::Empty,
            Set::Tree,
            Set::Names,
            Set::Attributes,
            Set::Sparse,
            Set::Groups,
        ] {
            sources.push(Base::new(
                format!("{set:?}-{size:?}"),
                Medium::Generated(generate(set, size)),
            ));
        }
    }
    for name in [
        "noble-4k",
        "resolute-4k",
        "index-1k",
        "index-nocsum-1k",
        "frag-2k",
        "old-4k",
        "inode128-csum-4k",
        "uninit-1k",
        "odd-4k",
    ] {
        sources.push(Base::new(name.to_string(), Medium::Fixture(fixture(name))));
    }

    sources
}

pub(crate) struct Overlay<'a> {
    base: &'a Base,
    patches: BTreeMap<u64, Vec<u8>>,
    size: u64,
}

pub(crate) enum Damage {
    Field,
    Bit,
    Copy,
    Short,
    Outside,
    Cycle,
}

pub(crate) struct Mutation {
    pub(crate) change: Damage,
    pub(crate) repair: bool,
}

impl<'a> Overlay<'a> {
    pub(crate) fn new(base: &'a Base) -> Self {
        Self {
            base,
            patches: BTreeMap::new(),
            size: base.medium.size(),
        }
    }

    pub(crate) fn damage(&mut self, mutation: Mutation, rng: &mut Rng) -> bool {
        let Mutation { change, repair } = mutation;
        if matches!(change, Damage::Short) {
            let blocks = self.size / self.base.block_size as u64;
            self.size -= 1 + rng.next() % (blocks / 2 + 1) * self.base.block_size as u64;
            return false;
        }

        let region = match change {
            Damage::Outside => self
                .base
                .regions
                .iter()
                .copied()
                .find(|region| matches!(region.structure, Structure::Inode(12))),
            Damage::Cycle => self.base.regions.iter().copied().find(|region| {
                matches!(region.structure, Structure::Extent(_))
                    && half(&self.base.block(region.block), 6) > 0
            }),
            Damage::Field | Damage::Bit | Damage::Copy => self
                .base
                .regions
                .get(rng.below(self.base.regions.len()))
                .copied(),
            Damage::Short => None,
        };
        let Some(region) = region else { return false };
        let mut block = self.base.block(region.block);
        match change {
            Damage::Field => {
                let fields = fields(region.structure);
                let (offset, width, high) = fields[rng.below(fields.len())];
                let value = [0, 1, high, high + 1, u64::MAX][rng.below(5)];
                let at = region.offset + offset;
                block[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
            }
            Damage::Bit => {
                let length = self.base.length(region.structure);
                block[region.offset + rng.below(length)] ^= 1 << rng.below(8);
            }
            Damage::Copy => {
                let block_nr = (rng.next() % (self.size / self.base.block_size as u64)).max(1);
                block = self.base.block(block_nr);
            }
            Damage::Outside => {
                let physical = u32::try_from(self.size / self.base.block_size as u64)
                    .unwrap_or_else(|_| panic!("corpus has low addresses"));
                put32(&mut block, region.offset + 0x3c, physical);
            }
            Damage::Cycle => {
                let physical = u32::try_from(region.block)
                    .unwrap_or_else(|_| panic!("corpus has low addresses"));
                // One entry, so that its range covers the block's own keys.
                block[2..4].copy_from_slice(&1_u16.to_le_bytes());
                put32(&mut block, 16, physical);
            }
            Damage::Short => return false,
        }
        let repaired = repair && self.repair(region, &mut block);
        self.patches.insert(region.block, block);

        repaired
    }

    fn repair(&mut self, region: Region, block: &mut [u8]) -> bool {
        match region.structure {
            Structure::Super => {
                if self.base.checksums.seed().is_none() {
                    return false;
                }
                let Some(bytes) = block[region.offset..].first_chunk_mut::<1024>() else {
                    return false;
                };
                let sum = checksum::superblock(bytes);
                put32(bytes, 0x3fc, sum);
            }
            Structure::Descriptor => return self.repair_descriptor(block),
            Structure::Bitmap => {
                let Some(seed) = self.base.checksums.seed() else {
                    return false;
                };
                let sum = seed
                    .inode_bitmap(&block[..self.base.bitmap_size])
                    .to_le_bytes();
                let descriptor = self.base.descriptor;
                let mut bytes = self.base.block(descriptor);
                bytes[0x1a..0x1c].copy_from_slice(&sum[..2]);
                if self.base.descriptor_size == 64 {
                    bytes[0x3a..0x3c].copy_from_slice(&sum[2..]);
                }
                self.repair_descriptor(&mut bytes);
                self.patches.insert(descriptor, bytes);
            }
            Structure::Inode(number) => {
                let Some(seed) = self.base.checksums.seed() else {
                    return false;
                };
                let bytes = &mut block[region.offset..region.offset + self.base.inode_size];
                let extra = if bytes.len() == 128 {
                    0
                } else {
                    half(bytes, 0x80)
                };
                let seed = seed.inode(number, word(bytes, 0x64));
                let Some(sum) = seed.record(bytes, extra) else {
                    return false;
                };
                let sum = sum.to_le_bytes();
                bytes[0x7c..0x7e].copy_from_slice(&sum[..2]);
                if extra >= 4 {
                    bytes[0x82..0x84].copy_from_slice(&sum[2..]);
                }
            }
            Structure::Extent(seed) => {
                let Some(seed) = seed else { return false };
                let end = 12 + 12 * usize::from(half(block, 4));
                if end + 4 > block.len() {
                    return false;
                }
                let sum = seed.block_prefix(&block[..end]);
                put32(block, end, sum);
            }
            Structure::Leaf(seed) => {
                let Some(seed) = seed else { return false };
                let end = block.len();
                let sum = seed.block_prefix(&block[..end - 12]);
                put32(block, end - 4, sum);
            }
            Structure::Index(seed) => {
                let Some(seed) = seed else { return false };
                let end = 32 + 8 * usize::from(half(block, 32));
                let used = 32 + 8 * usize::from(half(block, 34));
                if end + 8 > block.len() || used > end {
                    return false;
                }
                let sum = seed.directory_index(&block[..used], &array(block, end));
                put32(block, end + 4, sum);
            }
            Structure::Attribute => {
                let Some(seed) = self.base.checksums.seed() else {
                    return false;
                };
                let Some(sum) = seed.attribute_block(region.block, block) else {
                    return false;
                };
                put32(block, 0x10, sum);
            }
            Structure::Data => return false,
        }

        true
    }

    fn repair_descriptor(&self, block: &mut [u8]) -> bool {
        let bytes = &mut block[..self.base.descriptor_size];
        let sum = match self.base.checksums {
            Checksums::Metadata(seed) => seed.descriptor(0, bytes),
            Checksums::Legacy(uuid) => checksum::legacy_descriptor(&uuid, 0, bytes),
            Checksums::None => None,
        };
        if let Some(sum) = sum {
            bytes[0x1e..0x20].copy_from_slice(&sum.to_le_bytes());
        }

        sum.is_some()
    }

    pub(crate) fn reader<'b>(&'b self, trace: &'b Trace) -> Device<'b> {
        Device {
            overlay: self,
            trace,
        }
    }
}

fn fields(structure: Structure) -> &'static [(usize, usize, u64)] {
    match structure {
        Structure::Super => &[
            (0x04, 4, 4096),
            (0x18, 4, 2),
            (0x28, 4, 1024),
            (0x38, 2, 0xef53),
            (0x3a, 2, 1),
            (0x60, 4, 0x2c2),
            (0x64, 4, 0x46b),
            (0xfe, 2, 64),
        ],
        Structure::Descriptor => &[
            (0, 4, 8192),
            (4, 4, 8192),
            (8, 4, 8192),
            (0x12, 2, 4),
            (0x1c, 2, 128),
        ],
        Structure::Bitmap => &[(0, 2, 2047), (2, 2, 2047)],
        Structure::Inode(_) => &[
            (0, 2, 0x8000),
            (4, 4, 4096),
            (0x1a, 2, 65000),
            (0x20, 4, 0x80000),
            (0x28, 2, 0xf30a),
            (0x2c, 2, 4),
            (0x2e, 2, 5),
            (0x38, 2, 32768),
            (0x68, 4, 8192),
            (0x7a, 2, 1),
        ],
        Structure::Extent(_) => &[
            (0, 2, 0xf30a),
            (2, 2, 340),
            (4, 2, 340),
            (6, 2, 5),
            (12, 4, 4096),
            (16, 2, 32768),
            (20, 4, 8192),
        ],
        Structure::Leaf(_) => &[(0, 4, 128), (4, 2, 4096), (6, 1, 255), (7, 1, 7)],
        Structure::Index(_) => &[
            (0x1d, 1, 8),
            (0x1e, 1, 1),
            (0x20, 2, 123),
            (0x22, 2, 123),
            (0x24, 4, 176),
        ],
        Structure::Attribute => &[
            (0, 4, 0xea020000),
            (4, 4, 1),
            (8, 4, 1),
            (32, 1, 255),
            (34, 2, 4096),
            (40, 4, 4096),
        ],
        Structure::Data => &[(0, 1, 255), (64, 4, 1)],
    }
}

fn array<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&bytes[at..at + N]);

    out
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array(bytes, at))
}

fn half(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(array(bytes, at))
}

fn put32(bytes: &mut [u8], at: usize, word: u32) {
    bytes[at..at + 4].copy_from_slice(&word.to_le_bytes());
}

#[derive(Default)]
pub(crate) struct Trace {
    pub(crate) reads: Cell<usize>,
    pub(crate) digest: Cell<u64>,
    pub(crate) limit: Cell<usize>,
}

pub(crate) struct Device<'a> {
    overlay: &'a Overlay<'a>,
    trace: &'a Trace,
}

impl BlockRead for Device<'_> {
    fn size(&self) -> u64 {
        self.overlay.size
    }

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), DeviceError> {
        let ext = self.overlay;
        let bs = ext.base.block_size;
        let end = offset.saturating_add(out.len() as u64);
        assert!(end <= self.size(), "read beyond the device");
        let reads = self.trace.reads.get();
        assert!(
            reads < self.trace.limit.get(),
            "call read past its device budget"
        );
        if reads == 0 {
            assert_eq!((offset, out.len()), (0, 4096));
        } else {
            assert_eq!(out.len(), bs);
            assert!(offset.is_multiple_of(bs as u64));
        }
        self.trace.reads.set(reads + 1);
        let trace = self.trace.digest.get().rotate_left(11) ^ offset ^ (out.len() as u64);
        self.trace.digest.set(trace);

        ext.base.medium.read(offset, out)?;
        for (index, chunk) in out.chunks_exact_mut(bs).enumerate() {
            let number = offset / bs as u64 + index as u64;
            if let Some(block) = ext.patches.get(&number) {
                chunk.copy_from_slice(block);
            }
        }

        Ok(())
    }
}
