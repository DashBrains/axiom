use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::attribute::InlineVisit;
use crate::cache::{Block, Budget, Cache, Kind as BlockKind, MOUNT_BYTES, Request, Slot};
use crate::descriptor::{BitmapQuery, Descriptor, DescriptorContext};
use crate::features::FLEX_BG;
use crate::inode::{InodeContext, InodeLocation, Names};
use crate::superblock::{CheckedSuperblock, FIRST_READ_BYTES, MetadataChecksums, Superblock};
use crate::{
    Corruption, DeviceError, Error, FeatureWords, Inode, InodeId, InodeNumber, Kind, MountError,
};

static NEXT_MOUNT: AtomicU64 = AtomicU64::new(1);
pub(crate) const ROOT: InodeNumber = InodeNumber(2);

/// Byte-addressed access to an ext4 volume. The adapter owns request deadlines.
pub trait BlockRead {
    /// The device's size in bytes.
    fn size(&self) -> u64;

    /// Reads the entire buffer at a byte offset. The first request is for 4096
    /// bytes at offset 0. Subsequent requests are one aligned filesystem block.
    ///
    /// # Errors
    ///
    /// Returns `DeviceError` if the device cannot fill the buffer.
    fn read(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), DeviceError>;
}

/// The first health condition indicated by the superblock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Clean,
    NeedsRecovery,
    HasErrors,
    NotClean,
}

/// The checked primary superblock's identity, geometry, features, and health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub uuid: [u8; 16],
    /// The 16 on-disk label bytes, including any NUL padding.
    pub label: [u8; 16],
    pub block_size: u32,
    pub block_count: u64,
    pub inode_count: u32,
    pub features: FeatureWords,
    pub metadata_checksummed: bool,
    pub health: Health,
}

/// The ext4 interface for a device type.
pub struct Volume<D> {
    pub(crate) device: D,
    pub(crate) sb: CheckedSuperblock,
    pub(crate) mount: u64,
    pub(crate) cache: Cache,
}

impl<D: BlockRead> Volume<D> {
    /// Inspects the primary superblock with one 4 KiB read. Health is reported
    /// as data, so inspection also works on a volume that needs recovery.
    ///
    /// # Errors
    ///
    /// Returns the first allocation, device, format, or geometry failure.
    pub fn inspect(device: &mut D) -> Result<VolumeInfo, MountError> {
        inspect_with_buffer(device, || {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(FIRST_READ_BYTES)?;
            bytes.resize(FIRST_READ_BYTES, 0);
            Ok(bytes)
        })
    }

    /// Opens a clean volume and checks its root inode. The device contents
    /// must stay unchanged for the lifetime of the volume.
    ///
    /// # Errors
    ///
    /// Returns the first device, format, health, or root inode failure.
    pub fn mount(mut device: D) -> Result<Self, MountError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(MOUNT_BYTES)
            .map_err(|_| MountError::OutOfMemory)?;
        bytes.resize(MOUNT_BYTES, 0);
        let prefix = bytes
            .get_mut(..FIRST_READ_BYTES)
            .ok_or(MountError::OutOfMemory)?;
        let sb = probe(&mut device, prefix)?;
        match sb.info.health {
            Health::Clean => {}
            Health::NeedsRecovery => return Err(MountError::NeedsRecovery),
            Health::HasErrors => return Err(MountError::HasErrors),
            Health::NotClean => return Err(MountError::NotClean),
        }

        let mut volume = Self {
            device,
            sb,
            mount: next_mount()?,
            cache: Cache::new(bytes),
        };
        let root = volume.root().map_err(root_error)?;
        if root.metadata.kind != Kind::Directory {
            return Err(MountError::Corrupted(root.corrupt()));
        }

        Ok(volume)
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.sb.info
    }

    /// Reads inode 2.
    ///
    /// # Errors
    ///
    /// An I/O or metadata failure.
    pub fn root(&mut self) -> Result<Inode, Error> {
        self.inode(ROOT)
    }

    /// Reads and validates the metadata of an allocated, visible inode.
    ///
    /// # Errors
    ///
    /// A missing or hidden inode, an I/O failure, or invalid metadata.
    pub fn inode(&mut self, number: InodeNumber) -> Result<Inode, Error> {
        let named = InodeQuery {
            number,
            names: Names::Required,
        };

        self.query_inode(named, &mut Budget::new())
    }

    /// Reads an inode with at most four visits.
    pub(crate) fn query_inode(
        &mut self,
        query: InodeQuery,
        budget: &mut Budget,
    ) -> Result<Inode, Error> {
        let InodeQuery { number, names } = query;
        let location = self.inode_location(number, budget)?;
        let slot = self.visit(
            Block {
                physical: location.block,
                kind: BlockKind::InodeTable,
            },
            budget,
        )?;
        let bytes = self
            .inode_bytes(slot, location)
            .ok_or(Corruption::Inode(number.0))?;
        let mut inode = Inode::parse(
            bytes,
            InodeContext {
                mount: self.mount,
                number,
                location,
                sb: &self.sb,
                names,
            },
        )?;
        self.cache.confirm(slot);
        self.read_access_lists(&mut inode, InlineVisit { slot, budget })?;

        Ok(inode)
    }

    /// Reads an inode only if its generation still matches.
    ///
    /// # Errors
    ///
    /// As for [Self::inode]. A different generation returns `NotFound`.
    pub fn inode_checked(&mut self, id: InodeId) -> Result<Inode, Error> {
        let inode = self.inode(id.number)?;
        if inode.id != id {
            return Err(Error::NotFound);
        }

        Ok(inode)
    }

    fn inode_location(
        &mut self,
        number: InodeNumber,
        budget: &mut Budget,
    ) -> Result<InodeLocation, Error> {
        if !self.sb.visible(number.0) {
            return Err(Error::NotFound);
        }

        let geometry = &self.sb.geometry;
        let per_group = geometry.inodes_per_group;
        let group = (number.0 - 1) / per_group;
        let index = (number.0 - 1) % per_group;
        let descriptor = self.descriptor(group, budget)?;
        let checksums = self.sb.checksums;
        if !matches!(checksums, MetadataChecksums::None)
            && (descriptor.inode_uninitialized || index >= per_group - descriptor.unused)
        {
            return Err(Error::NotFound);
        }

        let slot = self.visit(
            Block {
                physical: descriptor.inode_bitmap,
                kind: BlockKind::InodeBitmap(group),
            },
            budget,
        )?;
        let geometry = &self.sb.geometry;
        let allocated = descriptor.allocated(
            self.cache.bytes(slot, geometry.block_bytes())?,
            BitmapQuery {
                checksums,
                inodes_per_group: per_group,
                index,
                wide: geometry.descriptor_size == 64,
                checked: slot.checked,
            },
        )?;
        self.cache.confirm(slot);
        if !allocated {
            return Err(Error::NotFound);
        }

        let byte = u64::from(index) * u64::from(geometry.inode_size);
        let size = u64::from(geometry.block_size);
        Ok(InodeLocation {
            block: descriptor.inode_table + byte / size,
            offset: usize::try_from(byte % size).map_err(|_| Corruption::Inode(number.0))?,
        })
    }

    pub(crate) fn descriptor(
        &mut self,
        group: u32,
        budget: &mut Budget,
    ) -> Result<Descriptor, Error> {
        let geometry = &self.sb.geometry;
        let descriptor_size = u64::from(geometry.descriptor_size);
        let offset = u64::from(group) * descriptor_size;
        let block_size = u64::from(geometry.block_size);
        let block = geometry.first_data_block + 1 + offset / block_size;
        if group >= geometry.group_count {
            return Err(Corruption::Descriptor(block).into());
        }

        let slot = self.visit(
            Block {
                physical: block,
                kind: BlockKind::Descriptor,
            },
            budget,
        )?;

        self.descriptor_in(slot, group)
    }

    /// Reads the descriptor of a group from the block that holds it.
    pub(crate) fn descriptor_in(&mut self, slot: Slot, group: u32) -> Result<Descriptor, Error> {
        let geometry = &self.sb.geometry;
        let offset = u64::from(group) * u64::from(geometry.descriptor_size);
        let block_size = u64::from(geometry.block_size);
        let block = geometry.first_data_block + 1 + offset / block_size;
        let start =
            usize::try_from(offset % block_size).map_err(|_| Corruption::Descriptor(block))?;
        let end = start + usize::from(geometry.descriptor_size);
        let bytes = self
            .cache
            .bytes(slot, geometry.block_bytes())?
            .get(start..end)
            .ok_or(Corruption::Descriptor(block))?;
        let descriptor = Descriptor::parse(
            bytes,
            DescriptorContext {
                geometry,
                checksums: self.sb.checksums,
                group,
                block,
                flex: self.sb.info.features.incompatible & FLEX_BG != 0,
            },
        )?;
        self.cache.confirm(slot);

        Ok(descriptor)
    }

    pub(crate) fn inode_bytes(&self, slot: Slot, location: InodeLocation) -> Option<&[u8]> {
        let geometry = &self.sb.geometry;
        let end = location.offset + usize::from(geometry.inode_size);
        self.cache
            .bytes(slot, geometry.block_bytes())
            .ok()?
            .get(location.offset..end)
    }

    pub(crate) fn visit(&mut self, block: Block, budget: &mut Budget) -> Result<Slot, Error> {
        self.cache.visit(
            &mut self.device,
            Request {
                block,
                block_bytes: self.sb.geometry.block_bytes(),
                budget,
            },
        )
    }

    pub(crate) fn check_mount(&self, inode: &Inode) -> Result<(), Error> {
        if inode.mount != self.mount {
            return Err(Error::WrongVolume);
        }

        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct InodeQuery {
    pub(crate) number: InodeNumber,
    pub(crate) names: Names,
}

/// A number that no earlier mount has.
pub(crate) fn next_mount() -> Result<u64, MountError> {
    NEXT_MOUNT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .map_err(|_| MountError::OutOfMemory)
}

fn root_error(error: Error) -> MountError {
    match error {
        Error::Device => MountError::Device,
        Error::Unsupported(cause) => MountError::Unsupported(cause),
        Error::Corrupted(cause) => MountError::Corrupted(cause),
        Error::NotFound
        | Error::NotDirectory
        | Error::NotFile
        | Error::NotSymlink
        | Error::InvalidName
        | Error::InvalidPosition
        | Error::WrongVolume
        | Error::BufferTooSmall { .. } => MountError::Corrupted(Corruption::Inode(ROOT.0)),
    }
}

fn inspect_with_buffer(
    device: &mut impl BlockRead,
    allocate: impl FnOnce() -> Result<Vec<u8>, TryReserveError>,
) -> Result<VolumeInfo, MountError> {
    let mut bytes = allocate().map_err(|_| MountError::OutOfMemory)?;
    Ok(probe(device, &mut bytes)?.info)
}

fn probe(device: &mut impl BlockRead, bytes: &mut [u8]) -> Result<CheckedSuperblock, MountError> {
    let device_size = device.size();
    if device_size < FIRST_READ_BYTES as u64 {
        return Err(MountError::TooSmall);
    }
    device.read(0, bytes).map_err(|_| MountError::Device)?;

    Superblock::from_first_read(bytes)?.inspect(device_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EmptyDevice;

    impl BlockRead for EmptyDevice {
        fn size(&self) -> u64 {
            0
        }

        fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), DeviceError> {
            panic!("inspection must not read a short device");
        }
    }

    #[test]
    fn allocation_failure_outranks_short_device() {
        let result = inspect_with_buffer(&mut EmptyDevice, || {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(usize::MAX)?;
            Ok(bytes)
        });
        assert_eq!(result, Err(MountError::OutOfMemory));
    }
}
