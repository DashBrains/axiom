//! The records of Axiom's journal: header, descriptor, and commit block.
//! Format source: "Journal (jbd2)", Linux ext4 documentation, read 2026-12-29.

use crate::Timestamp;
use crate::checksum::crc32c;
use crate::disk_bytes::Bytes;
use crate::mistake::{Mistake, planted};

use super::format::{
    COMMIT, CSUM_V3, DESCRIPTOR, MAGIC, MountIdentity, OWNER, WIDE, block_checksum, mark_checksum,
};

const FIRST_TAG: usize = 12;
const TAG: usize = 16;
const UUID: usize = 16;
const TAIL: usize = 4;

const ESCAPED: u32 = 0x1;
const SAME_UUID: u32 = 0x2;
const LAST_TAG: u32 = 0x8;

/// Starts every checksum in a log whose header has this UUID.
pub(crate) fn seed(uuid: &[u8; UUID]) -> u32 {
    crc32c(u32::MAX, [uuid])
}

pub(crate) fn uuid(header: &[u8]) -> Option<[u8; UUID]> {
    Bytes(header).array(0x30)
}

#[derive(Clone, Copy)]
pub(crate) struct Header {
    pub(crate) uuid: [u8; UUID],
    pub(crate) start: u32,
    pub(crate) sequence: u32,
}

impl Header {
    /// Changes the block that starts the journal. The first block, the length,
    /// and the block size stay. `None` if the block is too short.
    pub(crate) fn write(self, block: &mut [u8], identity: &MountIdentity) -> Option<()> {
        let record = block.get_mut(..1024)?;
        put(record, 0x18, self.sequence)?;
        put(record, 0x1c, self.start)?;
        // The error value and the other features are 0. The planner refuses a
        // header where they are not.
        put(record, 0x28, WIDE | CSUM_V3)?;
        record.get_mut(0x30..0x40)?.copy_from_slice(&self.uuid);
        *record.get_mut(0x50)? = 4;
        // The number of fast commit blocks, and the head.
        put(record, 0x54, 0)?;
        put(record, 0x58, 0)?;
        if !planted(Mistake::StaleMark) {
            put(record, 0xf4, OWNER)?;
            let mark = mark_checksum(record, identity)?;
            put(record, 0xf8, mark)?;
        }
        let checksum = block_checksum(u32::MAX, record, 0xfc)?;

        put(record, 0xfc, checksum)
    }
}

/// A transaction's number, and the seed of the log that it goes to.
#[derive(Clone, Copy)]
pub(crate) struct Transaction {
    pub(crate) sequence: u32,
    pub(crate) seed: u32,
}

pub(crate) const fn tags_per_descriptor(block_size: usize) -> usize {
    (block_size - FIRST_TAG - UUID - TAIL) / TAG
}

/// Fills one descriptor block, tag by tag.
pub(crate) struct Descriptor<'a> {
    block: &'a mut [u8],
    transaction: Transaction,
    next: usize,
    flags_at: Option<usize>,
}

impl<'a> Descriptor<'a> {
    pub(crate) fn new(block: &'a mut [u8], transaction: Transaction) -> Option<Self> {
        begin(block, DESCRIPTOR, transaction)?;

        Some(Self {
            block,
            transaction,
            next: FIRST_TAG,
            flags_at: None,
        })
    }

    /// Adds the tag of an image, which gets the form that it has in the log.
    /// `None` if the descriptor is full.
    pub(crate) fn push(&mut self, target: u64, image: &mut [u8]) -> Option<Escape> {
        let escape = Escape::apply(image);
        let checksum = crc32c(
            self.transaction.seed,
            [&self.transaction.sequence.to_be_bytes(), &*image],
        );
        let (tags, _) = self
            .block
            .split_at_mut_checked(self.block.len().checked_sub(TAIL)?)?;
        let tag = tags.get_mut(self.next..)?.get_mut(..TAG)?;
        let [hi, lo] = halves(target);
        let mut flags = if self.flags_at.is_some() {
            SAME_UUID
        } else {
            0
        };
        if escape == Escape::Applied {
            flags |= ESCAPED;
        }
        put(tag, 0, lo)?;
        put(tag, 4, flags)?;
        put(tag, 8, hi)?;
        put(tag, 12, checksum)?;

        // A field of 16 zero bytes follows the first tag.
        let uuid = if self.flags_at.is_none() { UUID } else { 0 };
        self.flags_at = Some(self.next + 4);
        self.next += TAG + uuid;

        Some(escape)
    }

    pub(crate) fn finish(self) -> Option<()> {
        let at = self.flags_at?;
        let flags = Bytes(self.block).array(at).map(u32::from_be_bytes)?;
        put(self.block, at, flags | LAST_TAG)?;
        let tail = self.block.len().checked_sub(TAIL)?;
        let checksum = block_checksum(self.transaction.seed, self.block, tail)?;

        put(self.block, tail, checksum)
    }
}

/// Whether an image starts with the journal's magic, which the log must not
/// contain as data.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Escape {
    Applied,
    NotNeeded,
}

impl Escape {
    fn apply(image: &mut [u8]) -> Self {
        match image.first_chunk_mut::<4>() {
            Some(start) if *start == MAGIC.to_be_bytes() => {
                start.fill(0);
                Self::Applied
            }
            Some(_) | None => Self::NotNeeded,
        }
    }

    /// Gives the image its own first bytes back.
    pub(crate) fn undo(self, image: &mut [u8]) {
        if self == Self::Applied
            && let Some(start) = image.first_chunk_mut()
        {
            *start = MAGIC.to_be_bytes();
        }
    }
}

pub(crate) fn commit(block: &mut [u8], transaction: Transaction, now: Timestamp) -> Option<()> {
    begin(block, COMMIT, transaction)?;
    if !planted(Mistake::NoCommitWord) {
        put(block, 0x2c, OWNER)?;
    }
    block
        .get_mut(0x30..0x38)?
        .copy_from_slice(&now.seconds.to_be_bytes());
    put(block, 0x38, now.nanoseconds)?;
    let checksum = block_checksum(transaction.seed, block, 0x10)?;

    put(block, 0x10, checksum)
}

fn begin(block: &mut [u8], kind: u32, transaction: Transaction) -> Option<()> {
    block.fill(0);
    put(block, 0, MAGIC)?;
    put(block, 4, kind)?;

    put(block, 8, transaction.sequence)
}

fn put(bytes: &mut [u8], at: usize, value: u32) -> Option<()> {
    bytes
        .get_mut(at..)?
        .first_chunk_mut()
        .map(|field| *field = value.to_be_bytes())
}

fn halves(value: u64) -> [u32; 2] {
    let [a, b, c, d, e, f, g, h] = value.to_be_bytes();

    [
        u32::from_be_bytes([a, b, c, d]),
        u32::from_be_bytes([e, f, g, h]),
    ]
}
