//! Read-only fixture file provider, path resolution, open file descriptions,
//! bounded descriptor table, and output sinks.
//!
//! A native file provider can replace [`FixtureTree`] with granted directory
//! handles and replace [`CaptureSinks`] with a granted console or pipe adapter
//! implementing [`ByteSink`].

use alloc::vec::Vec;
use core::fmt;
use core::num::NonZeroU64;

use crate::Errno;
use crate::guest_memory::NAME_MAX;
use crate::records::{
    DT_CHR, DT_DIR, DT_REG, LinuxStat, NULL_DEVICE_RDEV, O_ACCMODE, O_RDONLY, O_RDWR, O_WRONLY,
    S_IFCHR, S_IFDIR, S_IFREG, makedev,
};

pub const DEFAULT_MAX_FDS: usize = 64;
pub const DEFAULT_MAX_OPEN_FILES: usize = 64;
pub const FIXTURE_ST_DEV: u64 = makedev(0, 0x19);
const STAT_BLKSIZE: i64 = 4_096;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct NodeId(NonZeroU64);

impl NodeId {
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }
    pub const fn raw(self) -> u64 {
        self.0.get()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeKind {
    Directory,
    RegularFile,
    NullDevice,
}

impl NodeKind {
    pub const fn dirent_type(self) -> u8 {
        match self {
            Self::Directory => DT_DIR,
            Self::RegularFile => DT_REG,
            Self::NullDevice => DT_CHR,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileRead {
    pub node: NodeId,
    pub offset: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DirCursor {
    pub dir: NodeId,
    pub index: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DirEntryInfo {
    pub ino: u64,
    pub kind: NodeKind,
    pub name_len: usize,
}

/// Narrow filesystem boundary separating Linux file policy from tree storage.
pub trait FileProvider {
    fn root(&self) -> NodeId;

    /// # Errors
    /// Returns [`Errno::Enoent`] if `node` does not exist.
    fn kind(&self, node: NodeId) -> Result<NodeKind, Errno>;

    /// # Errors
    /// Returns [`Errno::Enotdir`] or [`Errno::Enoent`].
    fn lookup_child(&self, dir: NodeId, name: &[u8]) -> Result<NodeId, Errno>;

    /// # Errors
    /// Returns [`Errno::Enotdir`] if `dir` is not a directory.
    fn parent(&self, dir: NodeId) -> Result<NodeId, Errno>;

    /// # Errors
    /// Returns [`Errno::Enoent`] if `node` does not exist.
    fn stat(&self, node: NodeId) -> Result<LinuxStat, Errno>;

    /// Reads bytes from a regular file at `req.offset` into `dst`.
    ///
    /// Implementations must never return a count greater than `dst.len()`.
    ///
    /// # Errors
    /// Returns [`Errno::Eisdir`] for a directory or [`Errno::Einval`] for non-regular nodes.
    fn read_at(&self, req: FileRead, dst: &mut [u8]) -> Result<usize, Errno>;

    /// Reads directory entry at `at` (`0` = `.`, `1` = `..`, `2..` = children).
    ///
    /// Implementations must return `info.name_len <= NAME_MAX` with no NUL
    /// bytes in `name_buf[..info.name_len]`.
    ///
    /// # Errors
    /// Returns [`Errno::Enotdir`] if `at.dir` is not a directory.
    fn dir_entry(
        &self,
        at: DirCursor,
        name_buf: &mut [u8; NAME_MAX],
    ) -> Result<Option<DirEntryInfo>, Errno>;
}

/// Declarative entry used to populate a read-only [`FixtureTree`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TreeEntry<'a> {
    pub kind: NodeKind,
    pub path: &'a [u8],
    pub mode: u16,
    pub data: &'a [u8],
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct FixtureTimes {
    pub sec: i64,
    pub nsec: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TreeBuildError {
    InvalidPath,
    MissingParent,
    DuplicatePath,
    OutOfMemory,
}

impl fmt::Display for TreeBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPath => "invalid fixture entry path",
            Self::MissingParent => "fixture entry parent missing",
            Self::DuplicatePath => "duplicate fixture entry path",
            Self::OutOfMemory => "out of memory building fixture tree",
        })
    }
}

impl core::error::Error for TreeBuildError {}

#[derive(Clone, Debug)]
struct TreeNode {
    ino: u64,
    kind: NodeKind,
    mode: u16,
    parent: usize,
    data: Vec<u8>,
    children: Vec<(Vec<u8>, usize)>,
}

/// In-memory read-only fixture tree implementing [`FileProvider`].
#[derive(Clone, Debug)]
pub struct FixtureTree {
    nodes: Vec<TreeNode>,
    times: FixtureTimes,
    cwd: NodeId,
}

impl FixtureTree {
    /// Creates an empty read-only tree containing only `/` (mode `0o755`).
    ///
    /// # Errors
    /// Returns [`TreeBuildError::OutOfMemory`] if allocation fails.
    pub fn new() -> Result<Self, TreeBuildError> {
        let mut nodes = Vec::new();
        nodes
            .try_reserve(1)
            .map_err(|_| TreeBuildError::OutOfMemory)?;
        nodes.push(TreeNode {
            ino: 1,
            kind: NodeKind::Directory,
            mode: 0o755,
            parent: 0,
            data: Vec::new(),
            children: Vec::new(),
        });
        Ok(Self {
            nodes,
            times: FixtureTimes::default(),
            cwd: NodeId(NonZeroU64::MIN),
        })
    }

    /// Inserts one directory, regular file, or null device under an existing
    /// parent directory.
    ///
    /// # Errors
    /// Returns [`TreeBuildError`] for invalid paths, missing parents,
    /// duplicates, or allocation failure.
    pub fn add(&mut self, entry: TreeEntry<'_>) -> Result<NodeId, TreeBuildError> {
        let rest = entry
            .path
            .strip_prefix(b"/")
            .ok_or(TreeBuildError::InvalidPath)?;
        if rest.is_empty() || rest.ends_with(b"/") {
            return Err(TreeBuildError::InvalidPath);
        }
        let pos_slash = entry.path.iter().rposition(|&b| b == b'/');
        let (parent_path, leaf) = match pos_slash {
            Some(0) => (&b"/"[..], rest),
            Some(p) => (
                entry.path.get(..p).ok_or(TreeBuildError::InvalidPath)?,
                entry.path.get(p + 1..).ok_or(TreeBuildError::InvalidPath)?,
            ),
            None => return Err(TreeBuildError::InvalidPath),
        };
        if leaf.is_empty() || leaf == b"." || leaf == b".." || leaf.len() > NAME_MAX {
            return Err(TreeBuildError::InvalidPath);
        }
        let parent_idx = self.dir_index(parent_path)?;
        let name = copy_bytes(leaf)?;
        let data = match entry.kind {
            NodeKind::RegularFile => copy_bytes(entry.data)?,
            NodeKind::Directory | NodeKind::NullDevice => Vec::new(),
        };

        let parent = self
            .nodes
            .get(parent_idx)
            .ok_or(TreeBuildError::MissingParent)?;
        let pos = parent
            .children
            .partition_point(|(n, _)| n.as_slice() < name.as_slice());
        if parent
            .children
            .get(pos)
            .is_some_and(|(n, _)| n.as_slice() == name.as_slice())
        {
            return Err(TreeBuildError::DuplicatePath);
        }

        let child_idx = self.nodes.len();
        let ino = u64::try_from(child_idx + 1).map_err(|_| TreeBuildError::OutOfMemory)?;
        let node_id = NodeId::new(ino).ok_or(TreeBuildError::OutOfMemory)?;
        self.nodes
            .try_reserve(1)
            .map_err(|_| TreeBuildError::OutOfMemory)?;
        if let Some(parent_mut) = self.nodes.get_mut(parent_idx) {
            parent_mut
                .children
                .try_reserve(1)
                .map_err(|_| TreeBuildError::OutOfMemory)?;
        }
        self.nodes.push(TreeNode {
            ino,
            kind: entry.kind,
            mode: entry.mode,
            parent: parent_idx,
            data,
            children: Vec::new(),
        });
        if let Some(parent_mut) = self.nodes.get_mut(parent_idx) {
            parent_mut.children.insert(pos, (name, child_idx));
        }
        Ok(node_id)
    }

    /// Sets the initial working directory to an existing directory path.
    ///
    /// # Errors
    /// Returns [`TreeBuildError::MissingParent`] if `path` is not a directory.
    pub fn set_cwd(&mut self, path: &[u8]) -> Result<NodeId, TreeBuildError> {
        let idx = self.dir_index(path)?;
        let node = Self::id_for_index(idx).map_err(|_| TreeBuildError::MissingParent)?;
        self.cwd = node;
        Ok(node)
    }

    fn dir_index(&self, path: &[u8]) -> Result<usize, TreeBuildError> {
        let PathLookup::Found { node, .. } =
            resolve_path(self, self.root(), path).map_err(|_| TreeBuildError::MissingParent)?
        else {
            return Err(TreeBuildError::MissingParent);
        };
        if self.kind(node) != Ok(NodeKind::Directory) {
            return Err(TreeBuildError::MissingParent);
        }
        usize::try_from(node.raw() - 1).map_err(|_| TreeBuildError::MissingParent)
    }

    pub fn set_times(&mut self, times: FixtureTimes) {
        self.times = times;
    }

    pub const fn initial_cwd(&self) -> NodeId {
        self.cwd
    }

    fn node_at(&self, id: NodeId) -> Result<&TreeNode, Errno> {
        let idx = usize::try_from(id.raw() - 1).map_err(|_| Errno::Enoent)?;
        self.nodes.get(idx).ok_or(Errno::Enoent)
    }

    fn id_for_index(index: usize) -> Result<NodeId, Errno> {
        u64::try_from(index + 1)
            .ok()
            .and_then(NodeId::new)
            .ok_or(Errno::Enoent)
    }
}

fn copy_bytes(src: &[u8]) -> Result<Vec<u8>, TreeBuildError> {
    let mut out = Vec::new();
    out.try_reserve_exact(src.len())
        .map_err(|_| TreeBuildError::OutOfMemory)?;
    out.extend_from_slice(src);
    Ok(out)
}

impl FileProvider for FixtureTree {
    fn root(&self) -> NodeId {
        NodeId(NonZeroU64::MIN)
    }

    fn kind(&self, node: NodeId) -> Result<NodeKind, Errno> {
        Ok(self.node_at(node)?.kind)
    }

    fn lookup_child(&self, dir: NodeId, name: &[u8]) -> Result<NodeId, Errno> {
        let node = self.node_at(dir)?;
        if node.kind != NodeKind::Directory {
            return Err(Errno::Enotdir);
        }
        let idx = node
            .children
            .binary_search_by(|(e, _)| e.as_slice().cmp(name))
            .map_err(|_| Errno::Enoent)?;
        Self::id_for_index(node.children.get(idx).ok_or(Errno::Enoent)?.1)
    }

    fn parent(&self, dir: NodeId) -> Result<NodeId, Errno> {
        let node = self.node_at(dir)?;
        if node.kind != NodeKind::Directory {
            return Err(Errno::Enotdir);
        }
        Self::id_for_index(node.parent)
    }

    fn stat(&self, node: NodeId) -> Result<LinuxStat, Errno> {
        let entry = self.node_at(node)?;
        let (ft, nlink, rdev, size, blocks) = match entry.kind {
            NodeKind::Directory => {
                let subdirs = entry
                    .children
                    .iter()
                    .filter(|(_, i)| {
                        self.nodes
                            .get(*i)
                            .is_some_and(|c| c.kind == NodeKind::Directory)
                    })
                    .count();
                let size = i64::try_from(entry.children.len() + 2).unwrap_or(2) * 20;
                (S_IFDIR, u64::try_from(subdirs + 2).unwrap_or(2), 0, size, 0)
            }
            NodeKind::RegularFile => {
                let size = i64::try_from(entry.data.len()).unwrap_or(i64::MAX);
                let blocks =
                    i64::try_from(entry.data.len().div_ceil(4_096) * 8).unwrap_or(i64::MAX);
                (S_IFREG, 1, 0, size, blocks)
            }
            NodeKind::NullDevice => (S_IFCHR, 1, NULL_DEVICE_RDEV, 0, 0),
        };
        Ok(LinuxStat {
            st_dev: FIXTURE_ST_DEV,
            st_ino: entry.ino,
            st_nlink: nlink,
            st_mode: ft | u32::from(entry.mode),
            st_rdev: rdev,
            st_size: size,
            st_blksize: STAT_BLKSIZE,
            st_blocks: blocks,
            st_atime: self.times.sec,
            st_atime_nsec: self.times.nsec,
            st_mtime: self.times.sec,
            st_mtime_nsec: self.times.nsec,
            st_ctime: self.times.sec,
            st_ctime_nsec: self.times.nsec,
            ..LinuxStat::default()
        })
    }

    fn read_at(&self, req: FileRead, dst: &mut [u8]) -> Result<usize, Errno> {
        let entry = self.node_at(req.node)?;
        match entry.kind {
            NodeKind::Directory => return Err(Errno::Eisdir),
            NodeKind::NullDevice => return Err(Errno::Einval),
            NodeKind::RegularFile => {}
        }
        let Ok(start) = usize::try_from(req.offset) else {
            return Ok(0);
        };
        let Some(rem) = entry.data.get(start..) else {
            return Ok(0);
        };
        let n = rem.len().min(dst.len());
        if let (Some(src), Some(out)) = (rem.get(..n), dst.get_mut(..n)) {
            out.copy_from_slice(src);
            return Ok(n);
        }
        Ok(0)
    }

    fn dir_entry(
        &self,
        at: DirCursor,
        name_buf: &mut [u8; NAME_MAX],
    ) -> Result<Option<DirEntryInfo>, Errno> {
        let entry = self.node_at(at.dir)?;
        if entry.kind != NodeKind::Directory {
            return Err(Errno::Enotdir);
        }
        let (ino, kind, name): (u64, NodeKind, &[u8]) = match at.index {
            0 => (entry.ino, NodeKind::Directory, b"."),
            1 => (
                self.nodes.get(entry.parent).map_or(entry.ino, |p| p.ino),
                NodeKind::Directory,
                b"..",
            ),
            idx => {
                let Some((name, child_idx)) = entry.children.get(idx - 2) else {
                    return Ok(None);
                };
                let Some(child) = self.nodes.get(*child_idx) else {
                    return Ok(None);
                };
                (child.ino, child.kind, name.as_slice())
            }
        };
        name_buf
            .get_mut(..name.len())
            .ok_or(Errno::Enametoolong)?
            .copy_from_slice(name);
        Ok(Some(DirEntryInfo {
            ino,
            kind,
            name_len: name.len(),
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathLookup {
    Found {
        node: NodeId,
        trailing_slash: bool,
    },
    Missing {
        parent: NodeId,
        trailing_slash: bool,
    },
}

/// Resolves a guest byte path relative to `cwd` (or root if starting with `/`)
/// using rooted `..` and Linux intermediate-component error order.
///
/// # Errors
/// Returns [`Errno::Enoent`], [`Errno::Enotdir`], or [`Errno::Enametoolong`].
pub fn resolve_path<P: FileProvider>(
    provider: &P,
    cwd: NodeId,
    path: &[u8],
) -> Result<PathLookup, Errno> {
    if path.is_empty() {
        return Err(Errno::Enoent);
    }
    let trailing_slash = path.last() == Some(&b'/');
    let mut cur = if path.first() == Some(&b'/') {
        provider.root()
    } else {
        cwd
    };
    let mut parts = path.split(|&b| b == b'/').filter(|p| !p.is_empty());
    let Some(mut part) = parts.next() else {
        return Ok(PathLookup::Found {
            node: cur,
            trailing_slash,
        });
    };

    loop {
        let next = parts.next();
        if provider.kind(cur)? != NodeKind::Directory {
            return Err(Errno::Enotdir);
        }
        if part.len() > NAME_MAX {
            return Err(Errno::Enametoolong);
        }
        let step = if part == b"." {
            Ok(cur)
        } else if part == b".." {
            provider.parent(cur)
        } else {
            provider.lookup_child(cur, part)
        };
        match (step, next) {
            (Ok(node), Some(following)) => {
                cur = node;
                part = following;
            }
            (Ok(node), None) => {
                return Ok(PathLookup::Found {
                    node,
                    trailing_slash,
                });
            }
            (Err(Errno::Enoent), None) => {
                return Ok(PathLookup::Missing {
                    parent: cur,
                    trailing_slash,
                });
            }
            (Err(err), _) => return Err(err),
        }
    }
}

/// Guest standard output stream selected by fd 1 or fd 2.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AccessMode {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

impl AccessMode {
    /// Decodes Linux `O_RDONLY`, `O_WRONLY`, or `O_RDWR`, rejecting access
    /// mode 3 with [`Errno::Einval`] under this narrow profile.
    ///
    /// # Errors
    /// Returns [`Errno::Einval`] when `flags & O_ACCMODE == 3`.
    pub const fn from_open_flags(flags: u32) -> Result<Self, Errno> {
        match flags & O_ACCMODE {
            O_RDONLY => Ok(Self::ReadOnly),
            O_WRONLY => Ok(Self::WriteOnly),
            O_RDWR => Ok(Self::ReadWrite),
            _ => Err(Errno::Einval),
        }
    }
    pub const fn is_readable(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cloexec {
    Clear,
    Set,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AppendMode {
    Normal,
    Append,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenTarget {
    File(NodeId),
    Directory(NodeId),
    Null,
    Stream(OutputStream),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct OpenFileDescription {
    pub target: OpenTarget,
    pub access: AccessMode,
    pub append: AppendMode,
    pub offset: u64,
    pub dir_cursor: usize,
}

/// One descriptor slot storing its open file description and `FD_CLOEXEC`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FdEntry {
    pub desc: OpenFileDescription,
    pub cloexec: Cloexec,
}

/// Bounded file-descriptor table with separate descriptor and open-file limits.
#[derive(Clone, Debug)]
pub struct FdTable {
    slots: Vec<Option<FdEntry>>,
    max_open_files: usize,
    open_count: usize,
}

impl FdTable {
    /// Creates a bounded table with fd 0 on null, fd 1 on stdout, fd 2 on stderr.
    ///
    /// # Errors
    /// Returns [`Errno::Einval`] if either limit is below 3 or [`Errno::Enomem`].
    pub fn new_stdio(max_fds: usize, max_open_files: usize) -> Result<Self, Errno> {
        if max_fds < 3 || max_open_files < 3 {
            return Err(Errno::Einval);
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(max_fds)
            .map_err(|_| Errno::Enomem)?;
        slots.resize(max_fds, None);

        let mut table = Self {
            slots,
            max_open_files,
            open_count: 0,
        };
        for (target, access) in [
            (OpenTarget::Null, AccessMode::ReadOnly),
            (
                OpenTarget::Stream(OutputStream::Stdout),
                AccessMode::WriteOnly,
            ),
            (
                OpenTarget::Stream(OutputStream::Stderr),
                AccessMode::WriteOnly,
            ),
        ] {
            let _ = table.open_new(FdEntry {
                desc: OpenFileDescription {
                    target,
                    access,
                    append: AppendMode::Normal,
                    offset: 0,
                    dir_cursor: 0,
                },
                cloexec: Cloexec::Clear,
            })?;
        }
        Ok(table)
    }

    fn free_slot(&self) -> Result<usize, Errno> {
        let idx = self
            .slots
            .iter()
            .position(Option::is_none)
            .ok_or(Errno::Emfile)?;
        if self.open_count >= self.max_open_files {
            return Err(Errno::Enfile);
        }
        Ok(idx)
    }

    fn entry_mut(&mut self, fd: i32) -> Result<&mut FdEntry, Errno> {
        let idx = usize::try_from(fd).map_err(|_| Errno::Ebadf)?;
        self.slots
            .get_mut(idx)
            .and_then(Option::as_mut)
            .ok_or(Errno::Ebadf)
    }

    /// Checks free capacity, reporting `EMFILE` before `ENFILE`.
    ///
    /// # Errors
    /// Returns [`Errno::Emfile`] or [`Errno::Enfile`].
    pub fn check_capacity(&self) -> Result<(), Errno> {
        let _ = self.free_slot()?;
        Ok(())
    }

    pub(crate) fn open_new(&mut self, entry: FdEntry) -> Result<i32, Errno> {
        let idx = self.free_slot()?;
        let fd = i32::try_from(idx).map_err(|_| Errno::Emfile)?;
        if let Some(slot) = self.slots.get_mut(idx) {
            *slot = Some(entry);
            self.open_count = self.open_count.saturating_add(1);
        }
        Ok(fd)
    }

    /// # Errors
    /// Returns [`Errno::Ebadf`] if `fd` is negative or not open.
    pub fn get(&self, fd: i32) -> Result<&FdEntry, Errno> {
        let idx = usize::try_from(fd).map_err(|_| Errno::Ebadf)?;
        self.slots
            .get(idx)
            .and_then(Option::as_ref)
            .ok_or(Errno::Ebadf)
    }

    /// # Errors
    /// Returns [`Errno::Ebadf`] if `fd` is negative or not open.
    pub fn get_description_mut(&mut self, fd: i32) -> Result<&mut OpenFileDescription, Errno> {
        Ok(&mut self.entry_mut(fd)?.desc)
    }

    /// # Errors
    /// Returns [`Errno::Ebadf`] if `fd` is negative or not open.
    pub fn set_cloexec(&mut self, fd: i32, cloexec: Cloexec) -> Result<(), Errno> {
        self.entry_mut(fd)?.cloexec = cloexec;
        Ok(())
    }

    /// # Errors
    /// Returns [`Errno::Ebadf`] if `fd` is negative or not open.
    pub fn close(&mut self, fd: i32) -> Result<(), Errno> {
        let idx = usize::try_from(fd).map_err(|_| Errno::Ebadf)?;
        let _ = self
            .slots
            .get_mut(idx)
            .ok_or(Errno::Ebadf)?
            .take()
            .ok_or(Errno::Ebadf)?;
        self.open_count = self.open_count.saturating_sub(1);
        Ok(())
    }

    pub const fn open_fd_count(&self) -> usize {
        self.open_count
    }

    pub fn max_fds(&self) -> usize {
        self.slots.len()
    }
}

/// Output adapter routing guest writes on fd 1 (stdout) and fd 2 (stderr).
///
/// Implementations must never return a byte count greater than `data.len()`.
pub trait ByteSink {
    /// Writes up to `data.len()` bytes to `stream` and returns the accepted
    /// count (`<= data.len()`).
    ///
    /// # Errors
    /// Returns a Linux [`Errno`] if no bytes could be written.
    fn write(&mut self, stream: OutputStream, data: &[u8]) -> Result<usize, Errno>;
}

/// Bounded in-memory capture buffer for one output stream.
#[derive(Clone, Debug)]
pub struct BoundedSink {
    bytes: Vec<u8>,
    capacity: usize,
}

impl BoundedSink {
    pub const fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::new(),
            capacity,
        }
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Appends up to `data.len()` bytes within `capacity`.
    ///
    /// # Errors
    /// Returns [`Errno::Enospc`] when full or [`Errno::Enomem`] on allocation failure.
    pub fn push(&mut self, data: &[u8]) -> Result<usize, Errno> {
        if data.is_empty() {
            return Ok(0);
        }
        let rem = self.capacity.saturating_sub(self.bytes.len());
        if rem == 0 {
            return Err(Errno::Enospc);
        }
        let take = data.len().min(rem);
        let slice = data.get(..take).ok_or(Errno::Eio)?;
        self.bytes.try_reserve(take).map_err(|_| Errno::Enomem)?;
        self.bytes.extend_from_slice(slice);
        Ok(take)
    }
}

/// Paired stdout and stderr capture buffers implementing [`ByteSink`].
#[derive(Clone, Debug)]
pub struct CaptureSinks {
    pub stdout: BoundedSink,
    pub stderr: BoundedSink,
}

impl CaptureSinks {
    pub const fn new(stdout_capacity: usize, stderr_capacity: usize) -> Self {
        Self {
            stdout: BoundedSink::new(stdout_capacity),
            stderr: BoundedSink::new(stderr_capacity),
        }
    }
}

impl ByteSink for CaptureSinks {
    fn write(&mut self, stream: OutputStream, data: &[u8]) -> Result<usize, Errno> {
        match stream {
            OutputStream::Stdout => self.stdout.push(data),
            OutputStream::Stderr => self.stderr.push(data),
        }
    }
}
