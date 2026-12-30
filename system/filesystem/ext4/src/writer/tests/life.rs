//! Drives a volume and a model of it side by side.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::allocate::{NewKind, NewRecord, Wanted};
use super::super::edit::{Edit, RecordEdit};
use super::super::free::Work;
use super::super::insert::Found;
use super::super::life::Unmounted;
use super::super::metadata::{SetMetadata, put_time};
use super::super::opening::{OpenStep, Opening};
use super::super::orphans::Usage;
use super::super::shorten::LastName;
use super::super::superblock::Change;
use super::super::volume::{Handle, Progress, Scope, Sync, WritableVolume};
use super::super::write::{ReadFrom, Reserve, SetSize, WriteAt, WriteStep};
use super::super::{OpenError, WriteError};
use super::bytes::{Rng, crc, le16, le32, put16, put32};
use super::disk::{Drive, Event, Image, Note, SECTOR};
use super::history::{History, NewBytes, is_written};
use super::walk::{Layout, Node, RECORD, Time, Tree, Walked, walk};
use crate::cache::{Block, Budget, Kind as BlockKind};
use crate::mistake::{Mistake, planted};
use crate::{BlockRead, Corruption, Inode, InodeId, InodeNumber, Kind, Timestamp};

/// All that happened to a disk, and every state of the model.
pub(super) struct Trace {
    pub(super) base: Image,
    pub(super) events: Vec<Event>,
    pub(super) states: Vec<Tree>,
    pub(super) area: Rc<Area>,
    pub(super) history: History,
    pub(super) cost: Cost,
}

/// The most that one write needed so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Cost {
    /// Blocks that it changed.
    pub(super) credits: usize,
    pub(super) visits: u8,
}

/// What a sync of data must do to keep a change.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Need {
    Flush,
    Commit,
}

/// The parts of a disk that changes may reach.
#[derive(Clone, Debug, Default)]
pub(super) struct Area {
    /// Bitmaps, extent blocks, attribute blocks, and blocks of directories and
    /// of the orphan file.
    pub(super) metadata: BTreeSet<usize>,
    pub(super) inodes: BTreeSet<u32>,
    /// All blocks that an inode has.
    owned: BTreeSet<usize>,
    /// Blocks that are free or belong to a file. A write can reach them.
    pub(super) files: BTreeSet<usize>,
    /// The trace writes bytes of files.
    pub(super) writes: bool,
}

impl Area {
    pub(super) fn new(walked: Walked) -> Self {
        Self {
            inodes: walked.tree.nodes.keys().copied().collect(),
            owned: (0..walked.owners.len())
                .filter(|&block| walked.owners[block].is_some())
                .collect(),
            files: (0..walked.owners.len())
                .filter(|&block| match walked.owners[block] {
                    None => true,
                    Some(owner) => walked.tree.nodes.contains_key(&owner),
                })
                .collect(),
            metadata: walked.metadata,
            writes: false,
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
    pub(super) history: History,
    pub(super) cost: Cost,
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
        life.history.start(&life.base, &walked);
        life.area = Rc::new(Area::new(walked));

        life
    }

    /// Another life that starts from the same volume.
    pub(super) fn again(&self) -> Self {
        let tree = self.states[0].clone();
        let mut life = Self::with_tree(self.base.clone(), tree, 0);
        life.random = self.random.clone();
        life.area = self.area.clone();
        life.history = self.history.again();

        life
    }

    /// For a volume that needs recovery, whose tree the test knows.
    pub(super) fn with_tree(base: Image, tree: Tree, stream: u64) -> Self {
        let layout = Rc::new(Layout::read(&base));
        let files = files_of(&base, (&layout, &tree));

        Self {
            drive: Drive::new(base.clone()),
            base,
            layout: layout.clone(),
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
            history: History::new(layout.block),
            cost: Cost::default(),
            states: vec![tree],
        }
    }

    /// For a volume that was damaged after this walk.
    pub(super) fn damaged(image: &Image, walked: &Walked, stream: u64) -> Self {
        let mut life = Self::with_tree(image.clone(), walked.tree.clone(), stream);
        life.history.start(image, walked);

        life
    }

    /// Learns the files from the disk, after a mount whose recovery wrote new
    /// ones.
    pub(super) fn find_files(&mut self) {
        self.files = files_of(&self.drive.image(), (&self.layout, self.tree()));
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
                self.drive.note(Note::Durable {
                    state: last,
                    data: last,
                });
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
        self.drive.note(Note::Durable {
            state,
            data: self.states.len() - 1,
        });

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
        self.push_as(tree, Need::Commit);
    }

    fn push_as(&mut self, tree: Tree, need: Need) {
        let next = self.states.len();
        self.drive.note(Note::Completed(next));
        self.states.push(tree);
        if need == Need::Commit {
            self.data = next;
        }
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
        self.unlink_id((name, self.planted(name)), usage)
    }

    /// The same for a file that the test knows.
    pub(super) fn unlink_id(
        &mut self,
        (name, id): (&str, InodeId),
        usage: Usage,
    ) -> Result<InodeId, WriteError> {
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

    /// Writes new bytes, as many as one call takes.
    pub(super) fn write(
        &mut self,
        id: InodeId,
        (offset, length): (u64, usize),
    ) -> Result<WriteStep, WriteError> {
        self.write_as((id, Reserve::Keep), (offset, length))
    }

    /// The same, down to the last free block.
    pub(super) fn write_to_the_last(
        &mut self,
        id: InodeId,
        span: (u64, usize),
    ) -> Result<WriteStep, WriteError> {
        self.write_as((id, Reserve::Use), span)
    }

    fn write_as(
        &mut self,
        (id, reserve): (InodeId, Reserve),
        (offset, length): (u64, usize),
    ) -> Result<WriteStep, WriteError> {
        const MOST_BLOCKS: usize = 64;
        let next = self.states.len();
        let data = new_bytes(next, offset, length);
        let at = WriteAt {
            file: self.handle(id),
            offset,
            data: &data,
            reserve,
            now: self.now(),
        };
        self.allow_writes();
        self.drive.note(Note::Started(next));
        let number = id.number.0;
        let new = NewBytes {
            inode: number,
            offset: usize::try_from(offset).unwrap(),
            data: &data,
            state: next,
        };

        let volume = self.volume.as_mut().unwrap();
        volume.reader.device.changed.largest = 0;
        let done = volume.write(at);
        if let Ok(WriteStep::Written(_)) = done {
            let credits = volume.reader.device.changed.largest;
            self.cost.credits = self.cost.credits.max(credits);
            self.cost.visits = self.cost.visits.max(volume.most_visits);
        }
        let frozen = volume.waiting().frozen.is_some();
        let count = match done {
            Ok(WriteStep::Written(count)) => count,
            Ok(WriteStep::More) => {
                self.end_of_shortening(id);
                self.lose_block_at_end(number);
                return Ok(WriteStep::More);
            }
            Err(error) => {
                if frozen && let Some(node) = self.last_node(number) {
                    let most = MOST_BLOCKS * self.layout.block;
                    let data = &data[..length.min(most)];
                    self.history.patch(&node, NewBytes { data, ..new });
                }
                return Err(error);
            }
        };
        assert!(count <= length && (count > 0 || length == 0));
        if count == 0 {
            return Ok(WriteStep::Written(0));
        }

        let mut tree = self.tree().clone();
        let mut need = Need::Commit;
        if let Some(node) = tree.nodes.get_mut(&number) {
            let node = Rc::make_mut(node);
            let data = &data[..count];
            if !self.history.write(node, NewBytes { data, ..new }) {
                need = Need::Flush;
            }
            node.modified = stamp(at.now);
            node.changed = stamp(at.now);
        } else if let Some(node) = self.last_node(number) {
            // A cut can bring back the name, but not the bytes in place.
            let data = &data[..count];
            self.history.patch(&node, NewBytes { data, ..new });
        }
        self.push_as(tree, need);

        Ok(WriteStep::Written(count))
    }

    /// A write in front of the end can free a whole written block behind it.
    fn lose_block_at_end(&mut self, number: u32) {
        let mut tree = self.tree().clone();
        let Some(node) = tree.nodes.get_mut(&number) else {
            return;
        };
        let end = usize::try_from(node.size)
            .unwrap()
            .div_ceil(self.layout.block);
        if is_written(node, end) {
            let node = Rc::make_mut(node);
            node.content.retain(|&(logical, _)| logical < end);
            self.push(tree);
        }
    }

    /// The last state of a file with a name.
    fn last_node(&self, number: u32) -> Option<Rc<Node>> {
        self.states
            .iter()
            .rev()
            .find_map(|tree| tree.nodes.get(&number).cloned())
    }

    /// From here on, new bytes can go to every block that a file can have.
    pub(super) fn allow_writes(&mut self) {
        if !self.area.writes {
            Rc::make_mut(&mut self.area).writes = true;
        }
    }

    /// Repeats a write until all bytes are there.
    pub(super) fn write_all(
        &mut self,
        id: InodeId,
        (offset, length): (u64, usize),
    ) -> Result<(), WriteError> {
        let mut done = 0;
        while done < length {
            let rest = (offset + done as u64, length - done);
            if let WriteStep::Written(count) = self.write(id, rest)? {
                done += count;
            }
        }

        Ok(())
    }

    /// Makes a file longer. New bytes are zeros and take no blocks.
    pub(super) fn grow(&mut self, id: InodeId, size: u64) -> Result<(), WriteError> {
        let next = self.states.len();
        let change = SetSize {
            file: self.handle(id),
            size,
            now: self.now(),
        };
        self.allow_writes();
        self.drive.note(Note::Started(next));
        while self.volume.as_mut().unwrap().set_size(change)? == Progress::More {
            self.end_of_shortening(id);
        }

        let mut tree = self.tree().clone();
        if let Some(node) = tree.nodes.get_mut(&id.number.0) {
            let node = Rc::make_mut(node);
            assert!(node.size < size);
            self.history.resize((id.number.0, node), (size, next));
            node.modified = stamp(change.now);
            node.changed = stamp(change.now);
        }
        self.push(tree);

        Ok(())
    }

    /// Reads bytes of a file and compares them with the model.
    pub(super) fn read_bytes(
        &mut self,
        id: InodeId,
        (offset, length): (u64, usize),
    ) -> Result<(), WriteError> {
        let file = self.handle(id);
        let start = usize::try_from(offset).unwrap();
        let node = &self.states[self.states.len() - 1].nodes[&id.number.0];
        let want = self
            .history
            .read((id.number.0, node), start..start + length);
        let mut bytes = vec![0; length];
        let mut done = 0;
        while done < length {
            let at = ReadFrom {
                file,
                offset: offset + done as u64,
            };
            let volume = self.volume.as_mut().unwrap();
            let count = volume.read(at, &mut bytes[done..])?;
            if count == 0 {
                break;
            }
            done += count;
        }
        assert_eq!(done, want.len());
        let wrong = bytes.iter().zip(&want).position(|(a, b)| a != b);
        assert_eq!(wrong, None, "bytes {offset} and later of {id:?}");

        Ok(())
    }

    /// The group and the number of the block that a file has there.
    pub(super) fn place_of(&mut self, id: InodeId, logical: usize) -> (u32, usize) {
        let file = self.handle(id);
        let volume = self.volume.as_mut().unwrap();
        let inode = volume.inode(file).unwrap();
        let logical = logical as u64;
        let mut work = Work {
            inode: &inode,
            budget: &mut Budget::for_change(),
        };
        let found = volume.reader.find(logical, &mut work).unwrap().found;
        let Found::Written(run) = found else {
            panic!("block {logical} of {id:?} is not written");
        };
        let block = run.physical.start + logical - run.logical.start;

        (
            volume.space.group_of(block),
            usize::try_from(block).unwrap(),
        )
    }

    /// Reads the end of a file and all that lies around these bytes.
    pub(super) fn read_around(
        &mut self,
        id: InodeId,
        (offset, length): (u64, usize),
    ) -> Result<(), WriteError> {
        let block = self.layout.block;
        let size = self.tree().nodes[&id.number.0].size;
        let start = offset.saturating_sub(block as u64);
        self.read_bytes(id, (start, length + 2 * block))?;

        self.read_bytes(id, (size.saturating_sub(2 * block as u64), 3 * block))
    }

    /// Makes a file or a directory in `lost+found`, like the later operation: the
    /// inode, a first block for a directory, the name, and the counts. The inode
    /// comes from this group, or from a later one.
    pub(super) fn create(
        &mut self,
        name: &str,
        (near, kind): (u32, NewKind),
    ) -> Result<InodeId, WriteError> {
        let layout = self.layout.clone();
        let found = InodeId {
            number: InodeNumber(LOST_FOUND),
            generation: le32(&layout.record(&self.base, LOST_FOUND), 0x64),
        };
        let blocks = layout.blocks_of(&self.base, LOST_FOUND);
        let parent = self.handle(found);
        self.allow_writes();
        let ((id, record), now) = self.operation(|volume, now| {
            let parent = volume.inode(parent)?;
            let mut budget = Budget::for_change();
            let new = volume.allocate_inode((near, kind), &mut budget)?;
            let id = new.id;
            let mut record = new_record(id, (kind, now));
            put16(&mut record, 0x80, layout.new_extra);
            if kind == NewKind::Directory {
                let wanted = Wanted {
                    goal: None,
                    near: (id.number.0 - 1) / layout.inodes_per_group,
                    length: 1,
                };
                let block = volume.allocate(wanted, &mut budget)?.start;
                let seed = layout.inode_seed(id.number.0, &record);
                let bytes = volume.reader.create_block(block)?;
                fill_new_directory(bytes, (id.number.0, LOST_FOUND, seed));
                give_block(&mut record, (&layout, block));
                let links = parent.metadata.links.unwrap() + 1;
                set_links(volume, (&parent, links, now), &mut budget)?;
            }
            volume.write_new_inode(NewRecord {
                new: &new,
                apply: |bytes: &mut [u8]| {
                    // The library wrote the generation and the size of the extra
                    // part. The checksum comes last.
                    assert_eq!(bytes[0x64..0x68], record[0x64..0x68]);
                    assert_eq!(bytes[0x80..0x82], record[0x80..0x82]);
                    bytes.copy_from_slice(&record);
                    Some(())
                },
                budget: &mut budget,
            })?;
            let entry = Entry {
                layout: &layout,
                directory: &parent,
                blocks: &blocks,
                name,
            };
            add_name(volume, (&entry, id.number.0, kind), &mut budget)?;
            let totals = volume.space.totals();
            volume.reader.edit_superblock(Change::Totals(totals))?;
            Ok((id, record))
        })?;

        let mut tree = self.tree().clone();
        let content = match kind {
            NewKind::File => Vec::new(),
            NewKind::Directory => {
                let parent = Rc::make_mut(tree.nodes.get_mut(&LOST_FOUND).unwrap());
                parent.links += 1;
                parent.changed = stamp(now);
                vec![(0, Some(0))]
            }
        };
        let number = id.number.0;
        let node = Rc::new(Node::new(&record, (content, 0)));
        assert!(tree.nodes.insert(number, node).is_none());
        tree.names
            .insert((LOST_FOUND, name.as_bytes().to_vec()), number);
        Rc::make_mut(&mut self.area).inodes.insert(number);
        self.files.push(id);
        self.push(tree);

        Ok(id)
    }

    /// Makes a file shorter by whole blocks.
    pub(super) fn shorten(&mut self, id: InodeId, blocks: usize) -> Result<(), WriteError> {
        self.shorten_to(id, (blocks * self.layout.block) as u64)
    }

    /// Makes a file shorter, but frees nothing yet. The block that the size ends in
    /// keeps all its bytes.
    pub(super) fn shorten_to(&mut self, id: InodeId, size: u64) -> Result<(), WriteError> {
        let blocks = size.div_ceil(self.layout.block as u64);
        let file = self.handle(id);
        let now = self.now();
        self.drive.note(Note::Started(self.states.len()));
        let change = SetSize { file, size, now };
        let progress = self.volume.as_mut().unwrap().set_size(change)?;
        assert_eq!(progress, Progress::More);

        let mut tree = self.tree().clone();
        if let Some(node) = tree.nodes.get_mut(&id.number.0) {
            let node = Rc::make_mut(node);
            node.content
                .retain(|&(logical, _)| (logical as u64) < blocks);
            let next = self.states.len();
            self.history.resize((id.number.0, node), (size, next));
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
        let node = self.tree().nodes.get(&id.number.0);
        let size = node.map(|node| node.size);
        let volume = self.volume.as_mut().unwrap();
        let size = match size {
            Some(size) => size,
            None => volume.inode(file)?.metadata.size,
        };
        let progress = volume.set_size(SetSize { file, size, now })?;
        if progress == Progress::Done {
            self.end_of_shortening(id);
        }

        Ok(progress)
    }

    /// Follows a step that may have been the last one of a shortening.
    fn end_of_shortening(&mut self, id: InodeId) {
        let volume = self.volume.as_ref().unwrap();
        let waits = volume.orphans.get(id.number);
        if waits.is_some_and(|orphan| orphan.is_shortening()) {
            return;
        }
        if let Some(waits) = self.orphans.get_mut(&id.number.0) {
            waits.shortening = false;
            if !waits.nameless {
                self.orphans.remove(&id.number.0);
            }
        }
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
    /// wait. Then writes new bytes to some usable blocks that a file had, unless
    /// the trace has real writes that take them.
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
        usable.truncate(if self.area.writes { 0 } else { most });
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
            history: self.history.clone(),
            cost: self.cost,
        }
    }
}

/// The files of a tree that can change.
fn files_of(image: &Image, (layout, tree): (&Layout, &Tree)) -> Vec<InodeId> {
    tree.nodes
        .keys()
        .map(|&number| (number, layout.record(image, number)))
        .filter(|(_, record)| le32(record, 0x20) & 0x30 == 0)
        .map(|(number, record)| InodeId {
            number: InodeNumber(number),
            generation: le32(&record, 0x64),
        })
        .collect()
}

/// Bytes that no other state and no other sector has. None is 0.
fn new_bytes(state: usize, offset: u64, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    for (at, byte) in (offset..).zip(&mut bytes) {
        let word = (at / 8 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ state as u64;
        let mixed = word.wrapping_mul(0xff51_afd7_ed55_8ccd).to_be_bytes();
        *byte = mixed[(at % 8) as usize] | 1;
    }

    bytes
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

/// The complete record of a new inode without blocks, but for its checksum.
fn new_record(id: InodeId, (kind, now): (NewKind, Timestamp)) -> Vec<u8> {
    let mut record = vec![0; RECORD];
    let (mode, links) = match kind {
        NewKind::File => (0o100_640, 1),
        NewKind::Directory => (0o40_750, 2),
    };
    put16(&mut record, 0, mode);
    put16(&mut record, 0x1a, links);
    put32(&mut record, 0x20, 0x80000);
    put16(&mut record, 0x28, 0xf30a);
    put16(&mut record, 0x2c, 4);
    put32(&mut record, 0x64, id.generation);
    for fields in [[0x08, 0x8c], [0x0c, 0x84], [0x10, 0x88], [0x90, 0x94]] {
        put_time(&mut record, fields, now).unwrap();
    }

    record
}

/// Gives a new directory its only block.
fn give_block(record: &mut [u8], (layout, block): (&Layout, u64)) {
    put32(record, 0x04, u32::try_from(layout.block).unwrap());
    put32(record, 0x1c, u32::try_from(layout.block / 512).unwrap());
    put16(record, 0x2a, 1);
    put16(record, 0x38, 1);
    put32(record, 0x3c, u32::try_from(block).unwrap());
}

fn fill_new_directory(bytes: &mut [u8], (number, parent, seed): (u32, u32, u32)) {
    let end = bytes.len() - 12;
    for (at, inode, length) in [(0, number, 12), (12, parent, end - 12)] {
        put32(bytes, at, inode);
        put16(bytes, at + 4, u16::try_from(length).unwrap());
        bytes[at + 6] = if at == 0 { 1 } else { 2 };
        bytes[at + 7] = 2;
        bytes[at + 8] = b'.';
    }
    bytes[21] = b'.';
    bytes[end..end + 8].copy_from_slice(&[0, 0, 0, 0, 12, 0, 0, 0xde]);
    let sum = crc(seed, &bytes[..end]);
    put32(bytes, end + 8, sum);
}

/// Puts a name behind an entry that has room, or into an empty one.
fn add_name(
    volume: &mut Mounted,
    (entry, number, kind): (&Entry<'_>, u32, NewKind),
    budget: &mut Budget,
) -> Result<(), WriteError> {
    let need = (8 + entry.name.len()).next_multiple_of(4);
    let id = entry.directory.id;
    for (logical, &physical) in entry.blocks.iter().enumerate() {
        let image = volume.reader.edit(Edit {
            block: Block {
                physical: physical as u64,
                kind: BlockKind::Directory(id, logical as u64),
            },
            valid: |_: &[u8]| true,
            damage: Corruption::Directory(physical as u64),
            budget: &mut *budget,
        })?;
        let end = image.len() - 12;
        let mut at = 0;
        while at < end {
            let length = usize::from(le16(image, at + 4));
            let used = if le32(image, at) == 0 {
                0
            } else {
                (8 + usize::from(image[at + 6])).next_multiple_of(4)
            };
            if length - used < need {
                at += length;
                continue;
            }
            if used > 0 {
                put16(image, at + 4, u16::try_from(used).unwrap());
            }
            let place = at + used;
            put32(image, place, number);
            put16(image, place + 4, u16::try_from(length - used).unwrap());
            image[place + 6] = u8::try_from(entry.name.len()).unwrap();
            image[place + 7] = match kind {
                NewKind::File => 1,
                NewKind::Directory => 2,
            };
            image[place + 8..place + 8 + entry.name.len()].copy_from_slice(entry.name.as_bytes());
            let mut seed = crc(entry.layout.seed, &id.number.0.to_le_bytes());
            seed = crc(seed, &id.generation.to_le_bytes());
            let sum = crc(seed, &image[..end]);
            put32(image, end + 8, sum);
            return Ok(());
        }
    }

    panic!("lost+found is full");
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
