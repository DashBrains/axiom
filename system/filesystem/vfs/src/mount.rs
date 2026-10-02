//! One file system mounted at a directory of another (M14; ADR 0017): the
//! smallest step toward a namespace with more than one volume.
//!
//! [`Mounted`] is itself a [`FileSystem`]. It tags every node id with its
//! volume in the top byte, so open-file descriptions and directory handles
//! carry the volume without knowing about it. The mount point is a real
//! (empty) directory in the first file system; looking it up yields the
//! second file system's root instead, so its own contents are unreachable.
//! The mount point can be neither removed nor renamed, and nothing moves
//! between volumes.

use abi::AxiomError;

use crate::{FileSystem, NodeId, NodeKind, Stat};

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
}

impl<A: FileSystem, B: FileSystem> Mounted<A, B> {
    pub const fn new(first: A) -> Self {
        Self {
            first,
            second: None,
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

    /// Mounts `second` at the directory `name` in the first file system's
    /// root. The directory must exist and be empty, and nothing may be
    /// mounted yet. The mount point stays pinned while mounted.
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
    /// anything still has a node of it pinned (`pins` says how many).
    pub fn unmount(&mut self, pins: impl FnOnce(&B) -> usize) -> Result<B, AxiomError> {
        let (second, point) = self.second.take().ok_or(AxiomError::NotFound)?;
        if pins(&second) != 0 {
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
            Volume::Second(node) => self.second_mut()?.open(node),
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

    fn read(&self, node: NodeId, offset: u64, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.read(node, offset, buffer),
            Volume::Second(node) => self.second_ref()?.read(node, offset, buffer),
        }
    }

    fn readdir(
        &self,
        dir: NodeId,
        index: usize,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
        match self.volume(dir)? {
            Volume::First(dir) => self.first.readdir(dir, index, name),
            Volume::Second(dir) => self.second_ref()?.readdir(dir, index, name),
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

    fn write(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<usize, AxiomError> {
        match self.volume(node)? {
            Volume::First(node) => self.first.write(node, offset, data),
            Volume::Second(node) => self.second_mut()?.write(node, offset, data),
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

    fn rename(
        &mut self,
        from_dir: NodeId,
        from_name: &str,
        to_dir: NodeId,
        to_name: &str,
    ) -> Result<(), AxiomError> {
        match (self.volume(from_dir)?, self.volume(to_dir)?) {
            (Volume::First(from), Volume::First(to)) => {
                if self.is_mount_point(from, from_name) || self.is_mount_point(to, to_name) {
                    return Err(AxiomError::Busy);
                }
                self.first.rename(from, from_name, to, to_name)
            }
            (Volume::Second(from), Volume::Second(to)) => {
                self.second_mut()?.rename(from, from_name, to, to_name)
            }
            // Nothing moves between volumes.
            _ => Err(AxiomError::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BLOCK_SIZE, Limits, OpenOptions, RamFs, mkdir, open, rename, rmdir, unlink};

    const LIMITS: Limits = Limits {
        nodes: 32,
        data_bytes: 16 * BLOCK_SIZE as u64,
        file_size: 4 * BLOCK_SIZE as u64,
        entries_per_directory: 16,
    };

    fn volume_with(file: &str, contents: &[u8]) -> RamFs {
        let mut fs = RamFs::new(LIMITS).unwrap();
        let root = fs.root();
        let options = OpenOptions {
            create: true,
            ..OpenOptions::default()
        };
        let (node, _) = open(&mut fs, root, file.as_bytes(), options).unwrap();
        fs.write(node, 0, contents).unwrap();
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
        let mut ns = Mounted::new(first);
        ns.mount(second, "mnt").unwrap();
        ns
    }

    fn read_path(ns: &mut Mounted<RamFs, RamFs>, path: &str) -> Result<Vec<u8>, AxiomError> {
        let root = ns.root();
        let (node, _) = open(ns, root, path.as_bytes(), OpenOptions::default())?;
        let mut buffer = [0u8; 64];
        let count = ns.read(node, 0, &mut buffer);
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
                ns.readdir(root, i, &mut name)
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
        let (local, _) = open(&mut ns, root, b"local.txt", OpenOptions::default()).unwrap();
        let (remote, _) = open(&mut ns, root, b"mnt/remote.txt", OpenOptions::default()).unwrap();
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
            rename(&mut ns, root, b"mnt", b"other"),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            rename(&mut ns, root, b"local.txt", b"mnt"),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            rename(&mut ns, root, b"local.txt", b"mnt/moved"),
            Err(AxiomError::Unsupported)
        );
        assert_eq!(
            rename(&mut ns, root, b"mnt/remote.txt", b"moved"),
            Err(AxiomError::Unsupported)
        );
        // Within each volume, everything works as usual.
        rename(&mut ns, root, b"mnt/remote.txt", b"mnt/sub/remote.txt").unwrap();
        assert_eq!(read_path(&mut ns, "mnt/sub/remote.txt").unwrap(), b"second");
        rename(&mut ns, root, b"local.txt", b"renamed.txt").unwrap();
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
        let mut ns: Mounted<RamFs, RamFs> = Mounted::new(first);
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
        let (remote, _) = open(&mut ns, root, b"mnt/remote.txt", OpenOptions::default()).unwrap();
        assert_eq!(ns.unmount(|b| b.usage().pins).err(), Some(AxiomError::Busy));
        assert!(ns.second().is_some(), "still mounted");
        ns.close(remote);
        let second = ns.unmount(|b| b.usage().pins).unwrap();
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
    fn without_a_mount_the_first_volume_is_unchanged() {
        let mut ns: Mounted<RamFs, RamFs> = Mounted::new(volume_with("a", b"1"));
        assert_eq!(read_path(&mut ns, "a").unwrap(), b"1");
        assert!(ns.second().is_none());
        assert_eq!(
            ns.stat(NodeId::from_raw(1 << TAG_SHIFT)),
            Err(AxiomError::NotFound)
        );
    }
}
