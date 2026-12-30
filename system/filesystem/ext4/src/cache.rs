use alloc::vec::Vec;
use core::ops::Range;

use crate::{BlockRead, Error, InodeId};

const SLOTS: usize = 16;
const SLOT_BYTES: usize = 4096;
pub(crate) const MOUNT_BYTES: usize = (SLOTS + 1) * SLOT_BYTES;
const VISITS: u16 = 64;
/// For one change of the writer.
const CHANGE_VISITS: u16 = 192;
/// Blocks that one operation of the writer can read as metadata. No operation
/// has budgets for more visits.
pub(crate) const MOST_READ: usize = 512;

pub(crate) struct Budget {
    left: u16,
}

impl Budget {
    pub(crate) fn new() -> Self {
        Self::with(VISITS)
    }

    pub(crate) fn for_change() -> Self {
        Self::with(CHANGE_VISITS)
    }

    pub(crate) fn with(visits: u16) -> Self {
        Self { left: visits }
    }

    pub(crate) fn fits(&self, cost: u8) -> bool {
        self.left >= u16::from(cost)
    }

    fn visit(&mut self) -> Result<(), Error> {
        // Callers reserve each unit's largest cost before making a visit.
        debug_assert!(
            self.fits(1),
            "metadata unit exceeded its reserved visit budget"
        );
        self.left = self.left.checked_sub(1).ok_or(Error::InvalidPosition)?;

        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Descriptor,
    BlockBitmap(u32),
    InodeBitmap(u32),
    InodeTable,
    Extent(InodeId),
    Directory(InodeId, u64),
    Attribute,
    OrphanFile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) physical: u64,
    pub(crate) kind: Kind,
}

#[derive(Clone, Copy)]
pub(crate) struct Slot {
    index: usize,
    pub(crate) checked: bool,
}

#[derive(Clone, Copy)]
struct Record {
    key: Block,
    checked: bool,
}

pub(crate) struct Cache {
    bytes: Vec<u8>,
    slots: [Option<Record>; SLOTS],
    order: [usize; SLOTS],
    read: ReadBlocks,
}

/// The blocks that an operation of the writer has read as metadata, each once.
/// All metadata but the superblock comes from [`Cache::visit`], so none is missing.
/// No operation can take or free the superblock, because of its place.
struct ReadBlocks {
    blocks: Vec<u64>,
    /// An operation is under way.
    noting: bool,
    /// All visits of the operation, whichever budget they come from.
    #[cfg(test)]
    visits: u16,
}

impl ReadBlocks {
    fn note(&mut self, block: u64) -> Result<(), Error> {
        if !self.noting {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.visits += 1;
        }
        if self.blocks.contains(&block) {
            return Ok(());
        }
        // A block that is not on the list could be handed out.
        debug_assert!(
            self.blocks.len() < MOST_READ,
            "an operation reads more blocks than its list holds"
        );
        if self.blocks.len() >= MOST_READ {
            return Err(Error::InvalidPosition);
        }
        self.blocks.push(block);

        Ok(())
    }
}

pub(crate) struct Request<'a> {
    pub(crate) block: Block,
    pub(crate) block_bytes: usize,
    pub(crate) budget: &'a mut Budget,
}

impl Cache {
    /// A cache for a volume that nothing changes.
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self::for_changes(bytes, Vec::new())
    }

    /// `read` has room for [`MOST_READ`] blocks.
    pub(crate) fn for_changes(bytes: Vec<u8>, read: Vec<u64>) -> Self {
        Self {
            bytes,
            slots: [None; SLOTS],
            order: core::array::from_fn(|index| index),
            read: ReadBlocks {
                blocks: read,
                noting: false,
                #[cfg(test)]
                visits: 0,
            },
        }
    }

    /// Starts an operation of the writer, which has read nothing yet.
    pub(crate) fn start_operation(&mut self) {
        self.read.blocks.clear();
        self.read.noting = true;
        #[cfg(test)]
        {
            self.read.visits = 0;
        }
    }

    pub(crate) fn end_operation(&mut self) {
        self.read.blocks.clear();
        self.read.noting = false;
    }

    #[cfg(test)]
    pub(crate) fn visits(&self) -> u16 {
        self.read.visits
    }

    /// True if the operation has read one of these blocks as metadata.
    pub(crate) fn has_read(&self, blocks: &Range<u64>) -> bool {
        self.read.blocks.iter().any(|block| blocks.contains(block))
    }

    pub(crate) fn visit(
        &mut self,
        device: &mut impl BlockRead,
        request: Request<'_>,
    ) -> Result<Slot, Error> {
        request.budget.visit()?;
        let block = request.block;
        self.read.note(block.physical)?;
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
        let slot = Slot {
            index,
            checked: hit.is_some(),
        };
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
        if let Some(Some(record)) = self.slots.get_mut(slot.index) {
            record.checked = true;
        }
    }

    /// Drops every copy of a block that the writer changed.
    pub(crate) fn forget(&mut self, physical: u64) {
        for slot in &mut self.slots {
            if slot.is_some_and(|record| record.key.physical == physical) {
                *slot = None;
            }
        }
    }

    pub(crate) fn bytes(&self, slot: Slot, size: usize) -> Result<&[u8], Error> {
        let start = slot.index * SLOT_BYTES;
        self.bytes.get(start..start + size).ok_or(Error::Device)
    }

    fn bytes_mut(&mut self, slot: Slot, size: usize) -> Result<&mut [u8], Error> {
        let start = slot.index * SLOT_BYTES;
        self.bytes.get_mut(start..start + size).ok_or(Error::Device)
    }

    pub(crate) fn spare(&mut self, size: usize) -> Result<&mut [u8], Error> {
        self.bytes_mut(
            Slot {
                index: SLOTS,
                checked: false,
            },
            size,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceError, InodeNumber};

    #[derive(Default)]
    struct Device {
        reads: usize,
        fail: bool,
    }

    impl BlockRead for Device {
        fn size(&self) -> u64 {
            100 * 4096
        }

        fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), DeviceError> {
            self.reads += 1;
            bytes.fill(0xff);
            if self.fail {
                return Err(DeviceError);
            }
            bytes[..8].copy_from_slice(&offset.to_le_bytes());
            Ok(())
        }
    }

    fn request(block: Block, budget: &mut Budget) -> Request<'_> {
        Request {
            block,
            block_bytes: 1024,
            budget,
        }
    }

    fn table(physical: u64) -> Block {
        Block {
            physical,
            kind: Kind::InodeTable,
        }
    }

    #[test]
    fn cache_hits_require_a_confirmed_kind_and_owner() {
        let mut cache = Cache::new(alloc::vec![0; MOUNT_BYTES]);
        let mut device = Device::default();
        let mut budget = Budget::new();
        let owner = |number| InodeId {
            number: InodeNumber(number),
            generation: 1,
        };
        let original = Block {
            physical: 4,
            kind: Kind::Extent(owner(12)),
        };
        let different = Block {
            physical: 4,
            kind: Kind::Extent(owner(13)),
        };

        let first = cache
            .visit(&mut device, request(original, &mut budget))
            .unwrap();
        assert!(!first.checked);
        let unconfirmed = cache
            .visit(&mut device, request(original, &mut budget))
            .unwrap();
        assert!(!unconfirmed.checked);
        cache.confirm(unconfirmed);

        assert!(
            cache
                .visit(&mut device, request(original, &mut budget))
                .unwrap()
                .checked
        );
        assert!(
            !cache
                .visit(&mut device, request(different, &mut budget))
                .unwrap()
                .checked
        );
        assert!(
            !cache
                .visit(&mut device, request(table(4), &mut budget))
                .unwrap()
                .checked
        );
        assert_eq!(device.reads, 4);
    }

    #[test]
    fn recently_used_slots_survive_eviction_and_failed_replacements_are_empty() {
        let mut cache = Cache::new(alloc::vec![0; MOUNT_BYTES]);
        let mut device = Device::default();
        let mut budget = Budget::new();
        for block in 1..=16 {
            let slot = cache
                .visit(&mut device, request(table(block), &mut budget))
                .unwrap();
            cache.confirm(slot);
        }
        assert!(
            cache
                .visit(&mut device, request(table(1), &mut budget))
                .unwrap()
                .checked
        );

        device.fail = true;
        assert!(matches!(
            cache.visit(&mut device, request(table(17), &mut budget)),
            Err(Error::Device)
        ));
        device.fail = false;

        assert!(
            cache
                .visit(&mut device, request(table(1), &mut budget))
                .unwrap()
                .checked
        );
        let slot = cache
            .visit(&mut device, request(table(2), &mut budget))
            .unwrap();
        assert!(!slot.checked);
        assert_eq!(
            &cache.bytes(slot, 1024).unwrap()[..8],
            &(2 * 1024_u64).to_le_bytes()
        );
    }

    #[test]
    fn cached_hits_use_the_same_visit_budget_as_reads() {
        let mut cache = Cache::new(alloc::vec![0; MOUNT_BYTES]);
        let mut device = Device::default();
        let mut budget = Budget::new();
        let slot = cache
            .visit(&mut device, request(table(1), &mut budget))
            .unwrap();
        cache.confirm(slot);
        assert!(budget.fits(63));
        assert!(!budget.fits(64));
        for _ in 0..63 {
            let slot = cache
                .visit(&mut device, request(table(1), &mut budget))
                .unwrap();
            assert!(slot.checked);
        }
        assert!(!budget.fits(1));
        assert_eq!(device.reads, 1);
    }
}
