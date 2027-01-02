//! The kernel's file systems: the in-kernel `vfs::RamFs`, with the data
//! disk's FAT32 volume mounted at `/disk`, with one turn and reached only
//! through `File` and `Directory` handles. Everything above them speaks the
//! `vfs::FileSystem` node protocol, so they can move behind IPC later.
//!
//! - **Durability:** writes reach the device before the syscall returns.
//!   Explicit sync, the last close of a written description, namespace changes,
//!   standalone truncate, an undone changing open, and reboot sync the volume.
//! - **Turns:** an open file's turn comes before the namespace and disk turn.
//!   Interrupt, exception, and panic paths use neither.

pub(crate) mod turn;

use abi::AxiomError;
use fat32::{Fat32, Geometry, Growth, GrowthStep, Mode, MountError, Resize};
use vfs::{FileSystem, Limits, Mounted, NodeId, OpenFile, RamFs};

use crate::devices::block::{self, BlockError};
use turn::{DiskState, Target, Turn};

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

static FS: DiskState<Option<Namespace>> = DiskState::new(None);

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
    let _turn = Turn::take(Target::Disk)?;
    FS.with(|fs| {
        if fs.is_some() {
            return Err(AxiomError::Busy);
        }
        let ram = RamFs::with_provision(LIMITS, crate::memory::heap::provision_room)?;
        *fs = Some(Mounted::new(ram, DISK_OPEN));
        Ok(())
    })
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
    let _turn = Turn::take(Target::Disk).map_err(DiskError::Namespace)?;
    let volume = Fat32::mount(block_disk()?).map_err(DiskError::Volume)?;
    let mounted = (*volume.geometry(), volume.mode());

    on_disk(|fs| {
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
    let _turn = Turn::take(Target::Disk).map_err(DiskError::Namespace)?;
    on_disk(|fs| fs.unmount().map(drop)).map_err(DiskError::Namespace)?;
    let volume = Fat32::mount(block_disk()?).map_err(DiskError::Volume)?;
    let mode = volume.mode();
    on_disk(|fs| fs.mount(volume, DISK_MOUNT)).map_err(DiskError::Namespace)?;
    Ok(mode)
}

/// Takes the disk turn and runs `f` on the file system.
pub(crate) fn with_fs<R>(
    f: impl FnOnce(&mut Namespace) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    let _turn = Turn::take(Target::Disk)?;
    on_disk(f)
}

/// Borrows the file system when this thread already owns the disk turn. A call
/// that fails leaves a clean disk marked clean (V14).
pub(crate) fn on_disk<R>(
    f: impl FnOnce(&mut Namespace) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    FS.with(|fs| {
        let fs = fs.as_mut().ok_or(AxiomError::Busy)?;
        let was_dirty = fs.second().is_some_and(Fat32::dirty);
        let result = f(fs);

        // FAT32 clears its clean flag before it looks for space. The caller gets the
        // first error, also if the sync fails too.
        let marked = |volume: &Fat32<_>| volume.dirty() && !volume.degraded();
        if result.is_err() && !was_dirty && fs.second().is_some_and(marked) {
            sync_volume(fs).ok();
        }
        result
    })
}

/// Changes a pinned file's size while the caller owns its description turn.
pub(crate) fn truncate(
    node: NodeId,
    length: u64,
    mut written: impl FnMut() -> Result<(), AxiomError>,
) -> Result<(), AxiomError> {
    loop {
        let prepared = with_fs(|fs| {
            let changed = match fs.on_second(node) {
                Some((volume, local)) => match volume.begin_resize(local, length)? {
                    Resize::Growing(growth) => return Ok(Some(growth)),
                    Resize::Shrunk => true,
                    Resize::Unchanged => false,
                },
                None => {
                    let changed = fs.stat(node)?.size != length;
                    fs.truncate(node, length)?;
                    changed
                }
            };
            if changed {
                written()?;
            }
            sync_resize(fs, node)?;
            Ok(None)
        })?;

        let Some(mut growth) = prepared else {
            return Ok(());
        };
        if finish_growth(node, &mut growth, &mut written)? == GrowthStep::Done {
            return Ok(());
        }
    }
}

/// Gives up the disk turn between parts while keeping the file turn. A mark
/// during that gap must cancel the staged chain before the caller can stop.
fn finish_growth(
    node: NodeId,
    growth: &mut Growth,
    written: &mut impl FnMut() -> Result<(), AxiomError>,
) -> Result<GrowthStep, AxiomError> {
    loop {
        crate::scheduler::yield_now();

        let mut published = false;
        let result = with_fs(|fs| {
            let (volume, _) = fs.on_second(node).ok_or(AxiomError::NotFound)?;
            let step = volume.grow_step(growth)?;
            if step == GrowthStep::Done {
                published = true;
                written()?;
                sync_resize(fs, node)?;
            }
            Ok(step)
        });
        match result {
            Ok(GrowthStep::More) => {
                #[cfg(feature = "test-smp-files")]
                crate::tests::smp_files::at(crate::tests::smp_files::Point::GrowTurn);
            }
            Ok(GrowthStep::Done) => return result,
            Ok(GrowthStep::Restart) | Err(_) => {
                if !published {
                    let cleanup = cancel_growth(node, growth);
                    return result.and_then(|step| cleanup.map(|()| step));
                }
                return result;
            }
        }
    }
}

fn cancel_growth(node: NodeId, growth: &mut Growth) -> Result<(), AxiomError> {
    loop {
        let turn = Turn::cleanup();
        let step = on_disk(|fs| {
            let (volume, _) = fs.on_second(node).ok_or(AxiomError::NotFound)?;
            volume.cancel_growth(growth)
        })?;
        if step == GrowthStep::Done {
            return Ok(());
        }
        drop(turn);
        crate::scheduler::yield_now();
    }
}

fn sync_resize(fs: &mut Namespace, node: NodeId) -> Result<(), AxiomError> {
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::at(crate::tests::smp_files::Point::Changed);
    fs.sync(node)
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
    let turn = Turn::cleanup();
    close_in(&turn, node);
}

pub(crate) fn close_in(_turn: &Turn, node: NodeId) {
    FS.with(|fs| {
        if let Some(fs) = fs.as_mut() {
            fs.close(node);
        }
    });
}

/// Drops the pin of a destroyed open-file description. If anything was
/// written through it, syncs the volume holding the file.
pub(crate) fn close_file(description: &OpenFile) -> Result<(), AxiomError> {
    let turn = Turn::cleanup();
    close_file_in(&turn, description)
}

pub(crate) fn close_file_in(_turn: &Turn, description: &OpenFile) -> Result<(), AxiomError> {
    on_disk(|fs| {
        let node = description.node();
        fs.close(node);
        if description.written() {
            fs.sync(node)?;
        }
        Ok(())
    })
}

/// Makes every completed change on the disk durable and marks it clean.
/// A failure leaves the volume marked unclean.
pub(crate) fn sync_volume(fs: &Namespace) -> Result<(), AxiomError> {
    fs.second().map_or(Ok(()), Fat32::sync)
}

/// The mounted disk's mode and whether a write failed, if mounted.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_mode() -> Option<(Mode, bool)> {
    with_fs(|fs| Ok(fs.second().map(|volume| (volume.mode(), volume.degraded()))))
        .ok()
        .flatten()
}

/// The mounted disk's free clusters.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_free() -> Option<Result<u32, AxiomError>> {
    with_fs(|fs| Ok(fs.second().map(Fat32::free_clusters)))
        .ok()
        .flatten()
}

/// Verifies the mounted disk's whole structure (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_check() -> Option<Result<fat32::Report, fat32::CheckError>> {
    with_fs(|fs| Ok(fs.second().map(Fat32::check)))
        .ok()
        .flatten()
}

/// The RAM file system's consumption.
#[cfg(feature = "qemu-test")]
pub(crate) fn usage() -> Option<vfs::Usage> {
    with_fs(|fs| Ok(fs.first().usage())).ok()
}

/// The mounted disk's pins and request count, if mounted.
#[cfg(feature = "qemu-test")]
pub(crate) fn disk_usage() -> Option<fat32::Usage> {
    with_fs(|fs| Ok(fs.second().map(Fat32::usage)))
        .ok()
        .flatten()
}

/// Verifies the RAM file system's whole tree (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn check() -> Result<(), &'static str> {
    with_fs(|fs| Ok(fs.first().check())).map_err(|_| "no file system")?
}
