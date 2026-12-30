use alloc::vec::Vec;
use core::ops::Range;

use crate::checksum::crc32c;
use crate::disk_bytes::Bytes;
use crate::mistake::{Mistake, planted};
use crate::{BlockRead, DeviceError};

use super::format::{
    COMMIT, DESCRIPTOR, Header, MAGIC, REVOKE_BLOCK, Tag, Tags, be32, block_checksum,
    has_commit_word,
};
use super::locations::Locations;
use super::{Refusal, read_block};

pub(crate) const MAX_TRANSACTION_IMAGES: u32 = 128;
const MAX_TRANSACTION_DESCRIPTORS: u32 = 3;
pub(crate) const MAX_IMAGES: usize = 256;
const LOG_VISITS: u32 = 64;

pub(super) struct Scan {
    position: u32,
    sequence: u32,
    images: u32,
    descriptors: u32,
    committed_end: u32,
    bad_tags: bool,
}

impl Scan {
    pub(super) fn new(sequence: u32) -> Self {
        Self {
            position: 1,
            sequence,
            images: 0,
            descriptors: 0,
            committed_end: 1,
            bad_tags: false,
        }
    }

    /// The number after the last complete transaction.
    pub(super) fn next_sequence(&self) -> u32 {
        self.sequence
    }

    /// Returns the first block past the last complete transaction, or asks
    /// for another batch. Uncommitted images are never examined.
    pub(super) fn advance(
        &mut self,
        log: &mut LogRead<'_, impl BlockRead>,
    ) -> Result<Option<u32>, Refusal> {
        let header = log.header;
        let seed = header.seed.ok_or(Refusal::Header)?;
        for _ in 0..LOG_VISITS {
            if self.position >= header.length {
                return self.finish();
            }
            let block = log.read(self.position)?;
            if be32(block, 0) != Some(MAGIC) || be32(block, 8) != Some(self.sequence) {
                return self.finish();
            }

            let tail = block.len() - 4;
            match be32(block, 4) {
                Some(DESCRIPTOR) => {
                    if block_checksum(seed, block, tail) != be32(block, tail) {
                        return self.finish();
                    }

                    let mut tags = Tags::new(block, header).ok_or(Refusal::NeedsRecovery)?;
                    let mut count = 0;
                    while let Some(tag) = tags.next().map_err(|_| Refusal::NeedsRecovery)? {
                        self.bad_tags |= !tag.valid;
                        count += 1;
                    }
                    self.position = self
                        .position
                        .checked_add(1 + count)
                        .filter(|&next| next <= header.length)
                        .ok_or(Refusal::NeedsRecovery)?;
                    self.images += count;
                    self.descriptors += 1;
                }
                Some(COMMIT) => {
                    if block_checksum(seed, block, 0x10) != be32(block, 0x10)
                        && !planted(Mistake::IgnoreCommitChecksum)
                    {
                        return self.finish();
                    }
                    if !has_commit_word(block) {
                        return Err(Refusal::NeedsRecovery);
                    }
                    if self.bad_tags
                        || !(1..=MAX_TRANSACTION_IMAGES).contains(&self.images)
                        || self.descriptors > MAX_TRANSACTION_DESCRIPTORS
                        || Bytes(block).array::<2>(0x0c) != Some([0; 2])
                        || be32(block, 0x38).is_none_or(|ns| ns >= 1_000_000_000)
                    {
                        return Err(Refusal::Log);
                    }

                    self.position += 1;
                    self.committed_end = self.position;
                    self.sequence = self.sequence.wrapping_add(1);
                    self.images = 0;
                    self.descriptors = 0;
                }
                Some(REVOKE_BLOCK) => {
                    if block_checksum(seed, block, tail) == be32(block, tail) {
                        return Err(Refusal::Log);
                    }
                    return self.finish();
                }
                _ => return self.finish(),
            }
        }

        Ok(None)
    }

    fn finish(&self) -> Result<Option<u32>, Refusal> {
        if self.bad_tags {
            return Err(Refusal::NeedsRecovery);
        }

        Ok(Some(self.committed_end))
    }
}

pub(super) struct LogRead<'a, D> {
    pub(super) device: &'a mut D,
    pub(super) locations: &'a Locations,
    pub(super) header: &'a Header,
    pub(super) block: &'a mut [u8],
}

impl<D: BlockRead> LogRead<'_, D> {
    fn read(&mut self, logical: u32) -> Result<&mut [u8], Refusal> {
        let physical = self.locations.physical(logical).ok_or(Refusal::Log)?;
        read_block(self.device, physical, self.block)?;

        Ok(self.block)
    }
}

pub(super) struct Replay {
    position: u32,
    sequence: u32,
    end: u32,
    tags: Vec<Tag>,
}

impl Replay {
    pub(super) fn new(sequence: u32, end: u32) -> Result<Self, Refusal> {
        let mut tags = Vec::new();
        tags.try_reserve_exact(MAX_TRANSACTION_IMAGES as usize)?;

        Ok(Self {
            position: 1,
            sequence,
            end,
            tags,
        })
    }

    /// Verifies payloads up to the boundary found by the checksum scan.
    pub(super) fn advance(
        &mut self,
        log: &mut LogRead<'_, impl BlockRead>,
        mut image: impl FnMut(u64, &[u8]) -> Result<(), Refusal>,
    ) -> Result<bool, Refusal> {
        let header = log.header;
        let seed = header.seed.ok_or(Refusal::Header)?;
        for _ in 0..LOG_VISITS {
            if self.position == self.end {
                return Ok(true);
            }
            if self.position > self.end {
                return Err(Refusal::Log);
            }
            let block = log.read(self.position)?;
            self.position += 1;
            if let Some(tag) = self.tags.pop() {
                if crc32c(seed, [&self.sequence.to_be_bytes(), &*block]) != tag.checksum
                    || (tag.escaped && be32(block, 0) != Some(0))
                    || (!tag.escaped && be32(block, 0) == Some(MAGIC))
                {
                    return Err(Refusal::Log);
                }
                if tag.escaped && !planted(Mistake::IgnoreEscapes) {
                    block
                        .first_chunk_mut::<4>()
                        .ok_or(Refusal::Log)?
                        .copy_from_slice(&MAGIC.to_be_bytes());
                }
                image(tag.target, block)?;
                continue;
            }

            match be32(block, 4) {
                Some(DESCRIPTOR) => {
                    let mut tags = Tags::new(block, header).ok_or(Refusal::Log)?;
                    while let Some(tag) = tags.next()? {
                        if self.tags.len() == MAX_TRANSACTION_IMAGES as usize {
                            return Err(Refusal::Log);
                        }
                        self.tags.push(tag);
                    }
                    self.tags.reverse();
                }
                Some(COMMIT) => self.sequence = self.sequence.wrapping_add(1),
                _ => return Err(Refusal::Log),
            }
        }

        Ok(false)
    }
}

#[derive(Debug)]
pub(crate) struct Image {
    pub(crate) block: u64,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub(super) struct Images(Vec<Image>);

impl Images {
    pub(super) fn insert(&mut self, block: u64, bytes: &[u8]) -> Result<(), Refusal> {
        let index = match self.0.binary_search_by_key(&block, |image| image.block) {
            Ok(_) if planted(Mistake::IgnoreOrder) => return Ok(()),
            Ok(index) => {
                let image = self.0.get_mut(index).ok_or(Refusal::Log)?;
                image.bytes.copy_from_slice(bytes);
                return Ok(());
            }
            Err(index) => index,
        };
        if self.0.len() == MAX_IMAGES {
            return Err(Refusal::Log);
        }

        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        if self.0.capacity() == 0 {
            self.0.try_reserve_exact(MAX_IMAGES)?;
        }
        self.0.insert(index, Image { block, bytes: copy });

        Ok(())
    }

    pub(super) fn get(&self, block: u64) -> Option<&[u8]> {
        let index = self
            .0
            .binary_search_by_key(&block, |image| image.block)
            .ok()?;

        Some(&self.0.get(index)?.bytes)
    }

    fn overlapping(&self, blocks: Range<u64>) -> impl Iterator<Item = &Image> {
        let first = self.0.partition_point(|image| image.block < blocks.start);
        self.0
            .iter()
            .skip(first)
            .take_while(move |image| image.block < blocks.end)
    }

    pub(super) fn into_vec(self) -> Vec<Image> {
        self.0
    }
}

pub(super) struct Overlay<'a, D> {
    pub(super) device: &'a mut D,
    pub(super) images: &'a Images,
    pub(super) block_size: usize,
}

impl<D: BlockRead> BlockRead for Overlay<'_, D> {
    fn size(&self) -> u64 {
        self.device.size()
    }

    fn read(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), DeviceError> {
        let size = self.block_size as u64;
        if bytes.len() == self.block_size
            && offset.is_multiple_of(size)
            && let Some(image) = self.images.get(offset / size)
        {
            bytes.copy_from_slice(image);
            return Ok(());
        }

        self.device.read(offset, bytes)?;
        let end = offset + bytes.len() as u64;
        for image in self.images.overlapping(offset / size..end.div_ceil(size)) {
            let start = image.block * size;
            // One of the two is 0. Both are smaller than the read or the block.
            let skipped = usize::try_from(offset.saturating_sub(start)).map_err(|_| DeviceError)?;
            let ahead = usize::try_from(start.saturating_sub(offset)).map_err(|_| DeviceError)?;
            let new = image.bytes.iter().skip(skipped);
            for (byte, new) in bytes.iter_mut().skip(ahead).zip(new) {
                *byte = *new;
            }
        }

        Ok(())
    }
}
