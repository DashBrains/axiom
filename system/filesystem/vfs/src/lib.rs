//! The Axiom VFS: a protocol-shaped file-system interface,
//! path resolution beneath a base directory, open-file descriptions, and one
//! backend, the bounded in-memory [`RamFs`].
//!
//! See "Files and channels" in docs/ARCHITECTURE.md for how the kernel
//! uses these layers:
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
#![warn(clippy::indexing_slicing, clippy::string_slice)]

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

/// A place within a node: a byte offset in a file, or an entry index in a
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub node: NodeId,
    pub offset: u64,
}

impl Position {
    pub const fn new(node: NodeId, offset: u64) -> Self {
        Self { node, offset }
    }
}

/// A single-component name within a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryName<'a> {
    pub dir: NodeId,
    pub name: &'a str,
}

impl<'a> EntryName<'a> {
    pub const fn new(dir: NodeId, name: &'a str) -> Self {
        Self { dir, name }
    }
}

/// The node protocol. Names are single components; callers pass names
/// from [`path::normalize`], and backends check them again with
/// [`path::is_valid_name`]. Every operation on a node id fails `NotFound`
/// when the id names no live node.
pub trait FileSystem {
    /// The root directory, which always exists.
    fn root(&self) -> NodeId;

    /// The entry `name` in directory `dir`.
    ///
    /// # Errors
    ///
    /// `InvalidPath` for a name that is not a valid component, `NotFound`
    /// for a missing entry, and `NotDirectory` if `dir` is a file.
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError>;

    /// Pins a node for an open-file description or directory handle. A
    /// pinned node outlives its last name until `close`.
    ///
    /// # Errors
    ///
    /// `Busy` if the backend cannot track another pin, and `Corrupted` or
    /// `Io` if a backend that validates on open finds its metadata invalid.
    fn open(&mut self, node: NodeId) -> Result<(), AxiomError>;

    /// Drops one pin. A node with no name and no pins is destroyed.
    fn close(&mut self, node: NodeId);

    /// The pins that `open` took and `close` has not dropped. A node that is
    /// open several times counts each time.
    fn open_count(&self) -> usize;

    /// Checks that a limit on open nodes leaves room for one more in the volume
    /// of `node`. [`open`] asks before it creates a file, so that a refusal
    /// leaves no new file behind.
    ///
    /// # Errors
    ///
    /// `OutOfMemory` if there is no room. A file system without a limit has
    /// room by default.
    fn check_room(&self, _node: NodeId) -> Result<(), AxiomError> {
        Ok(())
    }

    /// The node's kind and size (a directory's size is its entry count).
    ///
    /// # Errors
    ///
    /// `NotFound` for a stale id, and `Corrupted` or `Io` if the backend
    /// cannot read valid metadata.
    fn stat(&self, node: NodeId) -> Result<Stat, AxiomError>;

    /// Reads file bytes at `at.offset` of `at.node`; returns the count, 0 at
    /// or past the end.
    ///
    /// # Errors
    ///
    /// `IsDirectory` if the node is a directory, and `Corrupted` or `Io`
    /// if the backend cannot read the data.
    fn read(&self, at: Position, buffer: &mut [u8]) -> Result<usize, AxiomError>;

    /// The entry at index `at.offset` of directory `at.node`, in name order:
    /// its kind, with its name copied to `name`, whose length is returned.
    /// `None` past the last entry.
    ///
    /// # Errors
    ///
    /// `NotDirectory` if the node is a file, `InvalidArgument` if `name`
    /// is too small for the entry's name, and `Corrupted` or `Io` if the
    /// backend cannot read the directory.
    fn readdir(
        &self,
        at: Position,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError>;

    /// Creates an empty file `name` in `dir`.
    ///
    /// # Errors
    ///
    /// `Unsupported` by default. Backends report `AlreadyExists`,
    /// `InvalidPath`, `NoSpace`, `NotDirectory`, and `Io`.
    fn create(&mut self, _dir: NodeId, _name: &str) -> Result<NodeId, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Creates an empty directory `name` in `dir`.
    ///
    /// # Errors
    ///
    /// As [`FileSystem::create`].
    fn mkdir(&mut self, _dir: NodeId, _name: &str) -> Result<NodeId, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Writes all of `data` at `at.offset` of `at.node`, or nothing. Bytes
    /// between the old end and the offset read as zero.
    ///
    /// # Errors
    ///
    /// `Unsupported` by default. Backends report `IsDirectory`, `NoSpace`
    /// when the data does not fit, and `Io`.
    fn write(&mut self, _at: Position, _data: &[u8]) -> Result<usize, AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Sets a file's size; extended bytes read as zero.
    ///
    /// # Errors
    ///
    /// As [`FileSystem::write`].
    fn truncate(&mut self, _node: NodeId, _size: u64) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Removes the file entry `name` from `dir`.
    ///
    /// # Errors
    ///
    /// `Unsupported` by default. Backends report `NotFound`, `IsDirectory`
    /// for a directory, `Busy` for a node a backend cannot unlink while
    /// open, and `Io`.
    fn unlink(&mut self, _dir: NodeId, _name: &str) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Removes the empty directory entry `name` from `dir`.
    ///
    /// # Errors
    ///
    /// As [`FileSystem::unlink`], with `NotDirectory` for a file and
    /// `NotEmpty` for a directory with entries.
    fn rmdir(&mut self, _dir: NodeId, _name: &str) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Makes every completed change to the volume holding `node` durable.
    /// Backends without a device have nothing to do.
    ///
    /// # Errors
    ///
    /// `Io` if the device failed.
    fn sync(&mut self, _node: NodeId) -> Result<(), AxiomError> {
        Ok(())
    }

    /// Moves `from` to `to` atomically. A file replaces an existing file; a
    /// directory cannot move beneath itself.
    ///
    /// # Errors
    ///
    /// `Unsupported` by default. Backends report `NotFound` for a missing
    /// source, `IsDirectory` and `AlreadyExists` for a replacement of the
    /// wrong kind, `InvalidArgument` for a move beneath itself, `Busy`, and
    /// `NoSpace`.
    fn rename(&mut self, _from: EntryName<'_>, _to: EntryName<'_>) -> Result<(), AxiomError> {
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

/// A path and the directory it is resolved beneath.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location<'a> {
    pub base: NodeId,
    pub path: &'a [u8],
}

impl<'a> Location<'a> {
    pub const fn new(base: NodeId, path: &'a [u8]) -> Self {
        Self { base, path }
    }
}

/// Two paths beneath one base directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rename<'a> {
    pub base: NodeId,
    pub from: &'a [u8],
    pub to: &'a [u8],
}

/// Opens `at` and pins the node; returns it with its kind. The caller owns
/// the pin and must `close` it.
///
/// # Errors
///
/// `InvalidArgument` for contradictory options, `InvalidPath` for a bad
/// path, `NotFound`, `AlreadyExists`, `NotDirectory`, or `IsDirectory` for a
/// path or kind that does not fit the options, `OutOfMemory` without room for
/// one more open node, and any error of the backend's `create`, `open`, or
/// `truncate`. A failed open pins nothing, and creates nothing for lack of room.
pub fn open(
    fs: &mut impl FileSystem,
    at: Location<'_>,
    options: OpenOptions,
) -> Result<(NodeId, NodeKind), AxiomError> {
    if (options.exclusive && !options.create) || (options.create && options.directory) {
        return Err(AxiomError::InvalidArgument);
    }
    let normal = path::normalize(at.path)?;
    let node = match normal.split_last() {
        None => {
            // The base itself; it can be neither created nor recreated.
            if options.create && options.exclusive {
                return Err(AxiomError::AlreadyExists);
            }
            at.base
        }
        Some((parent, name)) => {
            let parent = walk(fs, at.base, parent)?;
            match fs.lookup(parent, name) {
                Ok(_) if options.create && options.exclusive => {
                    return Err(AxiomError::AlreadyExists);
                }
                Ok(node) => node,
                Err(AxiomError::NotFound) if options.create => {
                    fs.check_room(parent)?;
                    fs.create(parent, name)?
                }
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
        NodeKind::File | NodeKind::Directory => {}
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
///
/// # Errors
///
/// `InvalidPath` for a bad path or the base itself, `NotFound` for a missing
/// parent, and the backend's `mkdir` errors.
pub fn mkdir(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.mkdir(parent, name).map(|_| ())
}

/// Removes the file `path` beneath `base`.
///
/// # Errors
///
/// `InvalidPath`, `NotFound`, and the backend's `unlink` errors.
pub fn unlink(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.unlink(parent, name)
}

/// Removes the empty directory `path` beneath `base`.
///
/// # Errors
///
/// `InvalidPath`, `NotFound`, and the backend's `rmdir` errors.
pub fn rmdir(fs: &mut impl FileSystem, base: NodeId, path: &[u8]) -> Result<(), AxiomError> {
    let (parent, name) = parent_and_name(fs, base, path)?;
    fs.rmdir(parent, name)
}

/// Moves `paths.from` to `paths.to`, both beneath `paths.base`.
///
/// # Errors
///
/// `InvalidPath`, `NotFound`, and the backend's `rename` errors.
pub fn rename(fs: &mut impl FileSystem, paths: Rename<'_>) -> Result<(), AxiomError> {
    let (from_dir, from_name) = parent_and_name(fs, paths.base, paths.from)?;
    let (to_dir, to_name) = parent_and_name(fs, paths.base, paths.to)?;
    fs.rename(
        EntryName::new(from_dir, from_name),
        EntryName::new(to_dir, to_name),
    )
}

/// Where [`OpenFile::seek`] measures its delta from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whence {
    Set,
    Current,
    End,
}

impl TryFrom<u64> for Whence {
    type Error = AxiomError;

    /// Parses a syscall's `SEEK_*` value; anything else is
    /// `InvalidArgument`.
    fn try_from(raw: u64) -> Result<Self, AxiomError> {
        match raw {
            SEEK_SET => Ok(Self::Set),
            SEEK_CURRENT => Ok(Self::Current),
            SEEK_END => Ok(Self::End),
            _ => Err(AxiomError::InvalidArgument),
        }
    }
}

/// A new offset: `delta` bytes from `whence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seek {
    pub whence: Whence,
    pub delta: i64,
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
    /// last close syncs the volume.
    written: bool,
}

impl OpenFile {
    /// A description at offset 0 for a node the caller has pinned, opened
    /// with `options`.
    pub const fn new(node: NodeId, options: OpenOptions) -> Self {
        Self {
            node,
            offset: 0,
            append: options.append,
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
    ///
    /// # Errors
    ///
    /// The backend's `read` errors.
    pub fn read(&mut self, fs: &impl FileSystem, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        let count = fs.read(Position::new(self.node, self.offset), buffer)?;
        self.offset = self.offset.saturating_add(count as u64);
        Ok(count)
    }

    /// Writes all of `data` at the offset (first moved to the end in append
    /// mode), or nothing, and advances the offset past it.
    ///
    /// # Errors
    ///
    /// `NoSpace` if the end would overflow, and the backend's `write` and
    /// `stat` errors.
    pub fn write(&mut self, fs: &mut impl FileSystem, data: &[u8]) -> Result<usize, AxiomError> {
        let offset = if self.append {
            fs.stat(self.node)?.size
        } else {
            self.offset
        };
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(AxiomError::NoSpace)?;

        let count = fs.write(Position::new(self.node, offset), data)?;
        self.offset = end;
        self.written = true;
        Ok(count)
    }

    /// Moves the offset to `seek.delta` from the start, the current offset,
    /// or the end. Offsets past the end are allowed; negative ones are not.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the new offset would be negative or overflow;
    /// the offset is unchanged. The backend's `stat` errors for
    /// [`Whence::End`].
    pub fn seek(&mut self, fs: &impl FileSystem, seek: Seek) -> Result<u64, AxiomError> {
        self.seek_with_size(seek, |node| Ok(fs.stat(node)?.size))
    }

    /// Moves the offset, asking for the file size only for an end-relative seek.
    ///
    /// # Errors
    ///
    /// As for [`Self::seek`].
    pub fn seek_with_size(
        &mut self,
        seek: Seek,
        size: impl FnOnce(NodeId) -> Result<u64, AxiomError>,
    ) -> Result<u64, AxiomError> {
        let origin = match seek.whence {
            Whence::Set => 0,
            Whence::Current => self.offset,
            Whence::End => size(self.node)?,
        };
        let offset = origin
            .checked_add_signed(seek.delta)
            .ok_or(AxiomError::InvalidArgument)?;

        self.offset = offset;
        Ok(offset)
    }
}

#[cfg(test)]
mod tests;
