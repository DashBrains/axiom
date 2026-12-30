//! Changes the names of a volume and of its model, and compares every answer.

use alloc::collections::BTreeSet;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

use super::super::metadata::put_time;
use super::super::names::{Create, Link, NewNode, Remove, Rename};
use super::super::orphans::Usage;
use super::super::scan::{Answer, Question, ScanId};
use super::super::write::Reserve;
use super::super::{Handle, WriteError};
use super::bytes::{crc, le16, le32, put_split, put16, put32};
use super::life::{Cost, Life, Mounted, stamp};
use super::walk::{Node, RECORD, Tree};
use crate::cache::Budget;
use crate::extent::ExtentAt;
use crate::{BlockRead, DirStep, InodeId, InodeNumber, Kind, Lookup, Timestamp};

/// A name in a directory.
pub(super) type At<'a> = (InodeId, &'a [u8]);

/// Something new, with its owner and mode.
#[derive(Clone, Copy)]
pub(super) struct NewFile<'a> {
    pub(super) node: NewNode<'a>,
    pub(super) mode: u16,
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) reserve: Reserve,
}

impl<'a> From<NewNode<'a>> for NewFile<'a> {
    fn from(node: NewNode<'a>) -> Self {
        Self {
            node,
            mode: match node {
                NewNode::File => 0o640,
                NewNode::Directory => 0o2750,
                NewNode::Symlink(_) => 0o777,
            },
            uid: 0x0001_2345,
            gid: 0x0006_789a,
            reserve: Reserve::Keep,
        }
    }
}

const FEATURE_DIR_NLINK: u32 = 0x20;
const INDEXED: u32 = 0x1000;
const MOST_LINKS: u16 = 65_000;

/// What a change does to the inode of a directory.
struct Touch {
    id: InodeId,
    now: Timestamp,
    links: i32,
    grows: bool,
}

impl Life {
    /// The file that an inode number stands for in the model.
    pub(super) fn id(&self, number: u32) -> InodeId {
        let known = self.files.iter().find(|id| id.number.0 == number);

        known.copied().unwrap_or_else(|| InodeId {
            number: InodeNumber(number),
            generation: le32(&self.layout().record(self.start(), number), 0x64),
        })
    }

    pub(super) fn root(&self) -> InodeId {
        self.id(2)
    }

    pub(super) fn lost_found(&self) -> InodeId {
        self.id(11)
    }

    /// The file with this name in the model.
    pub(super) fn at(&self, (directory, name): At<'_>) -> Option<InodeId> {
        let key = (directory.number.0, name.to_vec());

        self.tree().names.get(&key).map(|&number| self.id(number))
    }

    pub(super) fn is_directory(&self, id: InodeId) -> bool {
        self.tree()
            .nodes
            .get(&id.number.0)
            .is_some_and(|node| node.mode >> 12 == 4)
    }

    /// Follows a scan to its answer. One that fails has ended.
    pub(super) fn ask(&mut self, question: Question<'_>) -> Result<(ScanId, Answer), WriteError> {
        let volume = self.volume.as_mut().unwrap();
        let scan = volume.scan(question)?;
        loop {
            match volume.continue_scan(scan) {
                Ok(Answer::More) => {}
                Ok(answer) => return Ok((scan, answer)),
                Err(error) => {
                    volume.end_scan(scan).unwrap();
                    return Err(error);
                }
            }
        }
    }

    /// Looks for a name. The model must give the same answer.
    pub(super) fn find(&mut self, at: At<'_>) -> Result<ScanId, WriteError> {
        let (directory, name) = at;
        let question = Question::Find {
            directory: self.handle(directory),
            name,
        };
        let (scan, answer) = self.ask(question)?;
        let indexed = self
            .tree()
            .nodes
            .get(&directory.number.0)
            .is_some_and(|node| node.flags & INDEXED != 0);
        let want = match self.at(at) {
            Some(id) => Answer::Found {
                file: self.handle(id),
                kind: kind_of(&self.tree().nodes[&id.number.0]),
            },
            None if indexed => Answer::MissingInIndex,
            None => Answer::Missing,
        };
        assert_eq!(answer, want, "{:?}", name.escape_ascii());

        Ok(scan)
    }

    /// Asks whether a directory is empty.
    pub(super) fn find_empty(&mut self, id: InodeId) -> Result<ScanId, WriteError> {
        let directory = self.handle(id);
        let (scan, answer) = self.ask(Question::Empty { directory })?;
        let is_empty = !self
            .tree()
            .names
            .keys()
            .any(|(directory, _)| *directory == id.number.0);
        assert_eq!(answer == Answer::Empty, is_empty, "{answer:?}");

        Ok(scan)
    }

    /// Asks whether `target` lies below `moved`.
    pub(super) fn find_apart(
        &mut self,
        moved: InodeId,
        target: InodeId,
    ) -> Result<ScanId, WriteError> {
        let [from, to] = [moved, target].map(|id| self.handle(id));
        let question = Question::Ancestry {
            moved: from,
            target: to,
        };
        let (scan, answer) = self.ask(question)?;
        let below = is_below(self.tree(), (moved.number.0, target.number.0));
        assert_eq!(answer == Answer::Below, below, "{answer:?}");

        Ok(scan)
    }

    fn end(&mut self, scans: &[Option<ScanId>]) {
        let volume = self.volume.as_mut().unwrap();
        for &scan in scans.iter().flatten() {
            volume.end_scan(scan).unwrap();
        }
    }

    /// Runs a change with these scans. They end with it.
    fn name_call<T>(
        &mut self,
        (what, scans): (&'static str, &[Option<ScanId>]),
        work: impl FnOnce(&mut Mounted, Timestamp) -> Result<T, WriteError>,
    ) -> Result<(T, Timestamp), WriteError> {
        let now = self.now();
        self.start_call();
        let volume = self.volume.as_mut().unwrap();
        volume.reader.device.changed.largest = 0;
        volume.most_visits = 0;
        let live = volume.scans.len();
        let done = work(volume, now);
        if done.is_err() {
            assert!(
                volume.scans.len() == live,
                "a scan ended without a change of its directory"
            );
            self.end(scans);
            return done.map(|done| (done, now));
        }

        for &scan in scans.iter().flatten() {
            assert_eq!(volume.continue_scan(scan), Err(WriteError::Stale));
        }
        let cost = self.names.entry(what).or_default();
        *cost = Cost {
            credits: cost.credits.max(volume.reader.device.changed.largest),
            visits: cost.visits.max(volume.most_visits),
        };

        done.map(|done| (done, now))
    }

    /// Creates something, as the caller of the library does.
    pub(super) fn create<'a>(
        &mut self,
        at: At<'_>,
        new: impl Into<NewFile<'a>>,
    ) -> Result<InodeId, WriteError> {
        let new = new.into();
        let (directory, name) = at;
        self.allow_writes();
        let grows = self.grows(at, None)?;
        let scan = self.find(at)?;
        let (file, now) = self.name_call((name_of(new.node), &[Some(scan)]), |volume, now| {
            volume.create(Create {
                scan,
                node: new.node,
                mode: new.mode,
                uid: new.uid,
                gid: new.gid,
                reserve: new.reserve,
                now,
            })
        })?;

        let id = file.id();
        let (record, content) = self.new_record(id, (&new, now));
        let mut tree = self.tree().clone();
        let node = Rc::new(Node::new(&record, (content, 0)));
        assert!(tree.nodes.insert(id.number.0, node).is_none());
        tree.names
            .insert((directory.number.0, name.to_vec()), id.number.0);
        let links = i32::from(new.node == NewNode::Directory);
        self.touch(
            &mut tree,
            Touch {
                id: directory,
                now,
                links,
                grows,
            },
        );
        self.add_inode(id);
        self.push(tree);

        Ok(id)
    }

    pub(super) fn link(&mut self, at: At<'_>, id: InodeId) -> Result<(), WriteError> {
        let (directory, name) = at;
        self.allow_writes();
        let grows = self.grows(at, None)?;
        let scan = self.find(at)?;
        let file = self.handle(id);
        let ((), now) = self.name_call(("link", &[Some(scan)]), |volume, now| {
            volume.link(Link {
                scan,
                file,
                reserve: Reserve::Keep,
                now,
            })
        })?;

        let mut tree = self.tree().clone();
        tree.names
            .insert((directory.number.0, name.to_vec()), id.number.0);
        self.touch(
            &mut tree,
            Touch {
                id: directory,
                now,
                links: 0,
                grows,
            },
        );
        let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
        node.links += 1;
        node.changed = stamp(now);
        self.push(tree);

        Ok(())
    }

    /// Removes a name. Returns the file if it has no other one.
    pub(super) fn remove(
        &mut self,
        at: At<'_>,
        usage: Usage,
    ) -> Result<Option<InodeId>, WriteError> {
        let (directory, name) = at;
        let scan = self.find(at)?;
        let id = self.at(at);
        let empty = match id.filter(|&id| self.is_directory(id)) {
            Some(id) => Some(self.find_empty(id).inspect_err(|_| {
                self.volume.as_mut().unwrap().end_scan(scan).unwrap();
            })?),
            None => None,
        };
        let (nameless, now) = self.name_call(("remove", &[Some(scan), empty]), |volume, now| {
            volume.remove(Remove {
                scan,
                empty,
                usage,
                now,
            })
        })?;

        let id = id.unwrap();
        let mut tree = self.tree().clone();
        tree.names.remove(&(directory.number.0, name.to_vec()));
        self.touch(
            &mut tree,
            Touch {
                id: directory,
                now,
                links: -i32::from(empty.is_some()),
                grows: false,
            },
        );
        let gone = self.lose_link(&mut tree, (id, now));
        assert_eq!(nameless.map(|file| file.id()), gone);
        self.push(tree);

        Ok(gone)
    }

    /// Moves a name. Returns the replaced file if it has no other one.
    pub(super) fn rename(
        &mut self,
        [from, to]: [At<'_>; 2],
        usage: Usage,
    ) -> Result<Option<InodeId>, WriteError> {
        self.allow_writes();
        let (old, new) = (self.at(from), self.at(to));
        let grows = new.is_none() && self.grows(to, Some(from))?;
        let is_directory = old.is_some_and(|id| self.is_directory(id));
        let mut scans = [None; 4];
        let asked = self.ask_for_rename(&mut scans, [from, to]);
        if let Err(error) = asked {
            self.end(&scans);
            return Err(error);
        }

        let [Some(first), Some(second), empty, ancestry] = scans else {
            unreachable!();
        };
        let (nameless, now) = self.name_call(("rename", &scans), |volume, now| {
            volume.rename(Rename {
                from: first,
                to: second,
                empty,
                ancestry,
                usage,
                reserve: Reserve::Keep,
                now,
            })
        })?;
        let old = old.unwrap();
        if new == Some(old) {
            assert_eq!(nameless, None);
            return Ok(None);
        }

        let mut tree = self.tree().clone();
        tree.names.remove(&(from.0.number.0, from.1.to_vec()));
        tree.names
            .insert((to.0.number.0, to.1.to_vec()), old.number.0);
        let moves = i32::from(is_directory && from.0 != to.0);
        let replaces = i32::from(is_directory && new.is_some());
        self.touch(
            &mut tree,
            Touch {
                id: from.0,
                now,
                links: -moves,
                grows: false,
            },
        );
        self.touch(
            &mut tree,
            Touch {
                id: to.0,
                now,
                links: moves - replaces,
                grows,
            },
        );
        Rc::make_mut(tree.nodes.get_mut(&old.number.0).unwrap()).changed = stamp(now);
        let gone = new.and_then(|id| self.lose_link(&mut tree, (id, now)));
        assert_eq!(nameless.map(|file| file.id()), gone);
        self.push(tree);

        Ok(gone)
    }

    fn ask_for_rename(
        &mut self,
        scans: &mut [Option<ScanId>; 4],
        [from, to]: [At<'_>; 2],
    ) -> Result<(), WriteError> {
        scans[0] = Some(self.find(from)?);
        scans[1] = Some(self.find(to)?);
        let (old, new) = (self.at(from), self.at(to));
        if old == new || !old.is_some_and(|id| self.is_directory(id)) {
            return Ok(());
        }
        if let Some(id) = new.filter(|&id| self.is_directory(id)) {
            scans[2] = Some(self.find_empty(id)?);
        }
        if from.0 != to.0 {
            scans[3] = Some(self.find_apart(old.unwrap(), to.0)?);
        }

        Ok(())
    }

    pub(super) fn drop_index(&mut self, id: InodeId) -> Result<(), WriteError> {
        let directory = self.handle(id);
        let ((), now) = self.name_call(("drop index", &[]), |volume, now| {
            volume.drop_index(directory, now)
        })?;

        let mut tree = self.tree().clone();
        let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
        // Without an index nothing changes, so a sync has nothing to keep.
        if node.flags & INDEXED == 0 {
            return Ok(());
        }
        node.flags &= !INDEXED;
        node.changed = stamp(now);
        self.push(tree);

        Ok(())
    }

    /// Creates something in `lost+found`, but in or behind this group.
    pub(super) fn create_near(
        &mut self,
        name: &str,
        (group, node): (u32, NewNode<'_>),
    ) -> Result<InodeId, WriteError> {
        self.volume.as_mut().unwrap().near = Some(group);
        let done = self.create((self.lost_found(), name.as_bytes()), node);
        self.volume.as_mut().unwrap().near = None;

        done
    }

    /// Removes a name of `lost+found` that the volume had at the start.
    pub(super) fn unlink(&mut self, name: &str, usage: Usage) -> Result<InodeId, WriteError> {
        let id = self.planted(name);
        self.remove((self.lost_found(), name.as_bytes()), usage)?;

        Ok(id)
    }

    /// Lists a directory, and looks for each of its names. Compares both with the
    /// model.
    pub(super) fn list(&mut self, id: InodeId) -> Result<(), WriteError> {
        let directory = self.handle(id);
        let volume = self.volume.as_mut().unwrap();
        let start = volume.inode(directory)?.dir_position(0);
        let mut found = BTreeSet::new();
        let mut at = start;
        loop {
            match volume.read_dir(directory, at)? {
                DirStep::Entry { entry, next } => {
                    let name = entry.name().to_vec();
                    assert!(found.insert((name, entry.inode.0)), "{entry:?} twice");
                    at = next;
                }
                DirStep::More(next) => at = next,
                DirStep::End => break,
            }
        }
        let number = id.number.0;
        let parent = self
            .tree()
            .names
            .iter()
            .find(|(_, child)| **child == number);
        let parent = parent.map_or(number, |((parent, _), _)| *parent);
        let mut want = BTreeSet::from([(b".".to_vec(), number), (b"..".to_vec(), parent)]);
        for ((directory, name), child) in &self.tree().names {
            if *directory == number {
                want.insert((name.clone(), *child));
            }
        }
        assert!(found == want);

        let volume = self.volume.as_mut().unwrap();
        for (name, child) in want.iter().take(20) {
            let mut at = start;
            let found = loop {
                let step = volume.lookup((directory, name), at)?;
                let Lookup::More(next) = step else {
                    break step;
                };
                at = next;
            };
            let Lookup::Found(entry) = found else {
                panic!("{:?} is gone", name.escape_ascii());
            };
            assert_eq!(entry.inode.0, *child);
            assert_eq!(volume.handle(entry.inode)?.id().number, entry.inode);
        }

        Ok(())
    }

    /// Reads a symbolic link and compares it with the model.
    pub(super) fn read_link(&mut self, id: InodeId, target: &[u8]) -> Result<(), WriteError> {
        let link = self.handle(id);
        let mut buffer = vec![0; target.len() + 9];
        let count = self.volume.as_mut().unwrap().read_link(link, &mut buffer)?;
        assert_eq!(&buffer[..count], target);

        Ok(())
    }

    /// Changes the parent of an entry in the model: its times, its links, and one
    /// more block if there was no room.
    fn touch(&self, tree: &mut Tree, change: Touch) {
        let Touch {
            id,
            now,
            links,
            grows,
        } = change;
        let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
        node.modified = stamp(now);
        node.changed = stamp(now);
        if links != 0 && node.links != 1 {
            node.links = u16::try_from(i32::from(node.links) + links).unwrap();
            if links > 0 && node.links > MOST_LINKS {
                let features = le32(&self.start().bytes(1024, 1024), 0x64);
                assert_ne!(features & FEATURE_DIR_NLINK, 0);
                node.links = 1;
            }
        }
        if grows {
            let block = self.layout().block;
            let logical = usize::try_from(node.size).unwrap() / block;
            node.size += block as u64;
            // Another tool can have given the directory this block before.
            node.content.retain(|&(other, _)| other != logical);
            node.content.push((logical, Some(0)));
            node.content.sort_unstable();
        }
    }

    fn lose_link(&mut self, tree: &mut Tree, (id, now): (InodeId, Timestamp)) -> Option<InodeId> {
        let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
        if node.mode >> 12 != 4 && node.links > 1 {
            node.links -= 1;
            node.changed = stamp(now);
            return None;
        }

        tree.nodes.remove(&id.number.0);
        self.files.retain(|file| *file != id);
        self.orphans.entry(id.number.0).or_default().nameless = true;

        Some(id)
    }

    /// Whether a new name needs another block, from the bytes of the directory. A
    /// rename in one directory gives its old bytes back first.
    fn grows(
        &mut self,
        (directory, name): At<'_>,
        from: Option<At<'_>>,
    ) -> Result<bool, WriteError> {
        let need = (8 + name.len()).next_multiple_of(4);
        let file = self.handle(directory);
        let mut blocks = self.directory_blocks(file)?;
        if let Some((parent, old)) = from
            && parent == directory
        {
            for bytes in &mut blocks {
                drop_name(bytes, old);
            }
        }

        Ok(!blocks.iter().any(|bytes| has_gap(bytes, need)))
    }

    /// The bytes of a directory with all changes. None for one that cannot take a
    /// name anyway.
    pub(super) fn directory_blocks(&mut self, file: Handle) -> Result<Vec<Vec<u8>>, WriteError> {
        let block = self.layout().block;
        let volume = self.volume.as_mut().unwrap();
        let inode = match volume.inode(file) {
            Err(WriteError::Device) => return Err(WriteError::Device),
            Err(_) => return Ok(Vec::new()),
            Ok(inode) => inode,
        };
        let Ok(depth) = inode.extent_depth() else {
            return Ok(Vec::new());
        };
        if inode.metadata.kind != Kind::Directory || inode.is_indexed() {
            return Ok(Vec::new());
        }
        let mut blocks = Vec::new();
        for logical in 0..inode.metadata.size / block as u64 {
            let at = ExtentAt {
                inode: &inode,
                logical,
                depth,
            };
            let place = volume
                .reader
                .map(at, &mut Budget::new())
                .map_err(WriteError::from_read)?;
            let Some(physical) = place.physical else {
                return Ok(Vec::new());
            };
            let mut bytes = vec![0; block];
            volume
                .reader
                .device
                .read(physical * block as u64, &mut bytes)
                .map_err(|_| WriteError::Device)?;
            blocks.push(bytes);
        }

        Ok(blocks)
    }

    /// The record of a new inode, and what it holds.
    fn new_record(
        &self,
        id: InodeId,
        (new, now): (&NewFile<'_>, Timestamp),
    ) -> (Vec<u8>, Vec<(usize, Option<u32>)>) {
        let block = u32::try_from(self.layout().block).unwrap();
        let (kind, links, size) = match new.node {
            NewNode::File => (8, 1, 0),
            NewNode::Directory => (4, 2, block),
            NewNode::Symlink(target) => (10, 1, u32::try_from(target.len()).unwrap()),
        };
        let mut record = vec![0; RECORD];
        put16(&mut record, 0, kind << 12 | new.mode);
        put_split(&mut record, [0x02, 0x78], new.uid);
        put_split(&mut record, [0x18, 0x7a], new.gid);
        put16(&mut record, 0x1a, links);
        put32(&mut record, 0x04, size);
        put32(&mut record, 0x20, 0x80000);
        put32(&mut record, 0x64, id.generation);
        put16(&mut record, 0x80, self.layout().new_extra);
        for fields in [[0x08, 0x8c], [0x0c, 0x84], [0x10, 0x88], [0x90, 0x94]] {
            put_time(&mut record, fields, now).unwrap();
        }
        let content = match new.node {
            NewNode::File => Vec::new(),
            NewNode::Directory => vec![(0, Some(0))],
            NewNode::Symlink(target) if target.len() < 60 => {
                put32(&mut record, 0x20, 0);
                record[0x28..0x28 + target.len()].copy_from_slice(target);
                Vec::new()
            }
            NewNode::Symlink(target) => vec![(0, Some(crc(0, target)))],
        };

        (record, content)
    }
}

fn name_of(node: NewNode<'_>) -> &'static str {
    match node {
        NewNode::File => "create a file",
        NewNode::Directory => "create a directory",
        NewNode::Symlink(target) if target.len() < 60 => "create a short link",
        NewNode::Symlink(_) => "create a long link",
    }
}

pub(super) fn kind_of(node: &Node) -> Kind {
    match node.mode >> 12 {
        1 => Kind::Fifo,
        2 => Kind::CharacterDevice,
        4 => Kind::Directory,
        6 => Kind::BlockDevice,
        8 => Kind::File,
        10 => Kind::Symlink,
        _ => Kind::Socket,
    }
}

/// True if the way from `target` to the root passes `moved`.
pub(super) fn is_below(tree: &Tree, (moved, target): (u32, u32)) -> bool {
    let mut at = target;
    while at != moved {
        if at == 2 {
            return false;
        }
        let up = tree.names.iter().find(|(_, child)| **child == at);
        at = up.unwrap().0.0;
    }

    true
}

/// The start, the end, and the used bytes of each record of a directory block.
fn records(bytes: &[u8]) -> Vec<(usize, usize, usize)> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() - 12 {
        let end = at + usize::from(le16(bytes, at + 4));
        let used = if le32(bytes, at) == 0 {
            0
        } else {
            (8 + usize::from(bytes[at + 6])).next_multiple_of(4)
        };
        found.push((at, end, used));
        at = end;
    }

    found
}

fn has_gap(bytes: &[u8], need: usize) -> bool {
    records(bytes)
        .into_iter()
        .any(|(at, end, used)| end - at - used >= need)
}

/// Removes a name if this block has it.
fn drop_name(bytes: &mut [u8], name: &[u8]) {
    let records = records(bytes);
    let found = records.iter().position(|&(at, _, _)| {
        le32(bytes, at) != 0 && bytes[at + 8..at + 8 + usize::from(bytes[at + 6])] == *name
    });
    let Some(index) = found else {
        return;
    };
    let (at, end, _) = records[index];
    match index.checked_sub(1) {
        Some(before) => {
            let start = records[before].0;
            put16(bytes, start + 4, u16::try_from(end - start).unwrap());
        }
        None => put32(bytes, at, 0),
    }
}
