//! The kernel's file system (M11; ADR 0013): one in-kernel `vfs::RamFs`
//! behind a lock, reached only through `File` and `Directory` handles.
//!
//! The RAM file system is prototype scaffolding. Everything above it speaks
//! the `vfs::FileSystem` node protocol, so it can move behind IPC later.
//! Lock order: `OBJECTS`, then `FS`, then the heap (A6). Nothing holding `FS`
//! takes another kernel lock, and interrupt paths never touch it.

use abi::AxiomError;
use spin::Mutex;
use vfs::{FileSystem, Limits, NodeId, RamFs, Usage};

mod syscalls;

pub(crate) use syscalls::{
    mkdir, open, read, readdir, rename, rmdir, seek, stat, truncate, unlink, write,
};

/// The RAM file system's enforced limits: 1 MiB of file data in total
/// (well inside the 2 MiB heap), 512 KiB per file, 128 nodes, and 64
/// entries per directory.
pub const LIMITS: Limits = Limits {
    nodes: 128,
    data_bytes: 1024 * 1024,
    file_size: 512 * 1024,
    entries_per_directory: 64,
};

static FS: Mutex<Option<RamFs>> = Mutex::new(None);

/// Creates the empty file system. Runs once, after the heap and before
/// `objects::init`.
pub fn init() -> Result<(), AxiomError> {
    let mut fs = FS.lock();
    if fs.is_some() {
        return Err(AxiomError::Busy);
    }
    *fs = Some(RamFs::new(LIMITS)?);
    Ok(())
}

/// Runs `f` on the file system, under the `FS` lock.
pub(crate) fn with_fs<R>(
    f: impl FnOnce(&mut RamFs) -> Result<R, AxiomError>,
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

/// Current consumption.
#[cfg_attr(not(feature = "qemu-test"), allow(dead_code))]
pub fn usage() -> Option<Usage> {
    FS.lock().as_ref().map(RamFs::usage)
}

/// Verifies the whole tree (test kernels).
#[cfg(feature = "qemu-test")]
pub fn check() -> Result<(), &'static str> {
    FS.lock().as_ref().ok_or("no file system")?.check()
}
