//! A reader and writer of journal records for the tests.

use alloc::vec;
use alloc::vec::Vec;

use super::bytes::{be32, crc, put_be};
use super::disk::Image;
use super::walk::Layout;

pub(super) const MAGIC: u32 = 0xc03b_3998;
pub(super) const WORD: u32 = 0x4158_494f;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Header {
    pub(super) uuid: [u8; 16],
    pub(super) start: u32,
    pub(super) sequence: u32,
}

impl Header {
    pub(super) fn seed(&self) -> u32 {
        crc(u32::MAX, &self.uuid)
    }

    pub(super) fn counter(&self) -> u32 {
        u32::from_le_bytes(self.uuid[12..].try_into().unwrap())
    }
}

pub(super) fn header(image: &Image, layout: &Layout) -> Header {
    parse_header(&layout.log_block(image, 0))
}

pub(super) fn parse_header(block: &[u8]) -> Header {
    Header {
        uuid: block[0x30..0x40].try_into().unwrap(),
        start: be32(block, 0x1c),
        sequence: be32(block, 0x18),
    }
}

/// One image of a transaction.
#[derive(Clone, Copy)]
pub(super) struct Tag {
    pub(super) target: usize,
    /// Its place in the log.
    pub(super) at: usize,
    escaped: bool,
}

impl Tag {
    /// The block as it goes home.
    pub(super) fn image(&self, disk: &Image, layout: &Layout) -> Vec<u8> {
        let mut bytes = layout.log_block(disk, self.at);
        if self.escaped {
            put_be(&mut bytes, 0, MAGIC);
        }

        bytes
    }
}

/// What a replay finds that knows neither the mark nor the word, like that of
/// other systems.
#[derive(Default)]
pub(super) struct Log {
    /// The images of each transaction with a right commit block.
    pub(super) done: Vec<Vec<Tag>>,
    /// The first block after them.
    pub(super) end: usize,
    /// Where the commit block of an open transaction belongs.
    pub(super) open: Option<usize>,
}

pub(super) fn read_log(image: &Image, layout: &Layout, first: Header) -> Log {
    let seed = first.seed();
    let mut log = Log {
        end: 1,
        ..Log::default()
    };
    let mut at = 1;
    let mut sequence = first.sequence;
    let mut tags = Vec::new();
    while at < layout.journal.len() {
        let block = layout.log_block(image, at);
        if be32(&block, 0) != MAGIC || be32(&block, 8) != sequence {
            break;
        }
        let kind = be32(&block, 4);
        let field = if kind == 1 { block.len() - 4 } else { 0x10 };
        if sum(seed, &block, field) != be32(&block, field) {
            break;
        }
        if kind == 1 {
            at = read_tags(&block, at + 1, &mut tags);
        } else {
            log.done.push(core::mem::take(&mut tags));
            sequence = sequence.wrapping_add(1);
            at += 1;
            log.end = at;
        }
    }
    log.open = (!tags.is_empty() && at < layout.journal.len()).then_some(at);

    log
}

/// Returns the block after the last image.
fn read_tags(block: &[u8], mut place: usize, tags: &mut Vec<Tag>) -> usize {
    let mut at = 12;
    loop {
        let flags = be32(block, at + 4);
        tags.push(Tag {
            target: be32(block, at) as usize,
            at: place,
            escaped: flags & 1 != 0,
        });
        place += 1;
        at += if flags & 2 == 0 { 32 } else { 16 };
        if flags & 8 != 0 {
            return place;
        }
    }
}

fn sum(seed: u32, block: &[u8], field: usize) -> u32 {
    let start = crc(crc(seed, &block[..field]), &[0; 4]);

    crc(start, &block[field + 4..])
}

fn seal(seed: u32, block: &mut [u8], field: usize) {
    let sum = sum(seed, block, field);
    put_be(block, field, sum);
}

fn record(size: usize, kind: u32, sequence: u32) -> Vec<u8> {
    let mut block = vec![0; size];
    put_be(&mut block, 0, MAGIC);
    put_be(&mut block, 4, kind);
    put_be(&mut block, 8, sequence);

    block
}

/// Who writes a commit block.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Writer {
    Axiom,
    Other,
}

#[derive(Clone, Copy)]
pub(super) struct Number {
    pub(super) seed: u32,
    pub(super) sequence: u32,
}

pub(super) fn commit_block(size: usize, number: Number, writer: Writer) -> Vec<u8> {
    let mut block = record(size, 2, number.sequence);
    if writer == Writer::Axiom {
        put_be(&mut block, 0x2c, WORD);
    }
    put_be(&mut block, 0x34, 1_704_067_200);
    seal(number.seed, &mut block, 0x10);

    block
}

/// Descriptor and images of a transaction, without its commit block.
pub(super) fn open_transaction(number: Number, images: &[(usize, Vec<u8>)]) -> Vec<Vec<u8>> {
    let size = images[0].1.len();
    let mut descriptor = record(size, 1, number.sequence);
    let mut blocks = vec![Vec::new()];
    let mut at = 12;
    for (index, (target, image)) in images.iter().enumerate() {
        let mut image = image.clone();
        let mut flags = if index == 0 { 0 } else { 2 };
        if be32(&image, 0) == MAGIC {
            image[..4].fill(0);
            flags |= 1;
        }
        if index + 1 == images.len() {
            flags |= 8;
        }
        put_be(&mut descriptor, at, u32::try_from(*target).unwrap());
        put_be(&mut descriptor, at + 4, flags);
        let start = crc(number.seed, &number.sequence.to_be_bytes());
        put_be(&mut descriptor, at + 12, crc(start, &image));
        at += if index == 0 { 32 } else { 16 };
        blocks.push(image);
    }
    seal(number.seed, &mut descriptor, size - 4);
    blocks[0] = descriptor;

    blocks
}

pub(super) fn seal_header(block: &mut [u8]) {
    let (header, _) = block.split_at_mut(1024);
    seal(u32::MAX, header, 0xfc);
}

/// Computes Axiom's mark again for a header that a test made.
pub(super) fn mark_header(block: &mut [u8], superblock: &[u8]) {
    put_be(block, 0xf4, WORD);
    let start = crc(u32::MAX, &block[..0xf8]);
    let mark = crc(crc(start, &superblock[0x2c..0x36]), &superblock[0x40..0x44]);
    put_be(block, 0xf8, mark);
    seal_header(block);
}
