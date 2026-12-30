use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::marker::PhantomData;

use crate::superblock::{FIRST_READ_BYTES, Superblock};
use crate::{DeviceError, FeatureWords, MountError};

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
    device: PhantomData<D>,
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
}

fn inspect_with_buffer(
    device: &mut impl BlockRead,
    allocate: impl FnOnce() -> Result<Vec<u8>, TryReserveError>,
) -> Result<VolumeInfo, MountError> {
    let mut bytes = allocate().map_err(|_| MountError::OutOfMemory)?;

    let device_size = device.size();
    if device_size < FIRST_READ_BYTES as u64 {
        return Err(MountError::TooSmall);
    }
    device.read(0, &mut bytes).map_err(|_| MountError::Device)?;

    Superblock::from_first_read(&bytes)?.inspect(device_size)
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
