use alloc::vec::Vec;

use crate::{BlockRead, Error, InodeId};

const SLOTS: usize = 16;
const SLOT_BYTES: usize = 4096;
pub(crate) const MOUNT_BYTES: usize = (SLOTS + 1) * SLOT_BYTES;
const VISITS: u8 = 64;

pub(crate) struct Budget(u8);

impl Budget {
    pub(crate) fn new() -> Self {
        Self(VISITS)
    }

    pub(crate) fn fits(&self, cost: u8) -> bool {
        self.0 >= cost
    }

    fn visit(&mut self) -> Result<(), Error> {
        // Callers reserve each unit's largest cost before making a visit.
        self.0 = self.0.checked_sub(1).ok_or(Error::InvalidPosition)?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Descriptor,
    InodeBitmap(u32),
    InodeTable,
    Extent(InodeId),
    Directory(InodeId, u64),
    Attribute,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) physical: u64,
    pub(crate) kind: Kind,
}

#[derive(Clone, Copy)]
pub(crate) struct Slot(usize);

#[derive(Clone, Copy)]
struct Record {
    key: Block,
    checked: bool,
}

pub(crate) struct Cache {
    bytes: Vec<u8>,
    slots: [Option<Record>; SLOTS],
    order: [usize; SLOTS],
}

pub(crate) struct Request<'a> {
    pub(crate) block: Block,
    pub(crate) block_bytes: usize,
    pub(crate) budget: &'a mut Budget,
}

impl Cache {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            slots: [None; SLOTS],
            order: core::array::from_fn(|index| index),
        }
    }

    pub(crate) fn visit(
        &mut self,
        device: &mut impl BlockRead,
        request: Request<'_>,
    ) -> Result<Slot, Error> {
        request.budget.visit()?;
        let block = request.block;
        let hit = self.order.iter().position(|&index| {
            self.slots.get(index).is_some_and(|slot| {
                slot.is_some_and(|record| record.checked && record.key == block)
            })
        });
        let order_index = hit.unwrap_or(SLOTS - 1);
        let index = *self.order.get(order_index).ok_or(Error::Device)?;
        self.order
            .get_mut(..=order_index)
            .ok_or(Error::Device)?
            .rotate_right(1);
        let slot = Slot(index);
        if hit.is_none() {
            *self.slots.get_mut(index).ok_or(Error::Device)? = None;
            let size = request.block_bytes;
            let offset = block
                .physical
                .checked_mul(size as u64)
                .ok_or(Error::Device)?;
            device
                .read(offset, self.bytes_mut(slot, size)?)
                .map_err(|_| Error::Device)?;
            *self.slots.get_mut(index).ok_or(Error::Device)? = Some(Record {
                key: block,
                checked: false,
            });
        }

        Ok(slot)
    }

    pub(crate) fn confirm(&mut self, slot: Slot) {
        if let Some(Some(record)) = self.slots.get_mut(slot.0) {
            record.checked = true;
        }
    }

    pub(crate) fn bytes(&self, slot: Slot, size: usize) -> Result<&[u8], Error> {
        let start = slot.0 * SLOT_BYTES;
        self.bytes.get(start..start + size).ok_or(Error::Device)
    }

    fn bytes_mut(&mut self, slot: Slot, size: usize) -> Result<&mut [u8], Error> {
        let start = slot.0 * SLOT_BYTES;
        self.bytes.get_mut(start..start + size).ok_or(Error::Device)
    }

    pub(crate) fn spare(&mut self, size: usize) -> Result<&mut [u8], Error> {
        self.bytes_mut(Slot(SLOTS), size)
    }
}
