//! The log under one header: where the next transaction goes, and its number.

use alloc::vec::Vec;

use crate::journal::encode::{self, Descriptor, Header, Transaction, tags_per_descriptor};
use crate::journal::{JOURNAL_INODE, Locations, MountIdentity};
use crate::mistake::{Mistake, planted};
use crate::{Corruption, Timestamp};

use super::Cause;
use super::device::{BlockWrite, Io, Live};

/// Log blocks of the largest transaction: 128 images, 3 descriptors, and a
/// commit block.
const LARGEST_TRANSACTION: u32 = 132;
/// A mount that finds this counter or a higher one takes new random bytes.
const RENEW: u32 = 1 << 31;
/// Kept back for the header of an unmount.
const LAST: u32 = u32::MAX;

/// The journal's extents cover the log, and every block has at least 1 KiB, so
/// this never happens after a successful check.
const NO_ROOM: Cause = Cause::Corrupted(Corruption::Inode(JOURNAL_INODE));

/// The UUID in the header: 12 random bytes, then a counter. Every header that
/// empties the log increments the counter, so no older record passes again.
#[derive(Clone, Copy)]
pub(super) struct LogId([u8; 16]);

impl LogId {
    pub(super) fn random(bytes: [u8; 12]) -> Self {
        Self::new(bytes, 0)
    }

    fn new(random: [u8; 12], counter: u32) -> Self {
        let mut uuid = [0; 16];
        let (prefix, suffix) = uuid.split_at_mut(12);
        prefix.copy_from_slice(&random);
        suffix.copy_from_slice(&counter.to_le_bytes());

        Self(uuid)
    }

    fn parts(self) -> ([u8; 12], u32) {
        let [random @ .., a, b, c, d] = self.0;

        (random, u32::from_le_bytes([a, b, c, d]))
    }

    /// The UUID that empties the log. The counter never wraps, because a log
    /// with the last but one value takes no more transactions.
    fn next(self) -> Self {
        let (random, counter) = self.parts();
        if planted(Mistake::KeepUuid) {
            return self;
        }
        if planted(Mistake::WrapCounter) {
            return Self::new(random, counter.wrapping_add(1));
        }

        Self::new(random, counter.saturating_add(1))
    }

    /// The UUID that empties the log when a volume of ours is opened.
    pub(super) fn next_at_mount(self, random: [u8; 12]) -> Self {
        if self.parts().1 >= RENEW {
            return Self::random(random);
        }

        self.next()
    }
}

pub(super) struct NewLog {
    pub(super) id: LogId,
    pub(super) start: Start,
    pub(super) sequence: u32,
}

/// The start in the header.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Start {
    /// A mount finds nothing to replay.
    Nothing = 0,
    /// A mount replays the transactions from block 1.
    First = 1,
}

pub(super) struct Log {
    locations: Locations,
    identity: MountIdentity,
    /// The journal's first block.
    header: Vec<u8>,
    /// Descriptors and commit blocks are made here.
    record: Vec<u8>,
    length: u32,
    id: LogId,
    sequence: u32,
    position: u32,
}

pub(super) struct OnDisk {
    pub(super) locations: Locations,
    pub(super) identity: MountIdentity,
    pub(super) header: Vec<u8>,
    pub(super) length: u32,
}

impl Log {
    /// The log as the last header describes it. It takes no transaction before
    /// a new header empties it.
    pub(super) fn new(disk: OnDisk, record: Vec<u8>) -> Result<Self, Cause> {
        let uuid = encode::uuid(&disk.header).ok_or(NO_ROOM)?;

        Ok(Self {
            locations: disk.locations,
            identity: disk.identity,
            header: disk.header,
            record,
            length: disk.length,
            id: LogId(uuid),
            sequence: 0,
            position: 1,
        })
    }

    /// The blocks of the journal.
    pub(super) fn locations(&self) -> &Locations {
        &self.locations
    }

    pub(super) fn id(&self) -> LogId {
        self.id
    }

    /// Skips most of the counter, which no test can use up.
    #[cfg(test)]
    pub(super) fn set_counter(&mut self, counter: u32) {
        self.id = LogId::new(self.id.parts().0, counter);
    }

    /// True if the header on the disk still has start 0.
    pub(super) fn starts_with_nothing(&self) -> bool {
        self.header.get(0x1c..0x20) == Some(&[0; 4])
    }

    /// Takes transactions under the header that is on the disk.
    pub(super) fn go_on(&mut self, sequence: u32) {
        self.sequence = sequence;
    }

    /// True if the counter has only the value left that an unmount needs.
    pub(super) fn worn(&self) -> bool {
        self.id.parts().1 >= LAST - 1 && !planted(Mistake::WrapCounter)
    }

    /// True if the log can take another transaction of any size.
    pub(super) fn has_room(&self) -> bool {
        self.length - self.position >= LARGEST_TRANSACTION
    }

    /// Empties the log with a new UUID, for a checkpoint or an unmount.
    pub(super) fn empty<D: BlockWrite>(
        &mut self,
        io: &mut Io<D>,
        start: Start,
    ) -> Result<(), Cause> {
        self.replace(
            io,
            NewLog {
                id: self.id.next(),
                start,
                sequence: self.sequence,
            },
        )
    }

    /// Writes a complete header. Nothing in the log is valid under it, except
    /// a flag transaction that already has its UUID.
    pub(super) fn replace<D: BlockWrite>(
        &mut self,
        io: &mut Io<D>,
        new: NewLog,
    ) -> Result<(), Cause> {
        self.id = new.id;
        self.sequence = new.sequence;
        self.position = 1;
        Header {
            uuid: new.id.0,
            start: new.start as u32,
            sequence: new.sequence,
        }
        .write(&mut self.header, &self.identity)
        .ok_or(NO_ROOM)?;
        io.write_block(place(&self.locations, 0)?, &self.header)?;
        if planted(Mistake::NoFlushAfterHeader) {
            return Ok(());
        }

        io.flush()
    }

    /// Writes the running transaction and makes it durable.
    pub(super) fn commit<D: BlockWrite>(
        &mut self,
        live: &mut Live<D>,
        now: Timestamp,
    ) -> Result<(), Cause> {
        let sequence = self.sequence;
        self.position = self.append(live, Stamp { sequence, now })?;
        self.sequence = self.sequence.wrapping_add(1);

        Ok(())
    }

    /// Writes the superblock at the start of an empty log, with the number
    /// before the next one. No other system replays it, and the next
    /// transaction overwrites it.
    pub(super) fn commit_flags<D: BlockWrite>(
        &mut self,
        live: &mut Live<D>,
        now: Timestamp,
    ) -> Result<(), Cause> {
        let sequence = if planted(Mistake::FlagTransactionIsNext) {
            self.sequence
        } else {
            self.sequence.wrapping_sub(1)
        };
        self.append(live, Stamp { sequence, now })?;

        Ok(())
    }

    /// Returns the log block after the commit block.
    fn append<D: BlockWrite>(&mut self, live: &mut Live<D>, stamp: Stamp) -> Result<u32, Cause> {
        let Live { io, changed } = live;
        let Stamp { sequence, now } = stamp;
        let transaction = Transaction {
            sequence,
            seed: encode::seed(&self.id.0),
        };
        let mut next = self.position;
        let mut last = None;
        let mut images = changed.running();
        while images > 0 {
            let first = next;
            next += 1;
            let mut descriptor = Descriptor::new(&mut self.record, transaction).ok_or(NO_ROOM)?;
            let count = images.min(tags_per_descriptor(self.header.len()));
            for _ in 0..count {
                let (target, image) = changed.next_running(last).ok_or(NO_ROOM)?;
                let escape = descriptor.push(target, image).ok_or(NO_ROOM)?;
                let written = io.write_block(place(&self.locations, next)?, image);
                escape.undo(image);
                written?;
                last = Some(target);
                next += 1;
            }
            descriptor.finish().ok_or(NO_ROOM)?;
            io.write_block(place(&self.locations, first)?, &self.record)?;
            images -= count;
        }
        if !planted(Mistake::NoFlushBeforeCommit) {
            io.flush()?;
        }

        encode::commit(&mut self.record, transaction, now).ok_or(NO_ROOM)?;
        io.write_block(place(&self.locations, next)?, &self.record)?;
        if !planted(Mistake::NoFlushAfterCommit) {
            io.flush()?;
        }

        Ok(next + 1)
    }
}

/// The number of a transaction and the time in its commit block.
struct Stamp {
    sequence: u32,
    now: Timestamp,
}

fn place(locations: &Locations, logical: u32) -> Result<u64, Cause> {
    locations.physical(logical).ok_or(NO_ROOM)
}
