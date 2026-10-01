//! The kernel's file systems (M11, M14; ADR 0013, ADR 0017): the
//! in-kernel `vfs::RamFs`, with the data disk's read-only FAT32 volume
//! mounted at `/disk`, behind one lock and reached only through `File` and
//! `Directory` handles.
//!
//! Both are prototype scaffolding. Everything above them speaks the
//! `vfs::FileSystem` node protocol, so they can move behind IPC later.
//! - **Lock order:** `OBJECTS`, then `FS`, then `BLOCK` (FAT32 reads go to
//!   the disk while `FS` is held) or the heap (A6).
//! - **Interrupts:** the block layer never takes `FS`, and interrupt paths
//!   never touch either.

use abi::AxiomError;
use fat32::{Fat32, Geometry, MountError};
use spin::Mutex;
use vfs::{FileSystem, Limits, Mounted, NodeId, RamFs, Usage};

use crate::devices::block::{self, BlockError};

/// The RAM file system's enforced limits: 1 MiB of file data in total
/// (well inside the 2 MiB heap), 512 KiB per file, 128 nodes, and 64
/// entries per directory.
pub const LIMITS: Limits = Limits {
    nodes: 128,
    data_bytes: 1024 * 1024,
    file_size: 512 * 1024,
    entries_per_directory: 64,
};

/// The namespace: the RAM file system, with the disk at `/disk`.
pub type Namespace = Mounted<RamFs, Fat32<BlockDisk>>;

/// The mount point's name in the RAM file system's root.
pub const DISK_MOUNT: &str = "disk";

static FS: Mutex<Option<Namespace>> = Mutex::new(None);

/// The data disk, as FAT32 sees it: whole sectors through the block layer.
pub struct BlockDisk {
    sectors: u64,
}

impl fat32::Disk for BlockDisk {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        // Every device failure is the same to the file system: Io.
        block::read(first, buffer).map_err(|_: BlockError| AxiomError::Io)
    }

    fn sectors(&self) -> u64 {
        self.sectors
    }
}

/// Creates the empty file system. Runs once, after the heap and before
/// `objects::init`.
pub fn init() -> Result<(), AxiomError> {
    let mut fs = FS.lock();
    if fs.is_some() {
        return Err(AxiomError::Busy);
    }
    *fs = Some(Mounted::new(RamFs::new(LIMITS)?));
    Ok(())
}

/// Why the disk was not mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskError {
    /// No block device is bound.
    NoDevice,
    /// The volume is not a valid FAT32 volume (or could not be read).
    Volume(MountError),
    /// The mount point could not be created or used.
    Namespace(AxiomError),
}

/// Mounts the data disk's FAT32 volume read-only at `/disk`. Runs once, at
/// boot, after `devices::init`. The mount point is created only if the
/// volume is valid.
pub fn mount_disk() -> Result<Geometry, DiskError> {
    let sectors = block::info().ok_or(DiskError::NoDevice)?.capacity;
    let volume = Fat32::mount(BlockDisk { sectors }).map_err(DiskError::Volume)?;
    let geometry = *volume.geometry();
    with_fs(|fs| {
        let root = fs.root();
        vfs::mkdir(fs, root, DISK_MOUNT.as_bytes())?;
        fs.mount(volume, DISK_MOUNT)
    })
    .map_err(DiskError::Namespace)?;
    Ok(geometry)
}

/// Runs `f` on the file system, under the `FS` lock.
pub(crate) fn with_fs<R>(
    f: impl FnOnce(&mut Namespace) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    let mut fs = FS.lock();
    f(fs.as_mut().ok_or(AxiomError::Busy)?)
}

/// Pins the root directory for the kernel's boot handle.
pub fn open_root() -> Result<NodeId, AxiomError> {
    with_fs(|fs| {
        let root = fs.root();
        fs.open(root)?;
        Ok(root)
    })
}

/// Drops the pin of a destroyed `File` or `Directory` object (O3).
pub fn close(node: NodeId) {
    if let Some(fs) = FS.lock().as_mut() {
        fs.close(node);
    }
}

/// The RAM file system's consumption.
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub fn usage() -> Option<Usage> {
    FS.lock().as_ref().map(|fs| fs.first().usage())
}

/// The mounted disk's pins and request count, if mounted.
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub fn disk_usage() -> Option<fat32::Usage> {
    FS.lock().as_ref()?.second().map(Fat32::usage)
}

/// Verifies the RAM file system's whole tree (test kernels).
#[cfg(feature = "qemu-test")]
pub fn check() -> Result<(), &'static str> {
    FS.lock().as_ref().ok_or("no file system")?.first().check()
}
