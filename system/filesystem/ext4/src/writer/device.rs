use crate::cache::{MOST_READ, MOUNT_BYTES};
use crate::mistake::{Mistake, planted};
use crate::{BlockRead, DeviceError};

use super::Cause;
use super::changed::Changed;

/// How a device keeps completed writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Persistence {
    /// A successful flush makes every completed write durable.
    Flush,
    /// Completed writes are durable, and `flush` succeeds.
    WriteThrough,
    /// Nothing promises that a completed write survives a power cut.
    Unknown,
    ReadOnly,
}

/// A device that an ext4 volume can write to.
///
/// After a power cut each sector of 512 bytes of an unflushed write holds its
/// old or its new bytes, and no other sector changes. After an error and a
/// reset, no old write arrives later.
pub trait BlockWrite: BlockRead {
    /// Writes one or more whole filesystem blocks in a row, at most 32 KiB.
    ///
    /// # Errors
    ///
    /// Returns `DeviceError` if any part may be missing.
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError>;

    /// Makes every completed write durable.
    ///
    /// # Errors
    ///
    /// Returns `DeviceError` if any earlier write may not be durable.
    fn flush(&mut self) -> Result<(), DeviceError>;

    /// True from the moment that an earlier completed write may be lost, and
    /// for as long as the adapter lives. The next mount needs a new one.
    fn writes_lost(&self) -> bool;

    fn persistence(&self) -> Persistence;
}

/// The only way to the device while a volume is writable. It notices lost
/// writes after every request and repeats none.
pub(super) struct Io<D> {
    device: D,
    block_size: u64,
    unflushed: bool,
    frozen: Option<Cause>,
    /// A write or a flush failed, or the device lost writes.
    uncertain: bool,
}

impl<D: BlockWrite> Io<D> {
    pub(super) fn new(device: D) -> Self {
        Self {
            device,
            block_size: 0,
            // What an earlier user wrote may not be durable yet.
            unflushed: true,
            frozen: None,
            uncertain: false,
        }
    }

    pub(super) fn set_block_size(&mut self, bytes: u32) {
        self.block_size = u64::from(bytes);
    }

    pub(super) fn into_device(self) -> D {
        self.device
    }

    pub(super) fn frozen(&self) -> Option<Cause> {
        self.frozen
    }

    /// Keeps the first cause.
    pub(super) fn freeze(&mut self, cause: Cause) {
        self.frozen.get_or_insert(cause);
    }

    /// Fails once an earlier write may be lost. File data has no copy in memory,
    /// so a read could return old bytes.
    pub(super) fn check_data(&self) -> Result<(), Cause> {
        if (self.uncertain || self.lost()) && !planted(Mistake::ReadLostData) {
            return Err(Cause::Device);
        }

        Ok(())
    }

    /// Writes one block, or several in a row.
    pub(super) fn write_block(&mut self, block: u64, bytes: &[u8]) -> Result<(), Cause> {
        if let Some(cause) = self.frozen {
            return Err(cause);
        }

        self.unflushed = true;
        let offset = block.checked_mul(self.block_size).ok_or(Cause::Device)?;
        let written = self.device.write(offset, bytes);

        self.settle(written)
    }

    /// Flushes if anything was written since the last flush.
    pub(super) fn flush(&mut self) -> Result<(), Cause> {
        if let Some(cause) = self.frozen {
            return Err(cause);
        }
        if !self.unflushed {
            return Ok(());
        }

        let mut flushed = self.device.flush();
        if flushed.is_err() && planted(Mistake::RetryFlush) {
            flushed = self.device.flush();
            if flushed.is_ok() {
                self.unflushed = false;
                return Ok(());
            }
        }
        self.settle(flushed)?;
        self.unflushed = false;

        Ok(())
    }

    /// Freezes the volume after a failed write or flush, and after any request
    /// that lost earlier writes.
    fn settle(&mut self, result: Result<(), DeviceError>) -> Result<(), Cause> {
        if result.is_err() || self.lost() {
            self.uncertain = true;
            self.freeze(Cause::Device);
            return Err(Cause::Device);
        }

        Ok(())
    }

    fn lost(&self) -> bool {
        self.device.writes_lost() && !planted(Mistake::IgnoreLostWrites)
    }
}

impl<D: BlockWrite> BlockRead for Io<D> {
    fn size(&self) -> u64 {
        self.device.size()
    }

    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let read = self.device.read(offset, buffer);
        // A frozen volume knows about its losses, and its reads go on.
        if self.frozen.is_none() && self.lost() {
            self.freeze(Cause::Device);
            return Err(DeviceError);
        }

        read
    }
}

/// The volume as the reader sees it: changed blocks come from memory.
pub(super) struct Live<D> {
    pub(super) io: Io<D>,
    pub(super) changed: Changed,
}

impl<D: BlockWrite> BlockRead for Live<D> {
    fn size(&self) -> u64 {
        self.io.size()
    }

    /// Reads one filesystem block, as the mounted reader does.
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        debug_assert_eq!(buffer.len() as u64, self.io.block_size);
        let block = offset.checked_div(self.io.block_size).ok_or(DeviceError)?;
        if let Some(bytes) = self.changed.get(block) {
            buffer.copy_from_slice(bytes);
            return Ok(());
        }

        self.io.read(offset, buffer)
    }
}

/// The memory of one writable volume, allocated before its first use.
pub(super) struct Memory {
    pub(super) changed: Changed,
    pub(super) reader: alloc::vec::Vec<u8>,
    /// For the blocks that one operation reads as metadata.
    pub(super) read: alloc::vec::Vec<u64>,
    /// One block for the records of the log.
    pub(super) record: alloc::vec::Vec<u8>,
    /// One block for a bitmap, a node, or a block of a file.
    pub(super) scratch: alloc::vec::Vec<u8>,
}

impl Memory {
    pub(super) fn allocate(block_size: usize) -> Result<Self, alloc::collections::TryReserveError> {
        let mut read = alloc::vec::Vec::new();
        read.try_reserve_exact(MOST_READ)?;

        Ok(Self {
            changed: Changed::allocate(block_size)?,
            read,
            reader: crate::journal::zeroed(MOUNT_BYTES)?,
            record: crate::journal::zeroed(block_size)?,
            scratch: crate::journal::zeroed(block_size)?,
        })
    }
}
