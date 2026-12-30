//! Drives a volume and a model of it side by side.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::edit::{Edit, RecordEdit};
use super::super::free::Work;
use super::super::life::Unmounted;
use super::super::metadata::{SetMetadata, put_time};
use super::super::opening::{OpenStep, Opening};
use super::super::orphans::Usage;
use super::super::shorten::{LastName, Shortening};
use super::super::volume::{Handle, Progress, Scope, Sync, WritableVolume};
use super::super::{OpenError, WriteError};
use super::bytes::{Rng, crc, le16, le32, put16, put32};
use super::disk::{Drive, Event, Image, Note, SECTOR};
use super::walk::{Layout, Node, Time, Tree, Walked, walk};
use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::mistake::{Mistake, planted};
use crate::{BlockRead, Corruption, Inode, InodeId, InodeNumber, Kind, Timestamp};

/// All that happened to a disk, and every state of the model.
pub(super) struct Trace {
    pub(super) base: Image,
    pub(super) events: Vec<Event>,
    pub(super) states: Vec<Tree>,
    pub(super) area: Rc<Area>,
}

/// The parts of a disk that changes may reach. No step allocates, so they are
/// the same for the whole trace.
#[derive(Clone, Debug, Default)]
pub(super) struct Area {
    /// Bitmaps, extent blocks, attribute blocks, and blocks of directories and
    /// of the orphan file.
    pub(super) metadata: BTreeSet<usize>,
    pub(super) inodes: BTreeSet<u32>,
    /// All blocks that an inode has.
    owned: BTreeSet<usize>,
}

impl Area {
    pub(super) fn new(walked: Walked) -> Self {
        Self {
            inodes: walked.tree.nodes.keys().copied().collect(),
            owned: (0..walked.owners.len())
                .filter(|&block| walked.owners[block].is_some())
                .collect(),
            metadata: walked.metadata,
        }
    }
}

pub(super) type Mounted = WritableVolume<Drive>;

pub(super) struct Life {
    base: Image,
    layout: Rc<Layout>,
    pub(super) drive: Drive,
    pub(super) volume: Option<Mounted>,
    pub(super) states: Vec<Tree>,
    /// The files that take changes.
    pub(super) files: Vec<InodeId>,
    pub(super) random: Rng,
    clock: i64,
    /// The last state that changed more than times.
    data: usize,
    pub(super) area: Rc<Area>,
    /// Files that wait for the end of a shortening or for their removal.
    pub(super) orphans: BTreeMap<u32, Waits>,
    /// Blocks that hold bytes of [`Self::scribble`].
    scribbled: BTreeSet<usize>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Waits {
    pub(super) shortening: bool,
    pub(super) nameless: bool,
}

/// Which fields a change sets.
#[derive(Clone, Copy, Debug)]
pub(super) struct Fields {
    pub(super) mode: Option<u16>,
    pub(super) uid: Option<u32>,
    pub(super) gid: Option<u32>,
    pub(super) accessed: Option<Timestamp>,
    pub(super) modified: Option<Timestamp>,
}

pub(super) const NOTHING: Fields = Fields {
    mode: None,
    uid: None,
    gid: None,
    accessed: None,
    modified: None,
};

pub(super) fn open(drive: Drive, now: Timestamp, random: [u8; 12]) -> Result<Mounted, OpenError> {
    let mut opening = Opening::new(drive, now, random)?;
    loop {
        match opening.step()? {
            OpenStep::More(next) => opening = next,
            OpenStep::Ready(volume) => return Ok(volume),
        }
    }
}

impl Life {
    pub(super) fn new(base: Image, stream: u64) -> Self {
        let walked = walk(&base).unwrap();
        let tree = walked.tree.clone();
        let mut life = Self::with_tree(base, tree, stream);
        life.area = Rc::new(Area::new(walked));

        life
    }

    /// Another life that starts from the same volume.
    pub(super) fn again(&self) -> Self {
        let tree = self.states[0].clone();
        let mut life = Self::with_tree(self.base.clone(), tree, 0);
        life.random = self.random.clone();
        life.area = self.area.clone();

        life
    }

    /// For a volume that needs recovery, whose tree the test knows.
    pub(super) fn with_tree(base: Image, tree: Tree, stream: u64) -> Self {
        let layout = Rc::new(Layout::read(&base));
        let files = tree
            .nodes
            .keys()
            .map(|&number| (number, layout.record(&base, number)))
            .filter(|(_, record)| le32(record, 0x20) & 0x30 == 0)
            .map(|(number, record)| InodeId {
                number: InodeNumber(number),
                generation: le32(&record, 0x64),
            })
            .collect();

        Self {
            drive: Drive::new(base.clone()),
            base,
            layout,
            volume: None,
            files,
            random: Rng::new(stream),
            clock: 1_800_000_000,
            data: 0,
            area: Rc::new(Area {
                inodes: tree.nodes.keys().copied().collect(),
                ..Area::default()
            }),
            orphans: BTreeMap::new(),
            scribbled: BTreeSet::new(),
            states: vec![tree],
        }
    }

    pub(super) fn now(&mut self) -> Timestamp {
        self.clock += 1;

        Timestamp {
            seconds: self.clock,
            nanoseconds: 999_999_999 - u32::try_from(self.random.below(1000)).unwrap(),
        }
    }

    pub(super) fn random_bytes(&mut self) -> [u8; 12] {
        let mut bytes = [0; 12];
        for byte in &mut bytes {
            *byte = u8::try_from(self.random.below(256)).unwrap();
        }

        bytes
    }

    pub(super) fn open(&mut self) -> Result<(), OpenError> {
        let now = self.now();
        let random = self.random_bytes();
        self.volume = Some(open(self.drive.clone(), now, random)?);
        self.orphans.clear();

        Ok(())
    }

    pub(super) fn unmount(&mut self) -> Result<(), WriteError> {
        let now = self.now();
        let last = self.states.len() - 1;
        let result = self.volume.take().unwrap().unmount(now);
        match result {
            Ok(end) => {
                let left = match end {
                    Unmounted::Clean(_) => 0,
                    Unmounted::OrphansLeft { orphans, .. } => orphans,
                };
                if !planted(Mistake::ClearFlagsWithOrphans) {
                    assert_eq!(left, self.orphans.len());
                }
                self.drive.note(Note::Durable(last));
                Ok(())
            }
            Err(failed) => Err(failed.error),
        }
    }

    pub(super) fn sync(&mut self, scope: Scope) -> Result<(), WriteError> {
        let now = self.now();
        let state = match scope {
            Scope::All => self.states.len() - 1,
            Scope::Data => self.data,
        };
        self.volume.as_mut().unwrap().sync(Sync { scope, now })?;
        self.drive.note(Note::Durable(state));

        Ok(())
    }

    pub(super) fn handle(&self, id: InodeId) -> Handle {
        Handle {
            mount: self.volume.as_ref().unwrap().reader.mount,
            id,
        }
    }

    /// Changes the volume and the model, and compares what both know then.
    pub(super) fn change(&mut self, id: InodeId, fields: Fields) -> Result<(), WriteError> {
        let now = self.now();
        let file = self.handle(id);
        let next = self.states.len();
        self.drive.note(Note::Started(next));
        let change = SetMetadata {
            file,
            mode: fields.mode,
            uid: fields.uid,
            gid: fields.gid,
            accessed: fields.accessed,
            modified: fields.modified,
            now,
        };
        let volume = self.volume.as_mut().unwrap();
        let inode = volume.set_metadata(change)?;

        self.drive.note(Note::Completed(next));
        let tree = model(&self.states[next - 1], id, &change);
        same_inode(&inode, &tree.nodes[&id.number.0]).unwrap();
        self.states.push(tree);
        if fields.mode.is_some() || fields.uid.is_some() || fields.gid.is_some() {
            self.data = next;
        }

        Ok(())
    }

    /// Changes several files in one step, like the larger operations. The volume
    /// has room for 48 blocks in it.
    pub(super) fn change_together(&mut self, ids: &[InodeId]) -> Result<(), WriteError> {
        let now = self.now();
        let next = self.states.len();
        self.drive.note(Note::Started(next));
        let mut tree = self.states[next - 1].clone();
        let changes: Vec<_> = ids
            .iter()
            .map(|&id| SetMetadata {
                file: self.handle(id),
                mode: Some(0o600),
                uid: None,
                gid: None,
                accessed: None,
                modified: None,
                now,
            })
            .collect();
        for (&id, change) in ids.iter().zip(&changes) {
            tree = model(&tree, id, change);
        }
        let volume = self.volume.as_mut().unwrap();
        volume.make_room(now)?;
        let changed = changes
            .iter()
            .try_for_each(|change| volume.change_inode(change).map(drop));
        volume.finish_operation(changed, now)?;
        volume.data_waits = true;

        self.drive.note(Note::Completed(next));
        self.states.push(tree);
        self.data = next;

        Ok(())
    }

    /// Reads a file and compares it with the model.
    pub(super) fn read(&mut self, id: InodeId) -> Result<(), WriteError> {
        let file = self.handle(id);
        let inode = self.volume.as_mut().unwrap().inode(file)?;
        let node = &self.states[self.states.len() - 1].nodes[&id.number.0];
        same_inode(&inode, node).unwrap();

        Ok(())
    }

    /// Runs one operation, like those that will use this step's parts.
    fn operation<T>(
        &mut self,
        work: impl FnOnce(&mut Mounted, Timestamp) -> Result<T, WriteError>,
    ) -> Result<(T, Timestamp), WriteError> {
        let now = self.now();
        self.drive.note(Note::Started(self.states.len()));
        let volume = self.volume.as_mut().unwrap();
        volume.make_room(now)?;
        let done = work(volume, now);
        let done = volume.finish_operation(done, now)?;
        volume.data_waits = true;

        Ok((done, now))
    }

    fn push(&mut self, tree: Tree) {
        let next = self.states.len();
        self.drive.note(Note::Completed(next));
        self.states.push(tree);
        self.data = next;
    }

    pub(super) fn layout(&self) -> &Layout {
        &self.layout
    }

    pub(super) fn tree(&self) -> &Tree {
        &self.states[self.states.len() - 1]
    }

    /// The inode that this name of `lost+found` had at the start.
    pub(super) fn planted(&self, name: &str) -> InodeId {
        self.named(LOST_FOUND, name)
    }

    /// The same for a name of the root directory.
    pub(super) fn planted_root(&self, name: &str) -> InodeId {
        self.named(2, name)
    }

    fn named(&self, directory: u32, name: &str) -> InodeId {
        let number = self.states[0].names[&(directory, name.as_bytes().to_vec())];
        let record = self.layout.record(&self.base, number);

        InodeId {
            number: InodeNumber(number),
            generation: le32(&record, 0x64),
        }
    }

    /// Removes a name of `lost+found` like the later operation: the name, the
    /// link, and with the last link the entry, all in one step.
    pub(super) fn unlink(&mut self, name: &str, usage: Usage) -> Result<InodeId, WriteError> {
        let id = self.planted(name);
        let layout = self.layout.clone();
        let directory = InodeId {
            number: InodeNumber(LOST_FOUND),
            generation: le32(&layout.record(&self.base, LOST_FOUND), 0x64),
        };
        let blocks = layout.blocks_of(&self.base, LOST_FOUND);
        let [parent, file] = [directory, id].map(|id| self.handle(id));
        let (_, now) = self.operation(|volume, now| {
            let parent = volume.inode(parent)?;
            let inode = volume.inode(file)?;
            let mut budget = Budget::for_change();
            let entry = Entry {
                layout: &layout,
                directory: &parent,
                blocks: &blocks,
                name,
            };
            remove_name(volume, &entry, &mut budget)?;
            let links = inode.metadata.links.unwrap();
            if inode.metadata.kind == Kind::Directory {
                let left = parent.metadata.links.unwrap() - 1;
                set_links(volume, (&parent, left, now), &mut budget)?;
            } else if links > 1 {
                return set_links(volume, (&inode, links - 1, now), &mut budget);
            }

            let mut work = Work {
                inode: &inode,
                budget: &mut budget,
            };
            volume.lose_last_name(LastName { usage, now }, &mut work)
        })?;

        let mut tree = self.tree().clone();
        tree.names.remove(&(LOST_FOUND, name.as_bytes().to_vec()));
        let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
        if node.mode >> 12 == 4 {
            let parent = Rc::make_mut(tree.nodes.get_mut(&LOST_FOUND).unwrap());
            parent.links -= 1;
            parent.changed = stamp(now);
        } else if node.links > 1 {
            node.links -= 1;
            node.changed = stamp(now);
            self.push(tree);
            return Ok(id);
        }
        tree.nodes.remove(&id.number.0);
        self.files.retain(|file| *file != id);
        self.orphans.entry(id.number.0).or_default().nameless = true;
        self.push(tree);

        Ok(id)
    }

    /// Makes a file end in a hole. The operation for it comes later.
    pub(super) fn set_size(&mut self, id: InodeId, size: u32) {
        let file = self.handle(id);
        self.operation(|volume, _| {
            let inode = volume.inode(file)?;
            volume.reader.edit_inode(RecordEdit {
                inode: &inode,
                apply: |record: &mut [u8]| {
                    put32(record, 4, size);
                    Some(())
                },
                budget: &mut Budget::for_change(),
            })
        })
        .unwrap();
        let mut tree = self.tree().clone();
        Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap()).size = u64::from(size);
        self.push(tree);
    }

    /// Makes a file shorter by whole blocks.
    pub(super) fn shorten(&mut self, id: InodeId, blocks: usize) -> Result<(), WriteError> {
        self.shorten_to(id, (blocks * self.layout.block) as u64)
    }

    /// Makes a file shorter like the later operation, but frees nothing yet. The
    /// block that the size ends in keeps all its bytes.
    pub(super) fn shorten_to(&mut self, id: InodeId, size: u64) -> Result<(), WriteError> {
        let blocks = size.div_ceil(self.layout.block as u64);
        let file = self.handle(id);
        let (_, now) = self.operation(|volume, now| {
            let inode = volume.inode(file)?;
            let mut work = Work {
                inode: &inode,
                budget: &mut Budget::for_change(),
            };
            volume.shorten(Shortening { size, now }, &mut work)
        })?;

        let mut tree = self.tree().clone();
        if let Some(node) = tree.nodes.get_mut(&id.number.0) {
            let node = Rc::make_mut(node);
            node.size = size;
            node.content
                .retain(|&(logical, _)| (logical as u64) < blocks);
            node.modified = stamp(now);
            node.changed = stamp(now);
        }
        self.orphans.entry(id.number.0).or_default().shortening = true;
        self.push(tree);

        Ok(())
    }

    /// Does the next step of a shortening.
    pub(super) fn go_on(&mut self, id: InodeId) -> Result<Progress, WriteError> {
        let now = self.now();
        let file = self.handle(id);
        let progress = self.volume.as_mut().unwrap().go_on_shortening(file, now)?;
        if progress == Progress::Done
            && let Some(waits) = self.orphans.get_mut(&id.number.0)
        {
            waits.shortening = false;
            if !waits.nameless {
                self.orphans.remove(&id.number.0);
            }
        }

        Ok(progress)
    }

    /// Does the next step of a removal.
    pub(super) fn release(&mut self, id: InodeId) -> Result<Progress, WriteError> {
        let now = self.now();
        let file = self.handle(id);
        let progress = self.volume.as_mut().unwrap().release(file, now)?;
        if progress == Progress::Done {
            self.orphans.remove(&id.number.0);
        }

        Ok(progress)
    }

    /// Checks that the usable blocks of each group are the free ones that do not
    /// wait. Then writes new bytes to some usable blocks that a file had, as an
    /// allocation may do.
    pub(super) fn scribble(&mut self, most: usize) -> usize {
        let layout = self.layout.clone();
        let volume = self.volume.as_mut().unwrap();
        let mut usable = Vec::new();
        for group in 0..layout.groups {
            let number = u32::try_from(group).unwrap();
            let descriptor = volume
                .reader
                .descriptor(number, &mut Budget::new())
                .unwrap();
            if descriptor.block_uninitialized {
                continue;
            }
            let mut bitmap = vec![0; layout.block];
            let at = descriptor.block_bitmap * layout.block as u64;
            volume.reader.device.read(at, &mut bitmap).unwrap();
            let first = layout.first + group * layout.per_group;
            let free: Vec<_> = (0..layout.group_length(group))
                .filter(|index| bitmap[index / 8] & (1 << (index % 8)) == 0)
                .map(|index| first + index)
                .filter(|&block| {
                    let block = block as u64;
                    volume.space.waits(&(block..block + 1)).is_none()
                })
                .collect();
            assert_eq!(volume.space.usable(number) as usize, free.len());
            usable.extend(free);
        }

        usable.retain(|block| self.area.owned.contains(block) && !self.scribbled.contains(block));
        usable.truncate(most);
        for &block in &usable {
            volume
                .reader
                .device
                .io
                .write_block(block as u64, &scribbled(&layout, block))
                .unwrap();
            self.scribbled.insert(block);
        }

        usable.len()
    }

    pub(super) fn any_file(&mut self) -> InodeId {
        let index = self.random.below(self.files.len());

        self.files[index]
    }

    /// Random fields. A mode never goes to a file with an access list.
    pub(super) fn any_fields(&mut self, id: InodeId) -> Fields {
        let listed = self.states[0].names.get(&(2, b"listed".to_vec())) == Some(&id.number.0);
        let bits = self.random.next();
        let owner = u32::try_from(self.random.next() & 0xffff_ffff).unwrap();
        let time = self.any_time();

        Fields {
            mode: (bits & 1 != 0 && !listed)
                .then(|| u16::try_from(self.random.below(0o10000)).unwrap()),
            uid: (bits & 2 != 0).then_some(owner),
            gid: (bits & 4 != 0).then_some(!owner),
            accessed: (bits & 8 != 0).then_some(time),
            modified: (bits & 16 != 0).then_some(time),
        }
    }

    fn any_time(&mut self) -> Timestamp {
        const EDGES: [i64; 8] = [
            -(1 << 31),
            -1,
            0,
            (1 << 31) - 1,
            1 << 31,
            (1 << 32) - 1,
            1 << 33,
            (1 << 34) - (1 << 31) - 1,
        ];

        Timestamp {
            seconds: EDGES[self.random.below(EDGES.len())],
            nanoseconds: u32::try_from(self.random.below(1_000_000_000)).unwrap(),
        }
    }

    pub(super) fn trace(&self) -> Trace {
        Trace {
            base: self.base.clone(),
            events: self.drive.events(),
            states: self.states.clone(),
            area: self.area.clone(),
        }
    }
}

const LOST_FOUND: u32 = 11;

/// The bytes that [`Life::scribble`] writes to a block.
pub(super) fn scribbled(layout: &Layout, block: usize) -> Vec<u8> {
    let mut bytes = vec![0x5c; layout.block];
    for sector in bytes.chunks_mut(SECTOR) {
        sector[..8].copy_from_slice(SCRIBBLE);
        sector[8..16].copy_from_slice(&(block as u64).to_le_bytes());
    }

    bytes
}

const SCRIBBLE: &[u8; 8] = b"SCRIBBLE";

pub(super) fn is_scribble(bytes: &[u8]) -> bool {
    bytes.starts_with(SCRIBBLE)
}

/// A name in a directory without an index.
struct Entry<'a> {
    layout: &'a Layout,
    directory: &'a Inode,
    /// Those of the directory.
    blocks: &'a [usize],
    name: &'a str,
}

fn remove_name(
    volume: &mut Mounted,
    entry: &Entry<'_>,
    budget: &mut Budget,
) -> Result<(), WriteError> {
    let Entry {
        layout,
        directory,
        blocks,
        name,
    } = *entry;
    let id = directory.id;
    let mut seed = crc(layout.seed, &id.number.0.to_le_bytes());
    seed = crc(seed, &id.generation.to_le_bytes());
    for (logical, &physical) in blocks.iter().enumerate() {
        let mut bytes = vec![0; layout.block];
        let at = (physical * layout.block) as u64;
        volume
            .reader
            .device
            .read(at, &mut bytes)
            .map_err(|_| WriteError::Device)?;
        let Some((before, at)) = find_name(&bytes, name) else {
            continue;
        };
        let image = volume.reader.edit(Edit {
            block: Block {
                physical: physical as u64,
                kind: BlockKind::Directory(id, logical as u64),
            },
            valid: |_: &[u8]| true,
            damage: Corruption::Directory(physical as u64),
            budget,
        })?;
        match before {
            Some(before) => {
                let length = le16(image, before + 4) + le16(image, at + 4);
                put16(image, before + 4, length);
            }
            None => put32(image, at, 0),
        }
        let end = image.len() - 12;
        let sum = crc(seed, &image[..end]);
        put32(image, end + 8, sum);
        return Ok(());
    }

    panic!("{name} is not in the directory");
}

/// The places of the entry before a name and of its own.
fn find_name(bytes: &[u8], name: &str) -> Option<(Option<usize>, usize)> {
    let mut before = None;
    let mut at = 0;
    while at < bytes.len() - 12 {
        let entry = &bytes[at + 8..at + 8 + usize::from(bytes[at + 6])];
        if le32(bytes, at) != 0 && entry == name.as_bytes() {
            return Some((before, at));
        }
        before = Some(at);
        at += usize::from(le16(bytes, at + 4));
    }

    None
}

fn set_links(
    volume: &mut Mounted,
    (inode, links, now): (&Inode, u16, Timestamp),
    budget: &mut Budget,
) -> Result<(), WriteError> {
    volume.reader.edit_inode(RecordEdit {
        inode,
        apply: |record: &mut [u8]| {
            put16(record, 0x1a, links);
            put_time(record, [0x0c, 0x84], now)
        },
        budget,
    })
}

fn stamp(time: Timestamp) -> Time {
    (time.seconds, time.nanoseconds)
}

/// The tree after one change.
pub(super) fn model(tree: &Tree, id: InodeId, change: &SetMetadata) -> Tree {
    let mut tree = tree.clone();
    let node = Rc::make_mut(tree.nodes.get_mut(&id.number.0).unwrap());
    if let Some(mode) = change.mode {
        node.mode = node.mode & 0xf000 | mode;
    }
    node.uid = change.uid.unwrap_or(node.uid);
    node.gid = change.gid.unwrap_or(node.gid);
    node.accessed = change.accessed.map_or(node.accessed, stamp);
    node.modified = change.modified.map_or(node.modified, stamp);
    node.changed = stamp(change.now);

    tree
}

/// Compares what a call returned with the model.
pub(super) fn same_inode(inode: &Inode, node: &Node) -> Result<(), String> {
    let got = inode.metadata;
    let same = got.mode == node.mode & 0o7777
        && got.uid == node.uid
        && got.gid == node.gid
        && got.links == Some(node.links)
        && got.size == node.size
        && stamp(got.accessed) == node.accessed
        && stamp(got.changed) == node.changed
        && stamp(got.modified) == node.modified;

    if same {
        Ok(())
    } else {
        Err(format!("{got:?} is not {node:?}"))
    }
}
