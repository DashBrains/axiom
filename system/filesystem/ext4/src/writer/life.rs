//! The states between a mount and an unmount: commits, checkpoints, and the
//! flags in the superblock.

use crate::cache::Cache;
use crate::journal::{Plan, Refusal, superblock_in};
use crate::mistake::{Mistake, planted};
use crate::superblock::SUPERBLOCK_BYTES;
use crate::volume::{ROOT, next_mount};
use crate::{BlockRead, Corruption, Error, Kind, SuperblockField, Timestamp, Volume};

use super::device::{BlockWrite, Io, Live, Memory};
use super::log::{Log, NewLog, OnDisk, Start};
use super::metadata::check_time;
use super::superblock::{Change, InUse};
use super::{Cause, OpenError, UnmountError, WritableVolume, WriteError};

/// Images of the log that one step of a mount writes home.
const IMAGES_PER_STEP: usize = 64;

const DAMAGED_SUPERBLOCK: Cause =
    Cause::Corrupted(Corruption::Superblock(SuperblockField::Checksum));

impl<D: BlockWrite> WritableVolume<D> {
    /// Allocates the memory, and checks the root directory as it will be after
    /// the replay. Writes nothing.
    pub(super) fn assemble(io: Io<D>, plan: Plan) -> Result<Self, OpenError> {
        let geometry = &plan.sb.geometry;
        let mut memory = Memory::allocate(geometry.block_bytes()).map_err(Refusal::from)?;
        for image in plan.images {
            memory
                .changed
                .restore(image.block, &image.bytes)
                .ok_or(Refusal::Log)?;
        }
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
            cache: Cache::new(memory.reader),
        };

        let root = reader.inode(ROOT).map_err(root_cause)?;
        if root.metadata.kind != Kind::Directory {
            return Err(Cause::Corrupted(root.corrupt()).into());
        }

        Ok(Self {
            root: root.id,
            reader,
            log,
            groups: plan.groups,
            data_waits: false,
        })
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

        self.change_superblock(Change::Totals(self.totals()))?;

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
            return Ok(());
        }

        self.log.commit(&mut self.reader.device, now)?;
        self.reader.device.changed.mark_committed();
        self.data_waits = false;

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

    /// Writes everything home and marks the volume as clean.
    ///
    /// # Errors
    ///
    /// Returns the device with the error. The next mount for writing recovers
    /// the volume. A frozen volume always fails.
    pub(crate) fn unmount(mut self, now: Timestamp) -> Result<D, UnmountError<D>> {
        let result = self.finish(now);
        let device = self.reader.device.io.into_device();

        match result {
            Ok(()) => Ok(device),
            Err(error) => Err(UnmountError { device, error }),
        }
    }

    fn finish(&mut self, now: Timestamp) -> Result<(), WriteError> {
        if let Some(cause) = self.reader.device.io.frozen() {
            return Err(WriteError::ReadOnly(cause));
        }
        check_time(now)?;

        self.commit_running(now)?;
        self.write_home()?;
        self.log.empty(&mut self.reader.device.io, Start::Nothing)?;
        self.reader.device.changed.clear();
        self.write_flags(InUse::No, now)?;

        Ok(())
    }

    /// Logs the superblock with new flags, then writes it home.
    fn write_flags(&mut self, in_use: InUse, now: Timestamp) -> Result<(), Cause> {
        self.change_superblock(Change::InUse(in_use, self.totals()))?;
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
        let Volume {
            cache, device, sb, ..
        } = &mut self.reader;
        let geometry = &sb.geometry;
        let size = geometry.block_bytes();
        let current = cache.spare(size).map_err(|_| Cause::Device)?;
        device
            .read(
                geometry.first_data_block * u64::from(geometry.block_size),
                current,
            )
            .map_err(|_| Cause::Device)?;
        let home = superblock_in(current, geometry).map_err(|_| DAMAGED_SUPERBLOCK)?;
        if !home.checksum_matches() {
            return Err(DAMAGED_SUPERBLOCK);
        }
        if change.is_done(&home) {
            return Ok(());
        }

        let block = device
            .changed
            .change(geometry.first_data_block, current)
            .map_err(|_| DAMAGED_SUPERBLOCK)?;
        let offset = if size == SUPERBLOCK_BYTES {
            0
        } else {
            SUPERBLOCK_BYTES
        };
        let record = block
            .get_mut(offset..)
            .and_then(<[u8]>::first_chunk_mut)
            .ok_or(DAMAGED_SUPERBLOCK)?;
        change.apply(record);
        device.changed.join();

        Ok(())
    }
}

fn root_cause(error: Error) -> Cause {
    if error == Error::Device {
        return Cause::Device;
    }
    if let Error::Corrupted(corruption) = error {
        return Cause::Corrupted(corruption);
    }

    Cause::Corrupted(Corruption::Inode(ROOT.0))
}
