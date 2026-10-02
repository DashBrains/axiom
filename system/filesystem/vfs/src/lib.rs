//! The Axiom VFS (M11; ADR 0013): a protocol-shaped file-system interface,
//! path resolution beneath a base directory, open-file descriptions, and one
//! backend, the bounded in-memory [`RamFs`].
//!
//! The layers mirror the eventual service split (ARCHITECTURE §10):
//! - [`FileSystem`] is the node protocol a file-system service would speak:
//!   operations on node ids and single names, never on paths. A backend may
//!   leave mutating operations unimplemented; they then return
//!   `Unsupported`.
//! - The namespace functions ([`open`], [`mkdir`], [`unlink`], [`rmdir`],
//!   [`rename`]) validate and normalize a path, then walk it with
//!   `lookup`. The base directory is the root of what they can reach.
//! - [`OpenFile`] is an open-file description: a pinned node plus the offset
//!   and append mode that every handle to it shares. Seeking is purely a
//!   description operation, so the backend has no `seek`.
//!
//! Nothing here allocates except [`RamFs`], which reserves fallibly and
//! enforces its [`Limits`]. Every operation either succeeds or leaves the
//! tree unchanged.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod mount;
pub mod path;
mod ramfs;

use abi::AxiomError;
pub use abi::fs::{NodeKind, SEEK_CURRENT, SEEK_END, SEEK_SET, Stat};

pub use mount::Mounted;
pub use ramfs::{BLOCK_SIZE, Limits, RamFs, Usage};

/// A node's identity within one file system, opaque outside the backend
/// (`RamFs`: a slot index and a generation, so ids of destroyed nodes go
/// stale). Backends keep the top byte zero: [`Mounted`] tags it with the
/// volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeId(u64);

impl NodeId {
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    pub const fn to_raw(self) -> u64 {
        self.0
    }
}

/// The node protocol. Names are single components; callers pass names
/// from [`path::normalize`], and backends check them again with
/// [`path::is_valid_name`].
pub trait FileSystem {
    /// The root directory, which always exists.
    fn root(&self) -> NodeId;

    /// The entry `name` in directory `dir`.
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError>;

    /// Pins a node for an open-file description or directory handle. A
    /// pinned node outlives its last name until `close`.
    fn open(&mut self, node: NodeId) -> Result<(), AxiomError>;

    /// Drops one pin. A node with no name and no pins is destroyed.
    fn close(&mut self, node: NodeId);

    fn stat(&self, node: NodeId) -> Result<Stat, AxiomError>;

    /// Reads file bytes at `offset`; returns the count, 0 at or past the end.
    fn read(&self, node: NodeId, offset: u64, buffer: &mut [u8]) -> Result<usize, AxiomError>;

    /// The entry at `index` in name order: its kind, with its name copied to
    /// `name`, whose length is returned. `None` past the last entry.
    fn readdir(
        &self,
        dir: NodeId,
        index: usize,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError>;

    /// Creates an empty file `name` in `dir`.
    fn create(&mut self, _dir: NodeId, _name: &str) -> Result<NodeId, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Creates an empty directory `name` in `dir`.
    fn mkdir(&mut self, _dir: NodeId, _name: &str) -> Result<NodeId, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Writes all of `data` at `offset`, or nothing. Bytes between the old
    /// end and `offset` read as zero.
    fn write(&mut self, _node: NodeId, _offset: u64, _data: &[u8]) -> Result<usize, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Sets a file's size; extended bytes read as zero.
    fn truncate(&mut self, _node: NodeId, _size: u64) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Removes the file entry `name` from `dir`.
    fn unlink(&mut self, _dir: NodeId, _name: &str) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Removes the empty directory entry `name` from `dir`.
    fn rmdir(&mut self, _dir: NodeId, _name: &str) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Makes every completed change to the volume holding `node` durable.
    /// Backends without a device have nothing to do.
    fn sync(&mut self, _node: NodeId) -> Result<(), AxiomError> {
        Ok(())
    }

    /// Moves `from_dir/from_name` to `to_dir/to_name` atomically. A file
    /// replaces an existing file; a directory cannot move beneath itself.
    fn rename(
        &mut self,
        _from_dir: NodeId,
        _from_name: &str,
        _to_dir: NodeId,
        _to_name: &str,
    ) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }
}

/// How [`open`] treats the path's last name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenOptions {
    /// Create a file if the name does not exist.
    pub create: bool,
    /// With `create`: fail if the name exists.
    pub exclusive: bool,
    /// Set the file's size to 0.
    pub truncate: bool,
    /// Writes go to the end of the file.
    pub append: bool,
    /// The node must be a directory.
    pub directory: bool,
}

/// Walks `components` from `base` with `lookup`.
fn walk(fs: &impl FileSystem, base: NodeId, components: &[&str]) -> Result<NodeId, AxiomError> {
    let mut node = base;
    for name in components {
        node = fs.lookup(node, name)?;
    }
    Ok(node)
}

/// Resolves `path` beneath `base` to its parent directory and last name.
/// The base itself (an empty path) has no parent: `InvalidPath`.
fn parent_and_name<'p>(
    fs: &impl FileSystem,
    base: NodeId,
    path: &'p [u8],
) -> Result<(NodeId, &'p str), AxiomError> {
    let path = path::normalize(path)?;
    let (parent, name) = path.split_last().ok_or(AxiomError::InvalidPath)?;
    Ok((walk(fs, base, parent)?, name))
}

/// Opens `path` beneath `base` and pins the node; returns it with its kind.
/// The caller owns the pin and must `close` it.
pub fn open(
    fs: &mut impl FileSystem,
    base: NodeId,
    path: &[u8],
    options: OpenOptions,
) -> Result<(NodeId, NodeKind), AxiomError> {
    if (options.exclusive && !options.create) || (options.create && options.directory) {
        return Err(AxiomError::InvalidArgument);
    }
    let normal = path::normalize(path)?;
    let node = match normal.split_last() {
        None => {
            // The base itself; it can be neither created nor recreated.
            if options.create && options.exclusive {
                return Err(AxiomError::AlreadyExists);
            }
            base
        }
        Some((parent, name)) => {
            let parent = walk(fs, base, parent)?;
            match fs.lookup(parent, name) {
                Ok(_) if options.create && options.exclusive => {
                    return Err(AxiomError::AlreadyExists);
                }
                Ok(node) => node,
                Err(AxiomError::NotFound) if options.create => fs.create(parent, name)?,
                Err(error) => return Err(error),
            }
        }
    };
    let kind = fs.stat(node)?.kind;
    match kind {
        NodeKind::File if options.directory => return Err(AxiomError::NotDirectory),
        NodeKind::Directory if options.create || options.truncate || options.append => {
            return Err(AxiomError::IsDirectory);
        }
        _ => {}
    }
    fs.open(node)?;
    if options.truncate
        && let Err(error) = fs.truncate(node, 0)
    {
        fs.close(node);
        return Err(error);
    }
    Ok((node, kind))
}

/// Creates the directory `path` beneath `base`.
pub fn mkdir(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.mkdir(parent, name).map(|_| ())
}

/// Removes the file `path` beneath `base`.
pub fn unlink(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.unlink(parent, name)
}

/// Removes the empty directory `path` beneath `base`.
pub fn rmdir(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.rmdir(parent, name)
}

/// Moves `from` to `to`, both beneath `base`.
pub fn rename(
    fs: &mut impl FileSystem,
    base: NodeId,
    from: &[u8],
    to: &[u8],
) -> Result<(), AxiomError> {
    let (from_dir, from_name) = parent_and_name(fs, base, from)?;
    let (to_dir, to_name) = parent_and_name(fs, base, to)?;
    fs.rename(from_dir, from_name, to_dir, to_name)
}

/// An open-file description: a pinned file node, the offset, and append
/// mode. Every handle to the description shares them; each `open` makes a
/// new description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFile {
    node: NodeId,
    offset: u64,
    append: bool,
    /// Something was written (or truncated) through this description; its
    /// last close syncs the volume (ADR 0018).
    written: bool,
}

impl OpenFile {
    /// A description at offset 0 for a node the caller has pinned.
    pub const fn new(node: NodeId, append: bool) -> Self {
        Self {
            node,
            offset: 0,
            append,
            written: false,
        }
    }

    pub const fn written(&self) -> bool {
        self.written
    }

    /// Records a change made through this description by other means
    /// (`truncate`).
    pub fn mark_written(&mut self) {
        self.written = true;
    }

    pub const fn node(&self) -> NodeId {
        self.node
    }

    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Reads at the offset and advances it by the count read.
    pub fn read(&mut self, fs: &impl FileSystem, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        let count = fs.read(self.node, self.offset, buffer)?;
        self.offset = self.offset.saturating_add(count as u64);
        Ok(count)
    }

    /// Writes all of `data` at the offset (first moved to the end in append
    /// mode), or nothing, and advances the offset past it.
    pub fn write(&mut self, fs: &mut impl FileSystem, data: &[u8]) -> Result<usize, AxiomError> {
        let offset = if self.append {
            fs.stat(self.node)?.size
        } else {
            self.offset
        };
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(AxiomError::NoSpace)?;
        let count = fs.write(self.node, offset, data)?;
        self.offset = end;
        self.written = true;
        Ok(count)
    }

    /// Moves the offset to `delta` from the start, the current offset, or
    /// the end. Offsets past the end are allowed; negative ones are not.
    pub fn seek(
        &mut self,
        fs: &impl FileSystem,
        delta: i64,
        whence: u64,
    ) -> Result<u64, AxiomError> {
        let origin = match whence {
            SEEK_SET => 0,
            SEEK_CURRENT => self.offset,
            SEEK_END => fs.stat(self.node)?.size,
            _ => return Err(AxiomError::InvalidArgument),
        };
        let offset = origin
            .checked_add_signed(delta)
            .ok_or(AxiomError::InvalidArgument)?;
        self.offset = offset;
        Ok(offset)
    }
}

#[cfg(test)]
mod tests;
