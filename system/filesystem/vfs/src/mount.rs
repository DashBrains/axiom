//! One file system mounted at a directory of another: the smallest step
//! toward a namespace with more than one volume.
//!
//! [`Mounted`] is itself a [`FileSystem`]. It tags every node id with its
//! volume in the top byte, so open-file descriptions and directory handles
//! carry the volume without knowing about it. The mount point is a real
//! (empty) directory in the first file system; looking it up yields the
//! second file system's root instead, so its own contents are unreachable.
//! The mount point can be neither removed nor renamed, and nothing moves
//! between volumes.

use abi::AxiomError;

use crate::{EntryName, FileSystem, NodeId, NodeKind, Position, Stat};

const TAG_SHIFT: u32 = 56;
const FIRST: u64 = 0;
const SECOND: u64 = 1;

fn tag(volume: u64, inner: NodeId) -> Result<NodeId, AxiomError> {
    let raw = inner.to_raw();
    if raw >> TAG_SHIFT != 0 {
        // A backend broke the contract (top byte zero).
        return Err(AxiomError::Corrupted);
    }
    Ok(NodeId::from_raw((volume << TAG_SHIFT) | raw))
}

fn untag(node: NodeId) -> (u64, NodeId) {
    let raw = node.to_raw();
    (
        raw >> TAG_SHIFT,
        NodeId::from_raw(raw & ((1 << TAG_SHIFT) - 1)),
    )
}

enum Volume {
    First(NodeId),
    Second(NodeId),
}

/// `first`, with `second` (if mounted) at one directory of it.
pub struct Mounted<A, B> {
    first: A,
    second: Option<(B, NodeId)>,
    /// How many nodes of `second` may be open at once. The volume itself counts
    /// them ([`FileSystem::open_count`]), so there is no second count to keep.
    second_limit: usize,
}

impl<A: FileSystem, B: FileSystem> Mounted<A, B> {
    /// `first` alone. At most `second_limit` nodes of a file system that is
    /// mounted later can be open at once.
    pub const fn new(first: A, second_limit: usize) -> Self {
        Self {
            first,
            second: None,
            second_limit,
        }
    }

    pub fn first(&self) -> &A {
        &self.first
    }

    pub fn first_mut(&mut self) -> &mut A {
        &mut self.first
    }

    pub fn second(&self) -> Option<&B> {
        self.second.as_ref().map(|(second, _)| second)
    }

    /// The second volume and its local node, if this node belongs to it.
    pub fn on_second(&self, node: NodeId) -> Option<(&B, NodeId)> {
        let (volume, inner) = untag(node);
        if volume == SECOND {
            return self.second().map(|second| (second, inner));
        }
        None
    }

    /// Mounts `second` at the directory `name` in the first file system's
    /// root. The directory must exist and be empty, and nothing may be
    /// mounted yet. The mount point stays pinned while mounted.
    ///
    /// # Errors
    ///
    /// `Busy` if a file system is already mounted, `NotFound` for a missing
    /// mount point, `NotDirectory` if it is a file, and `NotEmpty` if it
    /// has entries.
    pub fn mount(&mut self, second: B, name: &str) -> Result<(), AxiomError> {
        if self.second.is_some() {
            return Err(AxiomError::Busy);
        }
        let root = self.first.root();
        let point = self.first.lookup(root, name)?;
        let stat = self.first.stat(point)?;
        if stat.kind != NodeKind::Directory {
            return Err(AxiomError::NotDirectory);
        }
        if stat.size != 0 {
            return Err(AxiomError::NotEmpty);
        }
        self.first.open(point)?;
        self.second = Some((second, point));
        Ok(())
    }

    fn volume(&self, node: NodeId) -> Result<Volume, AxiomError> {
        match untag(node) {
            (FIRST, inner) => Ok(Volume::First(inner)),
            (SECOND, inner) if self.second.is_some() => Ok(Volume::Second(inner)),
            _ => Err(AxiomError::NotFound),
        }
    }

    /// Takes the second file system out again. Refused (`Busy`) while
    /// anything still has a node of it pinned.
    ///
    /// # Errors
    ///
    /// `NotFound` if nothing is mounted, and `Busy` while nodes are pinned.
    pub fn unmount(&mut self) -> Result<B, AxiomError> {
        let (second, point) = self.second.take().ok_or(AxiomError::NotFound)?;
        if second.open_count() != 0 {
            self.second = Some((second, point));
            return Err(AxiomError::Busy);
        }
        self.first.close(point);
        Ok(second)
    }

    fn second_mut(&mut self) -> Result<&mut B, AxiomError> {
        self.second
            .as_mut()
            .map(|(second, _)| second)
            .ok_or(AxiomError::NotFound)
    }

    fn second_ref(&self) -> Result<&B, AxiomError> {
        self.second().ok_or(AxiomError::NotFound)
    }

    /// Whether `name` in the first file system's directory `dir` is the
    /// mount point.
    fn is_mount_point(&self, dir: NodeId, name: &str) -> bool {
        match (&self.second, self.first.lookup(dir, name)) {
            (Some((_, point)), Ok(node)) => node == *point,
            _ => false,
        }
    }
}

impl<A: FileSystem, B: FileSystem> FileSystem for Mounted<A, B> {
    fn root(&self) -> NodeId {
        // The first file system's ids carry tag 0, so this cannot fail.
        tag(FIRST, self.first.root()).unwrap_or(NodeId::from_raw(0))
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) => {
                let node = self.first.lookup(dir, name)?;
                match &self.second {
                    Some((second, point)) if node == *point => tag(SECOND, second.root()),
                    _ => tag(FIRST, node),
                }
            }
            Volume::Second(dir) => tag(SECOND, self.second_ref()?.lookup(dir, name)?),
        }
    }

    fn open(&mut self, node: NodeId) -> Result<(), AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.open(node),
            Volume::Second(inner) => {
                self.check_room(node)?;
                self.second_mut()?.open(inner)
            }
        }
    }

    fn open_count(&self) -> usize {
        let second = self.second().map_or(0, B::open_count);
        self.first.open_count() + second
    }

    fn check_room(&self, node: NodeId) -> Result<(), AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.check_room(node),
            Volume::Second(node) => {
                let second = self.second_ref()?;
                if second.open_count() >= self.second_limit {
                    return Err(AxiomError::OutOfMemory);
                }
                second.check_room(node)
            }
        }
    }

    fn close(&mut self, node: NodeId) {
        match self.volume(node) {
            Ok(Volume::First(node)) => self.first.close(node),
            Ok(Volume::Second(node)) => {
                if let Ok(second) = self.second_mut() {
                    second.close(node);
                }
            }
            Err(_) => {}
        }
    }

    fn stat(&self, node: NodeId) -> Result<Stat, AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.stat(node),
            Volume::Second(node) => self.second_ref()?.stat(node),
        }
    }

    fn read(&self, at: Position, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        match self.volume(at.node)? {
            Volume::First(node) => self.first.read(Position::new(node, at.offset), buffer),
            Volume::Second(node) => self
                .second_ref()?
                .read(Position::new(node, at.offset), buffer),
        }
    }

    fn readdir(
        &self,
        at: Position,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
        match self.volume(at.node)? {
            Volume::First(dir) => self.first.readdir(Position::new(dir, at.offset), name),
            Volume::Second(dir) => self
                .second_ref()?
                .readdir(Position::new(dir, at.offset), name),
        }
    }

    fn create(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) => tag(FIRST, self.first.create(dir, name)?),
            Volume::Second(dir) => tag(SECOND, self.second_mut()?.create(dir, name)?),
        }
    }

    fn mkdir(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) => tag(FIRST, self.first.mkdir(dir, name)?),
            Volume::Second(dir) => tag(SECOND, self.second_mut()?.mkdir(dir, name)?),
        }
    }

    fn write(&mut self, at: Position, data: &[u8]) -> Result<usize, AxiomError> {
        match self.volume(at.node)? {
            Volume::First(node) => self.first.write(Position::new(node, at.offset), data),
            Volume::Second(node) => self
                .second_mut()?
                .write(Position::new(node, at.offset), data),
        }
    }

    fn truncate(&mut self, node: NodeId, size: u64) -> Result<(), AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.truncate(node, size),
            Volume::Second(node) => self.second_mut()?.truncate(node, size),
        }
    }

    fn unlink(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) if self.is_mount_point(dir, name) => Err(AxiomError::IsDirectory),
            Volume::First(dir) => self.first.unlink(dir, name),
            Volume::Second(dir) => self.second_mut()?.unlink(dir, name),
        }
    }

    fn rmdir(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) if self.is_mount_point(dir, name) => Err(AxiomError::Busy),
            Volume::First(dir) => self.first.rmdir(dir, name),
            Volume::Second(dir) => self.second_mut()?.rmdir(dir, name),
        }
    }

    fn sync(&mut self, node: NodeId) -> Result<(), AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.sync(node),
            Volume::Second(node) => self.second_mut()?.sync(node),
        }
    }

    fn rename(&mut self, from: EntryName<'_>, to: EntryName<'_>) -> Result<(), AxiomError> {
        match (self.volume(from.dir)?, self.volume(to.dir)?) {
            (Volume::First(from_dir), Volume::First(to_dir)) => {
                if self.is_mount_point(from_dir, from.name) || self.is_mount_point(to_dir, to.name)
                {
                    return Err(AxiomError::Busy);
                }
                self.first.rename(
                    EntryName::new(from_dir, from.name),
                    EntryName::new(to_dir, to.name),
                )
            }
            (Volume::Second(from_dir), Volume::Second(to_dir)) => self.second_mut()?.rename(
                EntryName::new(from_dir, from.name),
                EntryName::new(to_dir, to.name),
            ),
            // Nothing moves between volumes.
            (Volume::First(_), Volume::Second(_)) | (Volume::Second(_), Volume::First(_)) => {
                Err(AxiomError::Unsupported)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BLOCK_SIZE, Limits, Location, OpenOptions, RamFs, Rename, mkdir, open, rename, rmdir,
        unlink,
    };

    const LIMITS: Limits = Limits {
        nodes: 32,
        data_bytes: 16 * BLOCK_SIZE as u64,
        file_size: 4 * BLOCK_SIZE as u64,
        entries_per_directory: 16,
    };
    /// Nodes of the second volume that can be open.
    const OPEN: usize = 3;

    fn volume_with(file: &str, contents: &[u8]) -> RamFs {
        let mut fs = RamFs::new(LIMITS).unwrap();
        let root = fs.root();
        let options = OpenOptions {
            create: true,
            ..OpenOptions::default()
        };
        let (node, _) = open(&mut fs, Location::new(root, file.as_bytes()), options).unwrap();
        fs.write(Position::new(node, 0), contents).unwrap();
        fs.close(node);
        fs
    }

    fn mounted() -> Mounted<RamFs, RamFs> {
        let mut first = volume_with("local.txt", b"first");
        let root = first.root();
        mkdir(&mut first, root, b"mnt").unwrap();
        let mut second = volume_with("remote.txt", b"second");
        let root = second.root();
        mkdir(&mut second, root, b"sub").unwrap();
        let mut ns = Mounted::new(first, OPEN);
        ns.mount(second, "mnt").unwrap();
        ns
    }

    fn read_path(ns: &mut Mounted<RamFs, RamFs>, path: &str) -> Result<Vec<u8>, AxiomError> {
        let root = ns.root();
        let (node, _) = open(
            ns,
            Location::new(root, path.as_bytes()),
            OpenOptions::default(),
        )?;
        let mut buffer = [0u8; 64];
        let count = ns.read(Position::new(node, 0), &mut buffer);
        ns.close(node);
        Ok(buffer[..count?].to_vec())
    }

    #[test]
    fn paths_cross_into_the_mounted_volume() {
        let mut ns = mounted();
        assert_eq!(read_path(&mut ns, "local.txt").unwrap(), b"first");
        assert_eq!(read_path(&mut ns, "/mnt/remote.txt").unwrap(), b"second");
        assert_eq!(
            read_path(&mut ns, "mnt/sub/../remote.txt").unwrap(),
            b"second"
        );
        assert_eq!(
            read_path(&mut ns, "mnt/local.txt"),
            Err(AxiomError::NotFound)
        );
        let root = ns.root();
        let mnt = ns.lookup(root, "mnt").unwrap();
        assert_eq!(mnt.to_raw() >> TAG_SHIFT, SECOND);
        assert_eq!(ns.stat(mnt).unwrap().kind, NodeKind::Directory);
        assert_eq!(
            ns.stat(mnt).unwrap().size,
            2,
            "the mounted root's entries, not the mount point's"
        );
        // The mount point lists as a directory in the first volume.
        let mut name = [0u8; 64];
        let listed: Vec<_> = (0..)
            .map_while(|i| {
                ns.readdir(Position::new(root, i), &mut name)
                    .unwrap()
                    .map(|(kind, len)| (String::from_utf8(name[..len].to_vec()).unwrap(), kind))
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("local.txt".into(), NodeKind::File),
                ("mnt".into(), NodeKind::Directory)
            ]
        );
    }

    #[test]
    fn ids_are_distinct_across_volumes_and_unknown_tags_are_not_found() {
        let mut ns = mounted();
        let root = ns.root();
        let (local, _) = open(
            &mut ns,
            Location::new(root, b"local.txt"),
            OpenOptions::default(),
        )
        .unwrap();
        let (remote, _) = open(
            &mut ns,
            Location::new(root, b"mnt/remote.txt"),
            OpenOptions::default(),
        )
        .unwrap();
        assert_ne!(local, remote);
        assert_eq!(
            untag(local).1,
            untag(remote).1,
            "same inner id, different volume"
        );
        assert_eq!(ns.second().unwrap().usage().pins, 1);
        ns.close(remote);
        assert_eq!(ns.second().unwrap().usage().pins, 0);
        assert_eq!(
            ns.stat(NodeId::from_raw(7 << TAG_SHIFT)),
            Err(AxiomError::NotFound)
        );
        assert_eq!(
            ns.stat(NodeId::from_raw((1 << TAG_SHIFT) | 0xffff)),
            Err(AxiomError::NotFound)
        );
        ns.close(NodeId::from_raw(9 << TAG_SHIFT)); // ignored
        ns.close(local);
    }

    #[test]
    fn the_mount_point_cannot_be_removed_renamed_or_crossed() {
        let mut ns = mounted();
        let root = ns.root();
        assert_eq!(rmdir(&mut ns, root, b"mnt"), Err(AxiomError::Busy));
        assert_eq!(unlink(&mut ns, root, b"mnt"), Err(AxiomError::IsDirectory));
        assert_eq!(
            rename(
                &mut ns,
                Rename {
                    base: root,
                    from: b"mnt",
                    to: b"other"
                }
            ),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            rename(
                &mut ns,
                Rename {
                    base: root,
                    from: b"local.txt",
                    to: b"mnt"
                }
            ),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            rename(
                &mut ns,
                Rename {
                    base: root,
                    from: b"local.txt",
                    to: b"mnt/moved"
                }
            ),
            Err(AxiomError::Unsupported)
        );
        assert_eq!(
            rename(
                &mut ns,
                Rename {
                    base: root,
                    from: b"mnt/remote.txt",
                    to: b"moved"
                }
            ),
            Err(AxiomError::Unsupported)
        );
        // Within each volume, everything works as usual.
        rename(
            &mut ns,
            Rename {
                base: root,
                from: b"mnt/remote.txt",
                to: b"mnt/sub/remote.txt",
            },
        )
        .unwrap();
        assert_eq!(read_path(&mut ns, "mnt/sub/remote.txt").unwrap(), b"second");
        rename(
            &mut ns,
            Rename {
                base: root,
                from: b"local.txt",
                to: b"renamed.txt",
            },
        )
        .unwrap();
        mkdir(&mut ns, root, b"mnt/new").unwrap();
        assert_eq!(ns.second().unwrap().usage().directories, 3);
        ns.first().check().unwrap();
        ns.second().unwrap().check().unwrap();
    }

    #[test]
    fn mounting_requires_an_empty_directory_once() {
        let mut first = volume_with("file", b"x");
        let root = first.root();
        mkdir(&mut first, root, b"full").unwrap();
        let full = first.lookup(root, "full").unwrap();
        first.create(full, "inside").unwrap();
        let mut ns: Mounted<RamFs, RamFs> = Mounted::new(first, OPEN);
        let second = || RamFs::new(LIMITS).unwrap();
        assert_eq!(ns.mount(second(), "missing"), Err(AxiomError::NotFound));
        assert_eq!(ns.mount(second(), "file"), Err(AxiomError::NotDirectory));
        assert_eq!(ns.mount(second(), "full"), Err(AxiomError::NotEmpty));
        let root = ns.root();
        mkdir(&mut ns, root, b"empty").unwrap();
        ns.mount(second(), "empty").unwrap();
        assert_eq!(ns.mount(second(), "empty"), Err(AxiomError::Busy));
        assert_eq!(ns.first().usage().pins, 1, "the mount point is pinned");
    }

    #[test]
    fn unmount_refuses_while_pinned_and_releases_the_point() {
        let mut ns = mounted();
        let root = ns.root();
        let (remote, _) = open(
            &mut ns,
            Location::new(root, b"mnt/remote.txt"),
            OpenOptions::default(),
        )
        .unwrap();
        assert_eq!(ns.unmount().err(), Some(AxiomError::Busy));
        assert!(ns.second().is_some(), "still mounted");
        ns.close(remote);
        let second = ns.unmount().unwrap();
        assert_eq!(second.usage().pins, 0);
        assert_eq!(ns.first().usage().pins, 0, "the mount point is released");
        assert_eq!(
            read_path(&mut ns, "mnt/remote.txt"),
            Err(AxiomError::NotFound)
        );
        ns.mount(second, "mnt").unwrap();
        assert_eq!(read_path(&mut ns, "mnt/remote.txt").unwrap(), b"second");
        assert_eq!(ns.sync(remote), Ok(()), "RamFs has nothing to sync");
    }

    #[test]
    fn a_full_second_volume_refuses_before_it_creates() {
        let mut ns = mounted();
        let root = ns.root();
        let create = OpenOptions {
            create: true,
            ..OpenOptions::default()
        };
        let mut open_at = |path: &str, options| {
            open(&mut ns, Location::new(root, path.as_bytes()), options).map(|(node, _)| node)
        };

        // The same file twice, and a directory.
        let file = open_at("mnt/remote.txt", OpenOptions::default()).unwrap();
        open_at("mnt/remote.txt", OpenOptions::default()).unwrap();
        open_at("mnt/sub", OpenOptions::default()).unwrap();

        let full = Err(AxiomError::OutOfMemory);
        assert_eq!(open_at("mnt/new.txt", create), full);
        let truncate = OpenOptions {
            truncate: true,
            ..OpenOptions::default()
        };
        assert_eq!(open_at("mnt/remote.txt", truncate), full);
        assert_eq!(open_at("mnt/sub", OpenOptions::default()), full);
        assert_eq!(
            open_at("mnt/missing", OpenOptions::default()),
            Err(AxiomError::NotFound)
        );
        let local: Vec<_> = (0..=OPEN)
            .map(|_| open_at("local.txt", OpenOptions::default()).unwrap())
            .collect();
        let second = ns.second().unwrap();
        assert_eq!(
            second.lookup(second.root(), "new.txt").err(),
            Some(AxiomError::NotFound)
        );
        assert_eq!(second.usage().pins, OPEN);
        assert_eq!(
            ns.open_count(),
            OPEN + local.len() + 1,
            "and the mount point"
        );
        assert_eq!(ns.stat(file).unwrap().size, 6, "nothing was truncated");

        ns.close(file);
        let new = open(&mut ns, Location::new(root, b"mnt/new.txt"), create);
        assert!(new.is_ok(), "one close makes room for one");
    }

    #[test]
    fn without_a_mount_the_first_volume_is_unchanged() {
        let mut ns: Mounted<RamFs, RamFs> = Mounted::new(volume_with("a", b"1"), OPEN);
        assert_eq!(read_path(&mut ns, "a").unwrap(), b"1");
        assert!(ns.second().is_none());
        assert_eq!(
            ns.stat(NodeId::from_raw(1 << TAG_SHIFT)),
            Err(AxiomError::NotFound)
        );
    }
}
