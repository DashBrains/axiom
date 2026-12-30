//! The kernel's file systems: the in-kernel `vfs::RamFs`, with the data
//! disk's FAT32 volume mounted at `/disk`, behind one lock and reached only
//! through `File` and `Directory` handles. Everything above them speaks the
//! `vfs::FileSystem` node protocol, so they can move behind IPC later.
//!
//! - **Durability:** writes reach the device before the syscall
//!   returns; `sync` (a syscall, the last close of a written description,
//!   every namespace change on the disk, and the shell's `reboot`) flushes
//!   the device and marks the volume cleanly unmounted.
//! - **Lock order:** `OBJECTS`, then `FS`, then `BLOCK` (FAT32 reads go to
//!   the disk while `FS` is held) or the heap (A6).
//! - **Interrupts:** the block layer never takes `FS`, and interrupt paths
//!   never touch either.

use abi::AxiomError;
use fat32::{Fat32, Geometry, Mode, MountError};
use vfs::{FileSystem, Limits, Mounted, NodeId, OpenFile, RamFs};

use crate::devices::block::{self, BlockError};
use crate::synchronization::{Lock, LockName};

/// The RAM file system's enforced limits: 2 MiB of file data in total, well
/// inside the 4 MiB heap and enough for the programs in `/bin`, 512 KiB per
/// file, 128 nodes, and 64 entries per directory.
pub(crate) const LIMITS: Limits = Limits {
    nodes: 128,
    data_bytes: 2 * 1024 * 1024,
    file_size: 512 * 1024,
    entries_per_directory: 64,
};

/// The namespace: the RAM file system, with the disk at `/disk`.
pub(crate) type Namespace = Mounted<RamFs, Fat32<BlockDisk>>;

/// Files and directories that can be open under `/disk` at once, whatever volume
/// is there. Each `File` or `Directory` object has one pin, so this counts open
/// descriptions and not handles.
const DISK_OPEN: usize = 128;

// `vfs::open` pins after it creates a file, and a pin refused then would leave
// the new file behind (V4). So the limit comes before the volume's table is full.
const _: () = assert!(DISK_OPEN <= fat32::MAX_PINNED);

/// The mount point's name in the RAM file system's root.
pub(crate) const DISK_MOUNT: &str = "disk";

static FS: Lock<Option<Namespace>> = Lock::new(LockName::FileSystem, None);

/// The data disk, as FAT32 sees it: whole sectors through the block layer.
pub(crate) struct BlockDisk {
    sectors: u64,
    /// The bound device is the data disk (D5) and accepts writes.
    writable: bool,
    /// The device has a write cache to flush (`VIRTIO_BLK_F_FLUSH`);
    /// without one, completed writes are already durable.
    flush: bool,
}

impl fat32::Disk for BlockDisk {
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError> {
        // Every device failure is the same to the file system: Io.
        block::read(first, buffer).map_err(|_: BlockError| AxiomError::Io)
    }

    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn write(&mut self, first: u64, buffer: &[u8]) -> Result<(), AxiomError> {
        block::write(first, buffer).map_err(|_: BlockError| AxiomError::Io)
    }

    fn flush(&mut self) -> Result<(), AxiomError> {
        if !self.flush {
            return Ok(());
        }
        block::flush().map_err(|_: BlockError| AxiomError::Io)
    }

    fn writable(&self) -> bool {
        self.writable
    }
}

/// The bound data disk, ready for `Fat32::mount`.
fn block_disk() -> Result<BlockDisk, DiskError> {
    let info = block::info().ok_or(DiskError::NoDevice)?;
    Ok(BlockDisk {
        sectors: info.capacity,
        writable: info.writable && !info.read_only,
        flush: info.flush,
    })
}

/// Creates the empty file system. Runs once, after the heap and before
/// `objects::init`.
pub(crate) fn init() -> Result<(), AxiomError> {
    let mut fs = FS.lock();
    if fs.is_some() {
        return Err(AxiomError::Busy);
    }
    *fs = Some(Mounted::new(RamFs::new(LIMITS)?, DISK_OPEN));
    Ok(())
}

/// Why the disk was not mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskError {
    /// No block device is bound.
    NoDevice,
    /// The volume is not a valid FAT32 volume (or could not be read).
    Volume(MountError),
    /// The mount point could not be created or used.
    Namespace(AxiomError),
}

/// Mounts the data disk's FAT32 volume at `/disk`: read-write, or
/// read-only if the device is not writable or the volume was not cleanly
/// unmounted. Runs once, at boot, after `devices::init`. The mount point is
/// created only if the volume is valid.
pub(crate) fn mount_disk() -> Result<(Geometry, Mode), DiskError> {
    let volume = Fat32::mount(block_disk()?).map_err(DiskError::Volume)?;
    let mounted = (*volume.geometry(), volume.mode());
    with_fs(|fs| {
        let root = fs.root();
        vfs::mkdir(fs, root, DISK_MOUNT.as_bytes())?;
        fs.mount(volume, DISK_MOUNT)
    })
    .map_err(DiskError::Namespace)?;
    Ok(mounted)
}

/// How a mount mode reads in boot and shell messages.
pub(crate) fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::ReadWrite => "read-write",
        Mode::ReadOnlyDevice => "read-only (device)",
        Mode::ReadOnlyUnclean => "read-only (not cleanly unmounted)",
    }
}

/// Unmounts the disk and mounts it again (test kernels): what a reboot
/// does to the volume, without one. `Busy` while anything on it is open.
#[cfg(feature = "qemu-test")]
pub(crate) fn remount_disk() -> Result<Mode, DiskError> {
    with_fs(|fs| fs.unmount().map(drop)).map_err(DiskError::Namespace)?;
    let volume = Fat32::mount(block_disk()?).map_err(DiskError::Volume)?;
    let mode = volume.mode();
    with_fs(|fs| fs.mount(volume, DISK_MOUNT)).map_err(DiskError::Namespace)?;
    Ok(mode)
}

/// Runs `f` on the file system, under the `FS` lock.
pub(crate) fn with_fs<R>(
    f: impl FnOnce(&mut Namespace) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    let mut fs = FS.lock();
    f(fs.as_mut().ok_or(AxiomError::Busy)?)
}

/// Pins the root directory for the kernel's boot handle.
pub(crate) fn open_root() -> Result<NodeId, AxiomError> {
    with_fs(|fs| {
        let root = fs.root();
        fs.open(root)?;
        Ok(root)
    })
}

/// Drops the pin of a destroyed `File` or `Directory` object (O3).
pub(crate) fn close(node: NodeId) {
    if let Some(fs) = FS.lock().as_mut() {
        fs.close(node);
    }
}

/// Drops the pin of a destroyed open-file description. If anything was
/// written through it, syncs the volume holding the file.
pub(crate) fn close_file(description: &OpenFile) -> Result<(), AxiomError> {
    let mut fs = FS.lock();
    let Some(fs) = fs.as_mut() else {
        return Ok(());
    };

    let node = description.node();
    fs.close(node);
    if description.written() {
        fs.sync(node)
    } else {
        Ok(())
    }
}

/// Makes every completed change on the disk durable and marks it clean.
/// `Io` if the device failed now or since the last sync: the volume then
/// stays marked unclean.
pub(crate) fn sync() -> Result<(), AxiomError> {
    match FS.lock().as_ref().and_then(Namespace::second) {
        Some(volume) => volume.sync(),
        None => Ok(()),
    }
}

/// The mounted disk's mode and whether a write failed, if mounted.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_mode() -> Option<(Mode, bool)> {
    let fs = FS.lock();
    let volume = fs.as_ref()?.second()?;
    Some((volume.mode(), volume.degraded()))
}

/// The mounted disk's free clusters.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_free() -> Option<Result<u32, AxiomError>> {
    FS.lock().as_ref()?.second().map(Fat32::free_clusters)
}

/// Verifies the mounted disk's whole structure (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_check() -> Option<Result<fat32::Report, fat32::CheckError>> {
    FS.lock().as_ref()?.second().map(Fat32::check)
}

/// The RAM file system's consumption.
#[cfg(feature = "qemu-test")]
pub(crate) fn usage() -> Option<vfs::Usage> {
    FS.lock().as_ref().map(|fs| fs.first().usage())
}

/// The mounted disk's pins and request count, if mounted.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_usage() -> Option<fat32::Usage> {
    FS.lock().as_ref()?.second().map(Fat32::usage)
}

/// Verifies the RAM file system's whole tree (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn check() -> Result<(), &'static str> {
    FS.lock().as_ref().ok_or("no file system")?.first().check()
}
