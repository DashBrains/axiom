//! Files that wait to be shortened or removed, in memory and on the disk. A
//! mount after a power cut finishes them.
//! Format sources: "Orphan file" and "Index Nodes", Linux ext4 documentation,
//! read 2026-12-29.

use alloc::collections::TryReserveError;
use alloc::vec::{self, Vec};

use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::checksum::InodeSeed;
use crate::disk_bytes::Bytes;
use crate::inode::Names;
use crate::journal::{
    FoundOrphans, Locations, MAX_ORPHANS, ORPHAN_MAGIC, OrphanEntry, OrphanPlaces, VISITS,
};
use crate::mistake::{Mistake, planted};
use crate::volume::InodeQuery;
use crate::{Corruption, Inode, InodeNumber, Kind};

use super::device::BlockWrite;
use super::edit::{Edit, RecordEdit, put};
use super::free::Work;
use super::metadata::check_content_change;
use super::superblock::Change;
use super::{Cause, WritableVolume, WriteError};

/// Visits that reading one inode takes at most.
const INODE_VISITS: usize = 4;
/// Places that files in use cannot take. Others can still be removed then.
const RESERVED: usize = 16;
/// The words of a map with one bit for each place.
const MAP: usize = MAX_ORPHANS / 64;

/// Whether anybody has a file open when its last name goes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Usage {
    InUse,
    Unused,
}

/// Why a file waits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Reason {
    /// Blocks behind its new end are not free yet.
    Shortening,
    /// Its last name is gone.
    NoName(Usage),
}

/// One file that waits. It has one entry on the disk until neither reason
/// holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Orphan {
    inode: u32,
    /// In the orphan file.
    place: u32,
    shortening: bool,
    nameless: Option<Usage>,
}

impl Orphan {
    fn add(&mut self, reason: Reason) {
        match reason {
            Reason::Shortening => self.shortening = true,
            Reason::NoName(usage) => self.nameless = Some(usage),
        }
    }

    pub(super) fn is_nameless(&self) -> bool {
        self.nameless.is_some()
    }

    pub(super) fn is_shortening(&self) -> bool {
        self.shortening
    }

    pub(super) fn number(&self) -> InodeNumber {
        InodeNumber(self.inode)
    }
}

/// Where the entries lie on the disk.
enum Form {
    /// The superblock names the first inode, and each inode the next.
    List,
    File(OrphanFile),
}

struct OrphanFile {
    number: u32,
    seed: InodeSeed,
    locations: Locations,
    /// Places in one block.
    per_block: u32,
}

/// A new entry of the orphan file. Inode 0 makes the place free.
struct Entry {
    place: u32,
    inode: u32,
}

/// What the running operation does with the orphans.
#[derive(Clone, Copy)]
enum Step {
    Add(Orphan),
    Set(usize, Orphan),
    Remove(usize),
}

pub(super) struct Orphans {
    form: Form,
    /// In the order of the list, but the last one here is the first there. So
    /// the entry before another one on the disk follows it here.
    entries: Vec<Orphan>,
    capacity: usize,
    operation: Option<Step>,
}

/// The entries that a mount found and has not checked yet.
pub(super) enum Listing {
    /// The next inode of the list, or 0.
    List(u32),
    File(vec::IntoIter<OrphanEntry>),
}

impl Orphans {
    pub(super) fn allocate(
        found: FoundOrphans,
        block_size: u32,
    ) -> Result<(Self, Listing), TryReserveError> {
        // The last 8 bytes of a block are its tail.
        let per_block = (block_size - 8) / 4;
        let (form, capacity, listing) = match found {
            FoundOrphans::List(first) => (Form::List, MAX_ORPHANS, Listing::List(first)),
            FoundOrphans::File(file) => {
                let OrphanPlaces {
                    number,
                    seed,
                    locations,
                    entries,
                } = file;
                let places = locations.blocks().saturating_mul(u64::from(per_block));
                let capacity = usize::try_from(places).map_or(MAX_ORPHANS, |n| n.min(MAX_ORPHANS));
                let file = OrphanFile {
                    number,
                    seed,
                    locations,
                    per_block,
                };
                (
                    Form::File(file),
                    capacity,
                    Listing::File(entries.into_iter()),
                )
            }
        };
        let mut entries = Vec::new();
        entries.try_reserve_exact(capacity)?;
        let orphans = Self {
            form,
            entries,
            capacity,
            operation: None,
        };

        Ok((orphans, listing))
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Lowers the capacity below what the test volumes have inodes for.
    #[cfg(test)]
    pub(super) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
    }

    /// The orphan whose removal changes the fewest blocks.
    pub(super) fn first(&self) -> Option<Orphan> {
        self.entries.last().copied()
    }

    pub(super) fn get(&self, number: InodeNumber) -> Option<Orphan> {
        self.find(number).map(|(_, orphan)| orphan)
    }

    /// The blocks of the orphan file.
    pub(super) fn locations(&self) -> Option<&Locations> {
        match &self.form {
            Form::List => None,
            Form::File(file) => Some(&file.locations),
        }
    }

    pub(super) fn join(&mut self) {
        match self.operation.take() {
            None => {}
            Some(Step::Add(orphan)) => self.entries.push(orphan),
            Some(Step::Set(index, orphan)) => {
                if let Some(entry) = self.entries.get_mut(index) {
                    *entry = orphan;
                }
            }
            Some(Step::Remove(index)) => {
                self.entries.remove(index);
            }
        }
    }

    pub(super) fn drop_operation(&mut self) {
        self.operation = None;
    }

    fn find(&self, number: InodeNumber) -> Option<(usize, Orphan)> {
        self.entries
            .iter()
            .position(|orphan| orphan.inode == number.0)
            .and_then(|index| Some((index, *self.entries.get(index)?)))
    }

    /// Whether a file may wait for this reason too. One place always stays for
    /// a file that nobody uses, so that space can be freed.
    fn admit(&self, known: Option<Orphan>, reason: Reason) -> Result<(), WriteError> {
        let in_use = |orphan: &&Orphan| orphan.nameless == Some(Usage::InUse);
        if reason == Reason::NoName(Usage::InUse)
            && self.entries.iter().filter(in_use).count() + RESERVED >= self.capacity
        {
            return Err(WriteError::TooManyOrphans);
        }
        let limit = match reason {
            Reason::NoName(Usage::Unused) => self.capacity,
            Reason::NoName(Usage::InUse) | Reason::Shortening => self.capacity - 1,
        };
        if known.is_none() && self.entries.len() >= limit {
            return Err(WriteError::TooManyOrphans);
        }

        Ok(())
    }

    /// The lowest place of the orphan file that is free.
    fn free_place(&self) -> Option<u32> {
        let mut used = [0_u64; MAP];
        for orphan in &self.entries {
            if let Some(word) = used.get_mut(orphan.place as usize / 64) {
                *word |= 1 << (orphan.place % 64);
            }
        }

        (0..)
            .step_by(64)
            .zip(used)
            .find(|&(_, word)| word != u64::MAX)
            .map(|(first, word)| first + word.trailing_ones())
    }
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Checks the next orphans that a mount found, before anything is written.
    /// Returns true after the last one. Only Axiom's own entries are read, so
    /// one that Axiom cannot have made is damage.
    pub(super) fn read_orphans(&mut self, listing: &mut Listing) -> Result<bool, Cause> {
        let block_size = self.reader.sb.geometry.block_size;
        for _ in 0..VISITS / INODE_VISITS {
            let next = match listing {
                Listing::List(0) => None,
                Listing::List(inode) => Some(OrphanEntry {
                    place: 0,
                    inode: *inode,
                }),
                Listing::File(entries) => entries.next(),
            };
            let Some(OrphanEntry { place, inode }) = next else {
                self.orphans.entries.reverse();
                return Ok(true);
            };

            let number = InodeNumber(inode);
            let damage = Cause::Corrupted(Corruption::Inode(inode));
            let orphans = &self.orphans;
            if orphans.len() == orphans.capacity || orphans.find(number).is_some() {
                return Err(damage);
            }
            let file = self
                .reader
                .query_inode(
                    InodeQuery {
                        number,
                        names: Names::Optional,
                    },
                    &mut Budget::new(),
                )
                .map_err(|error| Cause::of_read(error, damage))?;
            let nameless = file.is_nameless();
            if check_content_change(&file, block_size).is_err()
                || (!nameless && file.metadata.kind != Kind::File)
            {
                return Err(damage);
            }
            if let Listing::List(next) = listing {
                *next = file.next_orphan;
            }
            self.orphans.entries.push(Orphan {
                inode,
                place,
                shortening: !nameless,
                nameless: nameless.then_some(Usage::Unused),
            });
        }

        Ok(false)
    }

    /// Records in the operation that a file waits. It gets an entry on the
    /// disk if it has none.
    pub(super) fn add_orphan(
        &mut self,
        reason: Reason,
        work: &mut Work<'_>,
    ) -> Result<(), WriteError> {
        let number = work.inode.id.number;
        let known = self.orphans.find(number);
        self.orphans
            .admit(known.map(|(_, orphan)| orphan), reason)?;
        if let Some((index, mut orphan)) = known
            && !planted(Mistake::SecondOrphanEntry)
        {
            orphan.add(reason);
            self.orphans.operation = Some(Step::Set(index, orphan));
            return Ok(());
        }

        let mut orphan = Orphan {
            inode: number.0,
            place: 0,
            shortening: false,
            nameless: None,
        };
        orphan.add(reason);
        match self.orphans.form {
            Form::List => {
                let next = self.orphans.first().map_or(0, |orphan| orphan.inode);
                self.set_next_orphan(next, work)?;
                self.reader.edit_superblock(Change::FirstOrphan(number.0))?;
            }
            Form::File(_) => {
                orphan.place = self
                    .orphans
                    .free_place()
                    .ok_or(WriteError::TooManyOrphans)?;
                let entry = Entry {
                    place: orphan.place,
                    inode: number.0,
                };
                self.set_place(entry, work.budget)?;
            }
        }
        self.orphans.operation = Some(Step::Add(orphan));

        Ok(())
    }

    /// Records in the operation that the file no longer waits for its
    /// shortening. The entry stays if it has no name either.
    pub(super) fn end_shortening(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        if let Some((index, mut orphan)) = self.orphans.find(work.inode.id.number)
            && orphan.is_nameless()
        {
            orphan.shortening = false;
            self.orphans.operation = Some(Step::Set(index, orphan));
            return Ok(());
        }

        self.remove_orphan(work)
    }

    /// Takes the entry of a file from the disk.
    pub(super) fn remove_orphan(&mut self, work: &mut Work<'_>) -> Result<(), WriteError> {
        let number = work.inode.id.number;
        let Some((index, orphan)) = self.orphans.find(number) else {
            return Ok(());
        };
        match self.orphans.form {
            Form::List => {
                let neighbor = |index: Option<usize>| {
                    index
                        .and_then(|index| self.orphans.entries.get(index))
                        .map(|orphan| orphan.inode)
                };
                let next = neighbor(index.checked_sub(1)).unwrap_or(0);
                match neighbor(Some(index + 1)) {
                    Some(before) => {
                        let before = self.orphan_inode(InodeNumber(before), work.budget)?;
                        self.set_next_orphan(
                            next,
                            &mut Work {
                                inode: &before,
                                budget: &mut *work.budget,
                            },
                        )?;
                    }
                    None => self.reader.edit_superblock(Change::FirstOrphan(next))?,
                }
                self.set_next_orphan(0, work)?;
            }
            Form::File(_) => {
                let entry = Entry {
                    place: orphan.place,
                    inode: 0,
                };
                self.set_place(entry, work.budget)?;
            }
        }
        self.orphans.operation = Some(Step::Remove(index));

        Ok(())
    }

    /// Reads a file that waits. It must exist.
    pub(super) fn orphan_inode(
        &mut self,
        number: InodeNumber,
        budget: &mut Budget,
    ) -> Result<Inode, WriteError> {
        let query = InodeQuery {
            number,
            names: Names::Optional,
        };
        let missing = Cause::Corrupted(Corruption::Inode(number.0));

        self.reader
            .query_inode(query, budget)
            .map_err(|error| Cause::of_read(error, missing).into())
    }

    fn set_next_orphan(&mut self, next: u32, work: &mut Work<'_>) -> Result<(), WriteError> {
        self.reader.edit_inode(RecordEdit {
            inode: work.inode,
            apply: |record: &mut [u8]| put(record, 0x14, next.to_le_bytes()),
            budget: work.budget,
        })
    }

    /// Writes an entry of the orphan file.
    fn set_place(&mut self, entry: Entry, budget: &mut Budget) -> Result<(), WriteError> {
        let Entry { place, inode } = entry;
        let Form::File(file) = &self.orphans.form else {
            return Ok(());
        };
        let damage = Corruption::Inode(file.number);
        let physical = file
            .locations
            .physical(place / file.per_block)
            .ok_or(WriteError::Corrupted(damage))?;
        let seed = file.seed;
        let sum =
            |bytes: &[u8]| Some(seed.orphan_block(physical, bytes.split_last_chunk::<8>()?.0));
        let at = (place % file.per_block) as usize * 4;
        let image = self.reader.edit(Edit {
            block: Block {
                physical,
                kind: BlockKind::OrphanFile,
            },
            valid: |bytes: &[u8]| {
                let tail = bytes.split_last_chunk::<8>().map(|(_, tail)| Bytes(tail));
                tail.is_some_and(|tail| {
                    tail.u32(0) == Some(ORPHAN_MAGIC) && tail.u32(4) == sum(bytes)
                })
            },
            damage,
            budget,
        })?;

        put(image, at, inode.to_le_bytes())
            .and_then(|()| {
                if planted(Mistake::NoOrphanChecksum) {
                    return Some(());
                }
                let sum = sum(image)?;
                let end = image.len().checked_sub(4)?;
                put(image, end, sum.to_le_bytes())
            })
            .ok_or(WriteError::Corrupted(damage))
    }
}
