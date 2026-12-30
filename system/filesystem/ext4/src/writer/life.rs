//! The states between a mount and an unmount: commits, checkpoints, and the
//! flags in the superblock.

use crate::cache::Cache;
use crate::journal::{Plan, Refusal};
use crate::mistake::{Mistake, planted};
use crate::volume::{ROOT, next_mount};
use crate::{Corruption, InodeNumber, Kind, Timestamp, Volume};

use super::device::{BlockWrite, Io, Live, Memory};
use super::edit::{DAMAGED_SUPERBLOCK, SuperblockError};
use super::free::RESIZE;
use super::log::{Log, NewLog, OnDisk, Start};
use super::metadata::check_time;
use super::orphans::{Listing, Orphans};
use super::scan::Scans;
use super::space::Space;
use super::superblock::{Change, InUse};
use super::{Cause, OpenError, UnmountError, WritableVolume, WriteError};

/// Images of the log that one step of a mount writes home.
const IMAGES_PER_STEP: usize = 64;

/// What an unmount leaves on the disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unmounted<D> {
    Clean(D),
    /// Every change is home, but files still wait to be shortened or removed.
    /// The volume keeps its flags, and the next mount for writing finishes
    /// them.
    OrphansLeft {
        device: D,
        orphans: usize,
    },
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Allocates the memory, and checks the root directory as it will be after
    /// the replay. Writes nothing. The caller passes the listing to
    /// [`Self::read_orphans`].
    pub(super) fn assemble(io: Io<D>, plan: Plan) -> Result<(Self, Listing), OpenError> {
        let geometry = &plan.sb.geometry;
        let mut memory = Memory::allocate(geometry.block_bytes()).map_err(Refusal::from)?;
        for image in plan.images {
            memory
                .changed
                .restore(image.block, &image.bytes)
                .ok_or(Refusal::Log)?;
        }
        let space = Space::allocate(plan.groups, geometry).map_err(Refusal::from)?;
        let (orphans, listing) =
            Orphans::allocate(plan.orphans, geometry.block_size).map_err(Refusal::from)?;
        let scans = Scans::allocate().map_err(Refusal::from)?;
        let mount = next_mount().map_err(|_| Refusal::OutOfMemory)?;
        let log = Log::new(
            OnDisk {
                locations: plan.locations,
                identity: plan.identity,
                header: plan.header,
                length: plan.length,
            },
            memory.record,
        )?;
        let mut reader = Volume {
            device: Live {
                io,
                changed: memory.changed,
            },
            sb: plan.sb,
            mount,
            cache: Cache::for_changes(memory.reader, memory.read),
        };

        let damaged = |number: InodeNumber| Cause::Corrupted(Corruption::Inode(number.0));
        let root = reader
            .inode(ROOT)
            .map_err(|error| Cause::of_read(error, damaged(ROOT)))?;
        if root.metadata.kind != Kind::Directory {
            return Err(Cause::Corrupted(root.corrupt()).into());
        }

        let resize = reader
            .resize_block()
            .map_err(|error| Cause::of_read(error, damaged(RESIZE)))?;

        let volume = Self {
            root: root.id,
            reader,
            log,
            space,
            orphans,
            per_flex: plan.profile.per_flex,
            reserved_blocks: plan.profile.reserved_blocks,
            new_extra: plan.profile.new_extra,
            resize,
            scans,
            data_waits: false,
            tail_waits: false,
            old_tail: None,
            scratch: memory.scratch,
            #[cfg(test)]
            most_visits: 0,
            #[cfg(test)]
            near: None,
        };

        Ok((volume, listing))
    }

    /// Writes the next images of the log home, after this block. Returns the
    /// last one, or `None` once all are durable.
    pub(super) fn replay(&mut self, after: Option<u64>) -> Result<Option<u64>, Cause> {
        let Live { io, changed } = &mut self.reader.device;
        let mut last = after;
        for _ in 0..IMAGES_PER_STEP {
            let Some((block, image)) = changed.next_waiting(last) else {
                io.flush()?;
                changed.clear();
                return Ok(None);
            };
            io.write_block(block, image)?;
            last = Some(block);
        }

        Ok(last)
    }

    /// Mounts a clean volume. Sets the flags only while a copy of the new
    /// superblock is in the log.
    pub(super) fn start(&mut self, new: NewLog, now: Timestamp) -> Result<(), Cause> {
        let (id, sequence) = (new.id, new.sequence);
        self.log.replace(&mut self.reader.device.io, new)?;
        self.write_flags(InUse::Yes, now)?;

        self.log.replace(
            &mut self.reader.device.io,
            NewLog {
                id,
                start: Start::First,
                sequence,
            },
        )
    }

    /// Goes on after a replay. Until the header is durable, the same replay
    /// can be repeated.
    pub(super) fn resume(&mut self, new: NewLog, now: Timestamp) -> Result<(), Cause> {
        if planted(Mistake::WorkAtStartZero) && self.log.starts_with_nothing() {
            self.log.go_on(new.sequence);
        } else {
            self.log.replace(&mut self.reader.device.io, new)?;
        }

        self.change_superblock(Change::Totals(self.space.totals()))?;

        self.commit(now)
    }

    /// Makes the running transaction durable. Empties the log if the next
    /// transaction may not fit.
    pub(super) fn commit(&mut self, now: Timestamp) -> Result<(), Cause> {
        self.commit_running(now)?;
        if self.log.has_room() {
            return Ok(());
        }

        self.checkpoint()
    }

    /// Makes the running transaction durable, if there is one.
    fn commit_running(&mut self, now: Timestamp) -> Result<(), Cause> {
        // Axiom's recovery refuses a commit block without images.
        if self.reader.device.changed.running() == 0 {
            // A shortening always has an image.
            self.tail_waits = false;
            return Ok(());
        }

        self.log.commit(&mut self.reader.device, now)?;
        self.reader.device.changed.mark_committed();
        self.space.committed();
        self.data_waits = false;
        self.tail_waits = false;

        Ok(())
    }

    /// Writes the blocks of the log home and empties the log. The caller has
    /// committed the running transaction.
    pub(super) fn checkpoint(&mut self) -> Result<(), Cause> {
        debug_assert_eq!(self.reader.device.changed.running(), 0);
        if planted(Mistake::EmptyLogFirst) {
            self.log.empty(&mut self.reader.device.io, Start::First)?;
            self.write_home()?;
        } else {
            self.write_home()?;
            self.log.empty(&mut self.reader.device.io, Start::First)?;
        }
        self.reader.device.changed.clear();
        self.space.emptied();

        Ok(())
    }

    /// Commits what was valid, together with the mark for damage. The caller
    /// gets the damage as the error of its call, unless the device fails too.
    /// Then the log may have neither.
    pub(super) fn record_damage(&mut self, cause: Cause, now: Timestamp) -> Result<(), WriteError> {
        let saved = self
            .change_superblock(Change::Errors)
            .and_then(|()| self.commit(now));
        self.reader.device.io.freeze(cause);
        if saved == Err(Cause::Device) {
            return Err(WriteError::Device);
        }

        Ok(())
    }

    /// Writes everything home. Marks the volume as clean if no file waits.
    ///
    /// # Errors
    ///
    /// Returns the device with the error. The next mount for writing recovers
    /// the volume. A frozen volume always fails.
    pub fn unmount(mut self, now: Timestamp) -> Result<Unmounted<D>, UnmountError<D>> {
        let result = self.finish(now);
        let device = self.reader.device.io.into_device();

        match result {
            Ok(0) => Ok(Unmounted::Clean(device)),
            Ok(orphans) => Ok(Unmounted::OrphansLeft { device, orphans }),
            Err(error) => Err(UnmountError { device, error }),
        }
    }

    /// Returns the number of files that still wait.
    fn finish(&mut self, now: Timestamp) -> Result<usize, WriteError> {
        if let Some(cause) = self.reader.device.io.frozen() {
            return Err(WriteError::ReadOnly(cause));
        }
        check_time(now)?;

        self.commit_running(now)?;
        self.write_home()?;
        let orphans = self.orphans.len();
        if orphans > 0 && !planted(Mistake::ClearFlagsWithOrphans) {
            self.log.empty(&mut self.reader.device.io, Start::First)?;
            return Ok(orphans);
        }

        self.log.empty(&mut self.reader.device.io, Start::Nothing)?;
        self.reader.device.changed.clear();
        self.write_flags(InUse::No, now)?;

        Ok(0)
    }

    /// Logs the superblock with new flags, then writes it home.
    fn write_flags(&mut self, in_use: InUse, now: Timestamp) -> Result<(), Cause> {
        self.change_superblock(Change::InUse(in_use, self.space.totals()))?;
        if !planted(Mistake::SuperblockWithoutCopy) {
            self.log.commit_flags(&mut self.reader.device, now)?;
        }
        self.write_home()?;
        self.reader.device.changed.clear();

        Ok(())
    }

    fn write_home(&mut self) -> Result<(), Cause> {
        let Live { io, changed } = &mut self.reader.device;
        let mut last = None;
        while let Some((block, image)) = changed.next_waiting(last) {
            io.write_block(block, image)?;
            last = Some(block);
        }
        if planted(Mistake::NoFlushAfterHomes) {
            return Ok(());
        }

        io.flush()
    }

    /// Adds a new superblock to the running transaction, if it differs.
    fn change_superblock(&mut self, change: Change) -> Result<(), Cause> {
        self.reader
            .edit_superblock(change)
            .map_err(|error| match error {
                SuperblockError::Cause(cause) => cause,
                // No operation is under way, so one block always fits.
                SuperblockError::Full => DAMAGED_SUPERBLOCK,
            })?;
        self.reader.device.changed.join();

        Ok(())
    }
}
