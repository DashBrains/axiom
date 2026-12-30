//! Whole images of changed metadata blocks.

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::ops::Range;

use crate::journal::{MAX_IMAGES, MAX_TRANSACTION_IMAGES, zeroed};

use super::WriteError;

/// Blocks that one operation may change.
pub(super) const CREDITS: usize = 48;
const BUFFERS: usize = MAX_IMAGES + CREDITS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// Belongs to the operation that is under way.
    Operation,
    /// Belongs to the running transaction.
    Running,
    /// Lies in the log and waits for the next checkpoint.
    Committed,
}

#[derive(Clone, Copy)]
struct Slot {
    block: u64,
    state: State,
}

/// The operation needs more blocks than its credits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Full;

impl From<Full> for WriteError {
    fn from(_: Full) -> Self {
        Self::TooLarge
    }
}

/// The changed blocks of the running operation, the running transaction, and
/// the log. A block has at most one image outside the operation, because a
/// checkpoint always starts with a commit.
pub(super) struct Changed {
    bytes: Vec<u8>,
    block_size: usize,
    slots: Vec<Option<Slot>>,
    /// The most blocks that one operation changed.
    #[cfg(test)]
    pub(super) largest: usize,
}

impl Changed {
    pub(super) fn allocate(block_size: usize) -> Result<Self, TryReserveError> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(BUFFERS)?;
        slots.resize(BUFFERS, None);

        Ok(Self {
            bytes: zeroed(BUFFERS * block_size)?,
            block_size,
            slots,
            #[cfg(test)]
            largest: 0,
        })
    }

    /// The newest image of a block.
    pub(super) fn get(&self, block: u64) -> Option<&[u8]> {
        let index = self
            .find(block, |state| state == State::Operation)
            .or_else(|| self.find(block, |state| state != State::Operation))?;

        self.image(index)
    }

    /// True if one of these blocks has an image.
    pub(super) fn holds(&self, blocks: &Range<u64>) -> bool {
        self.position(|slot| blocks.contains(&slot.block)).is_some()
    }

    /// Adds a block to the operation. A block that is not there yet starts
    /// with the bytes of `current`.
    pub(super) fn change(&mut self, block: u64, current: &[u8]) -> Result<&mut [u8], Full> {
        if let Some(index) = self.find(block, |state| state == State::Operation) {
            return self.image_mut(index).ok_or(Full);
        }

        let image = self.add(block)?;
        image.copy_from_slice(current);

        Ok(image)
    }

    /// Adds a block to the operation that has no content yet. It starts with
    /// zeros.
    pub(super) fn create(&mut self, block: u64) -> Result<&mut [u8], Full> {
        let image = match self.find(block, |state| state == State::Operation) {
            Some(index) => self.image_mut(index).ok_or(Full)?,
            None => self.add(block)?,
        };
        image.fill(0);

        Ok(image)
    }

    fn add(&mut self, block: u64) -> Result<&mut [u8], Full> {
        if self.count(State::Operation) == CREDITS {
            return Err(Full);
        }

        let index = self.slots.iter().position(Option::is_none).ok_or(Full)?;
        *self.slots.get_mut(index).ok_or(Full)? = Some(Slot {
            block,
            state: State::Operation,
        });

        self.image_mut(index).ok_or(Full)
    }

    /// Adds an image of the log before its replay. Returns `None` if there are
    /// too many.
    pub(super) fn restore(&mut self, block: u64, bytes: &[u8]) -> Option<()> {
        let index = self.slots.iter().position(Option::is_none)?;
        self.image_mut(index)?.copy_from_slice(bytes);
        *self.slots.get_mut(index)? = Some(Slot {
            block,
            state: State::Committed,
        });

        Some(())
    }

    /// Moves the operation's blocks to the running transaction.
    pub(super) fn join(&mut self) {
        #[cfg(test)]
        {
            self.largest = self.largest.max(self.count(State::Operation));
        }
        while let Some(index) = self.position(|slot| slot.state == State::Operation) {
            let Some(Some(slot)) = self.slots.get(index).copied() else {
                return;
            };
            if let Some(older) = self.find(slot.block, |state| state != State::Operation) {
                self.free(older);
            }
            self.set(index, State::Running);
        }
    }

    /// Drops the operation's blocks, and names each.
    pub(super) fn drop_operation(&mut self, mut dropped: impl FnMut(u64)) {
        while let Some(index) = self.position(|slot| slot.state == State::Operation) {
            if let Some(Some(slot)) = self.slots.get(index) {
                dropped(slot.block);
            }
            self.free(index);
        }
    }

    /// The number of blocks in the running transaction.
    pub(super) fn running(&self) -> usize {
        self.count(State::Running)
    }

    /// The blocks of the transaction and of the log.
    pub(super) fn waiting(&self) -> usize {
        self.count(State::Running) + self.count(State::Committed)
    }

    /// True if the running transaction has room for another operation.
    pub(super) fn transaction_has_room(&self) -> bool {
        self.running() + CREDITS <= MAX_TRANSACTION_IMAGES as usize
    }

    /// True if another operation fits in memory without a checkpoint.
    pub(super) fn memory_has_room(&self) -> bool {
        self.waiting() + CREDITS <= MAX_IMAGES
    }

    /// The running block after `previous`, in rising order.
    pub(super) fn next_running(&mut self, previous: Option<u64>) -> Option<(u64, &mut [u8])> {
        self.next(previous, |state| state == State::Running)
    }

    /// The block of the transaction or the log after `previous`, in rising
    /// order.
    pub(super) fn next_waiting(&mut self, previous: Option<u64>) -> Option<(u64, &mut [u8])> {
        self.next(previous, |state| state != State::Operation)
    }

    pub(super) fn mark_committed(&mut self) {
        while let Some(index) = self.position(|slot| slot.state == State::Running) {
            self.set(index, State::Committed);
        }
    }

    /// Forgets the blocks that are home now.
    pub(super) fn clear(&mut self) {
        self.slots.fill(None);
    }

    fn next(
        &mut self,
        previous: Option<u64>,
        wanted: impl Fn(State) -> bool,
    ) -> Option<(u64, &mut [u8])> {
        let (index, block) = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.map(|slot| (index, slot)))
            .filter(|(_, slot)| wanted(slot.state) && previous.is_none_or(|p| slot.block > p))
            .map(|(index, slot)| (index, slot.block))
            .min_by_key(|&(_, block)| block)?;

        Some((block, self.image_mut(index)?))
    }

    fn find(&self, block: u64, wanted: impl Fn(State) -> bool) -> Option<usize> {
        self.position(|slot| slot.block == block && wanted(slot.state))
    }

    fn position(&self, wanted: impl Fn(Slot) -> bool) -> Option<usize> {
        self.slots.iter().position(|slot| slot.is_some_and(&wanted))
    }

    fn count(&self, state: State) -> usize {
        self.slots
            .iter()
            .flatten()
            .filter(|slot| slot.state == state)
            .count()
    }

    fn set(&mut self, index: usize, state: State) {
        if let Some(Some(slot)) = self.slots.get_mut(index) {
            slot.state = state;
        }
    }

    fn free(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index) {
            *slot = None;
        }
    }

    fn image(&self, index: usize) -> Option<&[u8]> {
        self.bytes
            .get(index * self.block_size..)?
            .get(..self.block_size)
    }

    fn image_mut(&mut self, index: usize) -> Option<&mut [u8]> {
        self.bytes
            .get_mut(index * self.block_size..)?
            .get_mut(..self.block_size)
    }
}
