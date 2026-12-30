//! Drives a volume and a model of it side by side.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::super::metadata::SetMetadata;
use super::super::opening::{OpenStep, Opening};
use super::super::volume::{Handle, Scope, Sync, WritableVolume};
use super::super::{OpenError, WriteError};
use super::bytes::{Rng, le32};
use super::disk::{Drive, Event, Image, Note};
use super::walk::{Layout, Node, Time, Tree, walk};
use crate::{Inode, InodeId, InodeNumber, Timestamp};

/// All that happened to a disk, and every state of the model.
pub(super) struct Trace {
    pub(super) base: Image,
    pub(super) events: Vec<Event>,
    pub(super) states: Vec<Tree>,
}

pub(super) type Mounted = WritableVolume<Drive>;

pub(super) struct Life {
    base: Image,
    pub(super) drive: Drive,
    pub(super) volume: Option<Mounted>,
    pub(super) states: Vec<Tree>,
    /// The files that take changes.
    pub(super) files: Vec<InodeId>,
    pub(super) random: Rng,
    clock: i64,
    /// The last state that changed more than times.
    data: usize,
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
        let tree = walk(&base).unwrap().tree;

        Self::with_tree(base, tree, stream)
    }

    /// For a volume that needs recovery, whose tree the test knows.
    pub(super) fn with_tree(base: Image, tree: Tree, stream: u64) -> Self {
        let layout = Layout::read(&base);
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
            volume: None,
            states: vec![tree],
            files,
            random: Rng::new(stream),
            clock: 1_800_000_000,
            data: 0,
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

        Ok(())
    }

    pub(super) fn unmount(&mut self) -> Result<(), WriteError> {
        let now = self.now();
        let last = self.states.len() - 1;
        let result = self.volume.take().unwrap().unmount(now);
        match result {
            Ok(_) => {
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
        }
    }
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
        && stamp(got.accessed) == node.accessed
        && stamp(got.changed) == node.changed
        && stamp(got.modified) == node.modified;

    if same {
        Ok(())
    } else {
        Err(format!("{got:?} is not {node:?}"))
    }
}
