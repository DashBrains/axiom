//! Transactions in the log, read again for the test.

use std::collections::BTreeMap;

use super::ground::{Bytes, Header, Layout, Logged, MAGIC, State, be32, crc, crc_without, le16};

pub(crate) const DESCRIPTOR: u32 = 1;
pub(crate) const COMMIT: u32 = 2;
/// Marks the headers and the commit blocks of Axiom.
pub(crate) const WORD: u32 = 0x4158_494f;

pub(crate) struct Transaction {
    /// The images by their homes.
    pub(crate) images: BTreeMap<usize, Logged>,
    /// The place of the commit block.
    pub(crate) end: usize,
}

/// Where a transaction starts, and its number.
#[derive(Clone, Copy)]
pub(crate) struct Start {
    pub(crate) at: usize,
    pub(crate) sequence: u32,
}

/// The transaction at a place of the log, if all of it is there and right.
pub(crate) fn transaction<'a>(
    header: &Header,
    start: Start,
    read: impl Fn(usize) -> Option<&'a Bytes>,
) -> Option<Transaction> {
    let Start { mut at, sequence } = start;
    let seed = header.seed();
    let mut images = BTreeMap::new();
    loop {
        let block = read(at)?;
        if be32(block, 0) != MAGIC || be32(block, 8) != sequence {
            return None;
        }
        if be32(block, 4) == COMMIT {
            let right = crc_without(seed, block, 0x10) == be32(block, 0x10);
            return (right && be32(block, 0x2c) == WORD).then_some(Transaction { images, end: at });
        }
        let tail = block.len() - 4;
        if be32(block, 4) != DESCRIPTOR || crc_without(seed, block, tail) != be32(block, tail) {
            return None;
        }

        let descriptor = at;
        let mut tag = 12;
        loop {
            if tag + 16 > tail {
                return None;
            }
            at += 1;
            let flags = be32(block, tag + 4);
            let raw = read(at)?;
            if crc(crc(seed, &sequence.to_be_bytes()), raw) != be32(block, tag + 12) {
                return None;
            }
            let mut bytes = raw.to_vec();
            if flags & 1 != 0 {
                bytes[..4].copy_from_slice(&MAGIC.to_be_bytes());
            }
            images.insert(
                be32(block, tag) as usize,
                Logged {
                    bytes: bytes.into(),
                    image: at,
                    descriptor,
                    tag,
                    sequence,
                },
            );
            tag += if flags & 2 == 0 { 32 } else { 16 };
            if flags & 8 != 0 {
                break;
            }
        }
        at += 1;
    }
}

/// Puts into the state what a mount for writing would replay.
pub(crate) fn replay(layout: &Layout, state: &mut State) {
    state.logged.clear();
    let read = |place: usize| layout.journal.get(place).map(|&at| state.disk.read(at));
    let header = Header::of(state.disk.read(layout.journal[0]));
    // Without a start, only the superblock of a torn unmount counts.
    let sb = {
        let (block, at) = layout.superblock_at();
        &state.disk.read(block)[at..at + 1024]
    };
    let torn = crc(u32::MAX, &sb[..0x3fc]).to_le_bytes() != sb[0x3fc..];
    if header.start == 0 && !torn || le16(sb, 0x38) != 0xef53 {
        return;
    }

    let mut logged = BTreeMap::new();
    let mut start = Start {
        at: 1,
        sequence: header.sequence.wrapping_sub(u32::from(header.start == 0)),
    };
    while let Some(done) = transaction(&header, start, read) {
        logged.extend(done.images);
        start = Start {
            at: done.end + 1,
            sequence: start.sequence.wrapping_add(1),
        };
    }
    state.logged = logged;
}
