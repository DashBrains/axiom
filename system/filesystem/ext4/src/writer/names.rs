//! Creates, links, removes, and renames files. Each is one operation, so a power
//! cut leaves all of it or nothing.

use crate::cache::Budget;
use crate::extent::ExtentRun;
use crate::features::DIR_NLINK;
use crate::inode::EXTENTS;
use crate::mistake::{Mistake, planted};
use crate::{AccessList, Corruption, Inode, Kind, Timestamp};

use super::allocate::{NewInode, NewKind, NewRecord, Wanted};
use super::device::BlockWrite;
use super::edit::{RecordEdit, put, put_split};
use super::entries::{Grown, Growth, NewEntry};
use super::free::Work;
use super::insert::new_root;
use super::metadata::{check_content_change, check_metadata_change, check_mode, put_time};
use super::orphans::Usage;
use super::scan::{Answer, Named, ScanId};
use super::shorten::LastName;
use super::superblock::Change;
use super::write::{Reserve, put_blocks, put_size};
use super::{Handle, WritableVolume, WriteError};

/// The most names of one file. A directory counts one for each directory in it.
const MOST_LINKS: u16 = 65_000;
/// Bytes of a symbolic link that fit in its inode.
const SHORT_LINK: usize = 59;

/// What a new name leads to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NewNode<'a> {
    File,
    Directory,
    /// A symbolic link with this target.
    Symlink(&'a [u8]),
}

/// A new file, directory, or symbolic link.
#[derive(Clone, Copy, Debug)]
pub struct Create<'a> {
    /// The scan that found the name [missing](Answer::Missing).
    pub scan: ScanId,
    pub node: NewNode<'a>,
    /// Permission and special bits.
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub reserve: Reserve,
    pub now: Timestamp,
}

/// One more name for a file.
#[derive(Clone, Copy, Debug)]
pub struct Link {
    /// The scan that found the name [missing](Answer::Missing).
    pub scan: ScanId,
    pub file: Handle,
    pub reserve: Reserve,
    pub now: Timestamp,
}

/// A name to remove.
#[derive(Clone, Copy, Debug)]
pub struct Remove {
    /// The scan that [found](Answer::Found) the name.
    pub scan: ScanId,
    /// For a directory, the scan that found it [empty](Answer::Empty).
    pub empty: Option<ScanId>,
    /// Whether anybody has the file open.
    pub usage: Usage,
    pub now: Timestamp,
}

/// A new name for a file, in the place of its old one.
#[derive(Clone, Copy, Debug)]
pub struct Rename {
    /// The scan that [found](Answer::Found) the old name.
    pub from: ScanId,
    /// The scan for the new name. A file that it found is replaced.
    pub to: ScanId,
    /// If that is a directory, the scan that found it [empty](Answer::Empty).
    pub empty: Option<ScanId>,
    /// If a directory gets another parent, the scan that found the new one
    /// [apart](Answer::Apart) from it.
    pub ancestry: Option<ScanId>,
    /// Whether anybody has the replaced file open.
    pub usage: Usage,
    pub reserve: Reserve,
    pub now: Timestamp,
}

impl Rename {
    fn scans(&self) -> impl Iterator<Item = ScanId> + use<> {
        [Some(self.from), Some(self.to), self.empty, self.ancestry]
            .into_iter()
            .flatten()
    }
}

/// Where a new entry goes.
#[expect(
    clippy::large_enum_variant,
    reason = "a change has one of them, and allocates nothing"
)]
enum Room {
    /// A block of the directory that has room.
    Block(u64),
    New(Growth),
}

/// What an operation changes in the inode of a directory.
struct DirectoryChange {
    /// `None` keeps the count.
    links: Option<u16>,
    grown: Option<Grown>,
    now: Timestamp,
}

/// A file that a name leads to.
#[derive(Clone, Copy)]
struct Target {
    file: Handle,
    kind: Kind,
}

/// What a rename changed besides the entries.
struct Renamed {
    from: Handle,
    to: Handle,
    /// A directory that has another parent now.
    moved: Option<Handle>,
    /// A directory whose last name is gone.
    removed: Option<Handle>,
    /// A file whose last name is gone.
    nameless: Option<Handle>,
}

impl Named {
    fn target(&self) -> Result<Target, WriteError> {
        match self.answer {
            Answer::Found { file, kind } => Ok(Target { file, kind }),
            Answer::Missing | Answer::MissingInIndex => Err(WriteError::NotFound),
            Answer::More | Answer::Empty | Answer::NotEmpty | Answer::Below | Answer::Apart => {
                Err(WriteError::WrongScan)
            }
        }
    }

    /// The name must be free, and the directory must take a new one.
    fn check_free(&self) -> Result<(), WriteError> {
        match self.answer {
            Answer::Missing => Ok(()),
            Answer::MissingInIndex => Err(WriteError::Indexed),
            Answer::Found { .. } => Err(WriteError::Exists),
            Answer::More | Answer::Empty | Answer::NotEmpty | Answer::Below | Answer::Apart => {
                Err(WriteError::WrongScan)
            }
        }
    }

    fn entry(&self, target: Target) -> NewEntry<'_> {
        NewEntry {
            name: self.name.bytes(),
            inode: target.file.id.number,
            kind: target.kind,
        }
    }
}

impl NewNode<'_> {
    fn kind(&self) -> Kind {
        match self {
            Self::File => Kind::File,
            Self::Directory => Kind::Directory,
            Self::Symlink(_) => Kind::Symlink,
        }
    }

    /// Whether the content needs a block of its own.
    fn has_block(&self) -> bool {
        match self {
            Self::File => false,
            Self::Directory => true,
            Self::Symlink(target) => target.len() > SHORT_LINK,
        }
    }
}

impl<D: BlockWrite> WritableVolume<D> {
    /// Creates an empty file, an empty directory, or a symbolic link.
    ///
    /// # Errors
    ///
    /// Nothing changes after an error, and the scan stays. Damaged metadata and
    /// every failure but that of a single read freeze the volume. Besides these
    ///
    /// - `Exists` or `Indexed` if the scan found that,
    /// - `WrongScan` for one that is not complete or had another question,
    /// - `InvalidMode`, or `InvalidTarget` for a link whose target is empty, has
    ///   a zero byte, or is not shorter than a block,
    /// - `NotFound` for a directory without a name, `Protected`, or `AccessList`
    ///   for one with a default list,
    /// - `TooManyLinks`, `FileTooLarge`, and `NoSpace`.
    pub fn create(&mut self, new: Create<'_>) -> Result<Handle, WriteError> {
        self.start_change(new.now)?;
        let done = self.create_node(&new);
        let (file, directory) = self.finish_operation(done, new.now)?;
        self.data_waits = true;
        self.scans.directory_changed(directory);

        Ok(file)
    }

    /// Gives a file one more name.
    ///
    /// # Errors
    ///
    /// As for [`Self::create`]. `IsDirectory` for a directory, `NotFound` for a
    /// file without a name, and `TooManyLinks` for one with 65,000.
    pub fn link(&mut self, link: Link) -> Result<(), WriteError> {
        self.start_change(link.now)?;
        let done = self.link_file(&link);
        let directory = self.finish_operation(done, link.now)?;
        self.data_waits = true;
        self.scans.directory_changed(directory);

        Ok(())
    }

    /// Removes a name. Returns the file if that was its last one. It can still
    /// be read and written then, and the caller must call [`Self::release`] when
    /// nobody uses it any more.
    ///
    /// # Errors
    ///
    /// Nothing changes after an error, and the scans stay. As for
    /// [`Self::create`], and
    ///
    /// - `NotFound` if the scan did not find the name,
    /// - `IsDirectory` for a directory without a scan of its entries, and
    ///   `NotEmpty` if that found one,
    /// - `Unsupported` if this is the last name of a file whose blocks cannot be
    ///   freed,
    /// - `TooManyOrphans` if too many files wait to be released.
    pub fn remove(&mut self, entry: Remove) -> Result<Option<Handle>, WriteError> {
        self.start_change(entry.now)?;
        let done = self.remove_name(&entry);
        let (directory, removed, nameless) = self.finish_operation(done, entry.now)?;
        self.data_waits = true;
        self.scans.directory_changed(directory);
        if let Some(removed) = removed {
            self.scans.directory_removed(removed);
        }

        Ok(nameless)
    }

    /// Gives a file another name, also in another directory, and replaces what
    /// has that name. Returns the replaced file as [`Self::remove`] does. Two
    /// names of the same file both stay.
    ///
    /// # Errors
    ///
    /// Nothing changes after an error, and the scans stay. As for
    /// [`Self::create`] and [`Self::remove`], and
    ///
    /// - `IsDirectory` for a file in the place of a directory, and
    ///   `NotDirectory` for the reverse,
    /// - `BelowItself` for a directory that would move into itself.
    pub fn rename(&mut self, change: Rename) -> Result<Option<Handle>, WriteError> {
        self.start_change(change.now)?;
        let done = self.move_name(&change);
        let done = self.finish_operation(done, change.now)?;
        for scan in change.scans() {
            self.scans.end(scan);
        }
        let Some(renamed) = done else {
            return Ok(None);
        };

        self.data_waits = true;
        self.scans.directory_changed(renamed.from);
        self.scans.directory_changed(renamed.to);
        if let Some(moved) = renamed.moved {
            self.scans.directory_changed(moved);
            self.scans.parent_changed();
        }
        if let Some(removed) = renamed.removed {
            self.scans.directory_removed(removed);
        }

        Ok(renamed.nameless)
    }

    fn create_node(&mut self, new: &Create<'_>) -> Result<(Handle, Handle), WriteError> {
        let named = self.named(new.scan)?;
        named.check_free()?;
        check_mode(new.mode)?;
        if let NewNode::Symlink(target) = new.node {
            self.check_target(target)?;
        }
        let kind = new.node.kind();
        let mut budget = Budget::for_change();
        let parent = self.changing(named.directory, &mut budget)?;
        check_named(&parent)?;
        // A list that the reader could not look for counts as one.
        if parent.metadata.default_access_list != AccessList::Absent {
            return Err(WriteError::AccessList);
        }
        let links = self.links_after(&parent, i32::from(kind == Kind::Directory))?;

        let mut work = Work {
            inode: &parent,
            budget: &mut budget,
        };
        let room = self.room_for(&named, &mut work)?;
        let own = u64::from(new.node.has_block());
        self.prepare_blocks((own, &room), (new.reserve, new.now))?;

        let new_kind = match new.node {
            NewNode::File | NewNode::Symlink(_) => NewKind::File,
            NewNode::Directory => NewKind::Directory,
        };
        let near = self.group_of_inode(&parent);
        #[cfg(test)]
        let near = self.near.unwrap_or(near);
        let inode = self.allocate_inode((near, new_kind), work.budget)?;
        let block = if own > 0 {
            let wanted = Wanted {
                goal: None,
                near: self.group_of_number(inode.id.number),
                length: 1,
            };
            Some(self.allocate(wanted, work.budget)?.start)
        } else {
            None
        };
        self.write_new_node((new, &inode, block), work.budget)?;
        if let (NewNode::Directory, Some(block)) = (new.node, block) {
            let seed = self
                .reader
                .metadata_seed()?
                .inode(inode.id.number.0, inode.id.generation);
            self.write_first_leaf((block, seed), [inode.id.number, parent.id.number])?;
        }

        let entry = NewEntry {
            name: named.name.bytes(),
            inode: inode.id.number,
            kind,
        };
        let grown = self.insert_name((entry, &room), &mut work)?;
        let change = DirectoryChange {
            links,
            grown,
            now: new.now,
        };
        self.change_directory((&parent, change), work.budget)?;
        self.reader
            .edit_superblock(Change::Totals(self.space.totals()))?;
        self.keep_reserve((own, &room), new.reserve)?;
        #[cfg(test)]
        self.note_visits(&budget);

        // The only write comes after every refusal.
        if let (NewNode::Symlink(target), Some(block)) = (new.node, block) {
            let owner = Corruption::Inode(inode.id.number.0);
            self.check_no_image(&(block..block + 1), owner)?;
            if planted(Mistake::TargetAfterCommit) {
                self.reader.device.changed.join();
                self.space.join();
                self.commit(new.now)?;
            }
            self.write_target(target, block)?;
        }

        let file = Handle {
            mount: self.reader.mount,
            id: inode.id,
        };
        Ok((file, named.directory))
    }

    fn link_file(&mut self, link: &Link) -> Result<Handle, WriteError> {
        let named = self.named(link.scan)?;
        named.check_free()?;
        let mut budget = Budget::for_change();
        let file = self.inode_with(link.file, &mut budget)?;
        if file.metadata.kind == Kind::Directory {
            return Err(WriteError::IsDirectory);
        }
        check_named(&file)?;
        check_metadata_change(&file)?;
        let links = file
            .metadata
            .links
            .filter(|&links| links < MOST_LINKS)
            .ok_or(WriteError::TooManyLinks)?;
        let parent = self.changing(named.directory, &mut budget)?;
        check_named(&parent)?;

        let mut work = Work {
            inode: &parent,
            budget: &mut budget,
        };
        let room = self.room_for(&named, &mut work)?;
        self.prepare_blocks((0, &room), (link.reserve, link.now))?;
        let target = Target {
            file: link.file,
            kind: file.metadata.kind,
        };
        let grown = self.insert_name((named.entry(target), &room), &mut work)?;
        let change = DirectoryChange {
            links: None,
            grown,
            now: link.now,
        };
        self.change_directory((&parent, change), work.budget)?;
        let links = if planted(Mistake::KeepLinksOfFile) {
            links
        } else {
            links + 1
        };
        self.change_links((&file, links, link.now), work.budget)?;
        self.reader
            .edit_superblock(Change::Totals(self.space.totals()))?;
        self.keep_reserve((0, &room), link.reserve)?;
        #[cfg(test)]
        self.note_visits(&budget);

        Ok(named.directory)
    }

    /// Returns the directory, the removed directory, and the file without a name.
    fn remove_name(
        &mut self,
        remove: &Remove,
    ) -> Result<(Handle, Option<Handle>, Option<Handle>), WriteError> {
        for scan in [Some(remove.scan), remove.empty].into_iter().flatten() {
            self.check_scan(scan)?;
        }
        let named = self.named(remove.scan)?;
        let target = named.target()?;
        let mut budget = Budget::for_change();
        let parent = self.changing(named.directory, &mut budget)?;
        let file = self.inode_with(target.file, &mut budget)?;
        let is_directory = target.kind == Kind::Directory;
        if is_directory && remove.empty.is_none() {
            return Err(WriteError::IsDirectory);
        }
        self.check_replaced((&file, named.directory), remove.empty)?;
        let links = self.links_after(&parent, -i32::from(is_directory))?;

        let mut work = Work {
            inode: &parent,
            budget: &mut budget,
        };
        let leaf = self.leaf(entry_block(&named)?, &mut work)?;
        self.remove_entry((leaf, named.entry(target)), work.budget)?;
        let change = DirectoryChange {
            links,
            grown: None,
            now: remove.now,
        };
        self.change_directory((&parent, change), work.budget)?;
        let last = LastName {
            usage: remove.usage,
            now: remove.now,
        };
        let nameless = self.lose_name((&file, last), work.budget)?;
        #[cfg(test)]
        self.note_visits(&budget);

        Ok((
            named.directory,
            is_directory.then_some(target.file),
            nameless.then_some(target.file),
        ))
    }

    /// Returns `None` if both names lead to the same file.
    fn move_name(&mut self, change: &Rename) -> Result<Option<Renamed>, WriteError> {
        for scan in change.scans() {
            self.check_scan(scan)?;
        }
        let from = self.named(change.from)?;
        let to = self.named(change.to)?;
        let moved = from.target()?;
        let replaced = if let Answer::Found { file, kind } = to.answer {
            Some(Target { file, kind })
        } else {
            to.check_free()?;
            None
        };
        if replaced.is_some_and(|target| target.file == moved.file) {
            if change.empty.is_some() || change.ancestry.is_some() {
                return Err(WriteError::WrongScan);
            }
            return Ok(None);
        }

        let is_directory = moved.kind == Kind::Directory;
        if let Some(target) = &replaced {
            match (is_directory, target.kind == Kind::Directory) {
                (true, false) => return Err(WriteError::NotDirectory),
                (false, true) => return Err(WriteError::IsDirectory),
                (true, true) | (false, false) => {}
            }
        } else if change.empty.is_some() {
            return Err(WriteError::WrongScan);
        }
        let same_parent = from.directory == to.directory;
        let new_parent = is_directory && !same_parent;
        if new_parent {
            self.found_apart(change.ancestry, (moved.file, to.directory))?;
        } else if change.ancestry.is_some() {
            return Err(WriteError::WrongScan);
        }

        let mut budget = Budget::for_change();
        let old = self.changing(from.directory, &mut budget)?;
        let new = if same_parent {
            old.clone()
        } else {
            self.changing(to.directory, &mut budget)?
        };
        check_named(&new)?;
        let file = self.inode_with(moved.file, &mut budget)?;
        if new_parent {
            check_content_change(&file, &self.reader.sb.geometry)?;
        } else {
            check_metadata_change(&file)?;
        }
        let gone = match &replaced {
            Some(target) => {
                let gone = self.inode_with(target.file, &mut budget)?;
                self.check_replaced((&gone, to.directory), change.empty)?;
                Some(gone)
            }
            None => None,
        };
        let lost = i32::from(is_directory && gone.is_some());
        let moves = i32::from(new_parent);
        let links = self.links_after(&new, moves - lost)?;
        let old_links = self.links_after(&old, -moves)?;

        let mut work = Work {
            inode: &old,
            budget: &mut budget,
        };
        let old_leaf = self.leaf(entry_block(&from)?, &mut work)?;
        let room = if replaced.is_some() {
            None
        } else if same_parent
            && to.block.is_none()
            && self.has_room_without((old_leaf, from.entry(moved), to.name.bytes()), work.budget)?
        {
            Some(Room::Block(entry_block(&from)?))
        } else {
            work.inode = &new;
            Some(self.room_for(&to, &mut work)?)
        };
        if let Some(room) = &room {
            self.prepare_blocks((0, room), (change.reserve, change.now))?;
        }

        // The old entry goes first, because the new one can take its bytes, and
        // because a new block can change the tree of the directory.
        if !planted(Mistake::RenameKeepsOldName) {
            self.remove_entry((old_leaf, from.entry(moved)), work.budget)?;
        }
        work.inode = &new;
        let grown = match (&room, &replaced) {
            (Some(room), _) => self.insert_name((to.entry(moved), room), &mut work)?,
            (None, Some(target)) => {
                let leaf = self.leaf(entry_block(&to)?, &mut work)?;
                let old = target.file.id.number;
                self.replace_entry((leaf, old, to.entry(moved)), work.budget)?;
                None
            }
            (None, None) => return Err(WriteError::WrongScan),
        };
        if new_parent && !planted(Mistake::KeepParent) {
            let numbers = (old.id.number, new.id.number);
            work.inode = &file;
            self.change_parent(numbers, &mut work)?;
        }

        let now = change.now;
        self.change_directory((&new, DirectoryChange { links, grown, now }), work.budget)?;
        if !same_parent {
            let change = DirectoryChange {
                links: old_links,
                grown: None,
                now,
            };
            self.change_directory((&old, change), work.budget)?;
        }
        self.reader.edit_inode(RecordEdit {
            inode: &file,
            apply: |record: &mut [u8]| put_time(record, [0x0c, 0x84], now),
            budget: work.budget,
        })?;
        let mut nameless = None;
        if let (Some(gone), Some(target)) = (&gone, &replaced)
            && !planted(Mistake::ForgetReplacedFile)
        {
            let last = LastName {
                usage: change.usage,
                now,
            };
            nameless = self
                .lose_name((gone, last), work.budget)?
                .then_some(target.file);
        }
        if let Some(room) = &room {
            self.reader
                .edit_superblock(Change::Totals(self.space.totals()))?;
            self.keep_reserve((0, room), change.reserve)?;
        }
        #[cfg(test)]
        self.note_visits(&budget);

        Ok(Some(Renamed {
            from: from.directory,
            to: to.directory,
            moved: new_parent.then_some(moved.file),
            removed: replaced.filter(|_| is_directory).map(|target| target.file),
            nameless,
        }))
    }

    /// A directory whose entries can change.
    fn changing(&mut self, directory: Handle, budget: &mut Budget) -> Result<Inode, WriteError> {
        let inode = self.directory(directory, budget)?;
        check_content_change(&inode, &self.reader.sb.geometry)?;

        Ok(inode)
    }

    /// Checks a directory that loses its name in `parent`. For another file,
    /// there must be no scan.
    fn check_replaced(
        &mut self,
        (file, parent): (&Inode, Handle),
        empty: Option<ScanId>,
    ) -> Result<(), WriteError> {
        if file.metadata.kind != Kind::Directory {
            return match empty {
                Some(_) => Err(WriteError::WrongScan),
                None => Ok(()),
            };
        }
        let named = self.found_empty(empty, self.handle_of(file))?;
        if named != parent.id.number || !matches!(file.metadata.links, None | Some(2)) {
            return Err(WriteError::Corrupted(file.corrupt()));
        }

        Ok(())
    }

    fn check_target(&self, target: &[u8]) -> Result<(), WriteError> {
        let longest = self.reader.sb.geometry.block_bytes() - 1;
        if !(1..=longest).contains(&target.len()) || target.contains(&0) {
            return Err(WriteError::InvalidTarget);
        }

        Ok(())
    }

    /// The new link count of a directory, or `None` if it stays.
    fn links_after(&self, directory: &Inode, change: i32) -> Result<Option<u16>, WriteError> {
        // A count of 1 stands for too many, and stays.
        let Some(links) = directory.metadata.links else {
            return Ok(None);
        };
        let damage = WriteError::Corrupted(directory.corrupt());
        let new = i32::from(links) + change;
        if links < 2 || new < 2 {
            return Err(damage);
        }
        if change == 0 || planted(Mistake::KeepLinksOfParent) {
            return Ok(None);
        }
        // Another system can have counted further. It still counts down.
        if change < 0 || new <= i32::from(MOST_LINKS) {
            return u16::try_from(new).map(Some).map_err(|_| damage);
        }

        let features = self.reader.sb.info.features;
        if features.read_only_compatible & DIR_NLINK == 0 {
            return Err(WriteError::TooManyLinks);
        }
        Ok(Some(1))
    }

    fn room_for(&mut self, named: &Named, work: &mut Work<'_>) -> Result<Room, WriteError> {
        match named.block {
            Some(block) => Ok(Room::Block(block)),
            None => self.plan_growth(work).map(Room::New),
        }
    }

    /// Makes blocks usable that wait for a commit, before the operation changes
    /// anything. `own` blocks are for a new file.
    fn prepare_blocks(
        &mut self,
        (own, room): (u64, &Room),
        (reserve, now): (Reserve, Timestamp),
    ) -> Result<(), WriteError> {
        let (least, most) = match room {
            Room::Block(_) => (own, own),
            Room::New(growth) => (own + growth.least, own + growth.most),
        };
        if most == 0 {
            return Ok(());
        }
        let left = self.blocks_left_by(reserve);
        if least > 0 && self.space.totals().free_blocks < left + least {
            return Err(WriteError::NoSpace);
        }

        self.release_space(most, now)
    }

    /// Checks that an operation with new blocks left the reserve. Nodes for a
    /// block that the directory already had can take from it.
    fn keep_reserve(&self, (own, room): (u64, &Room), reserve: Reserve) -> Result<(), WriteError> {
        let takes = own > 0 || matches!(room, Room::New(growth) if growth.least > 0);
        if takes && self.space.totals().free_blocks < self.blocks_left_by(reserve) {
            return Err(WriteError::NoSpace);
        }

        Ok(())
    }

    /// Writes the inode of a new node.
    fn write_new_node(
        &mut self,
        (new, inode, block): (&Create<'_>, &NewInode, Option<u64>),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        let geometry = &self.reader.sb.geometry;
        let block_size = u64::from(geometry.block_size);
        let (type_bits, links, size) = match new.node {
            NewNode::File => (0x8000, 1, 0),
            NewNode::Directory => (0x4000, 2, block_size),
            NewNode::Symlink(target) => (0xa000, 1, target.len() as u64),
        };
        let run = block.map(|block| ExtentRun {
            logical: 0..1,
            physical: block..block + 1,
            unwritten: false,
        });
        let short = match new.node {
            NewNode::Symlink(target) if block.is_none() => Some(target),
            NewNode::Symlink(_) | NewNode::File | NewNode::Directory => None,
        };
        let units = block.map_or(0, |_| block_size / 512);

        self.write_new_inode(NewRecord {
            new: inode,
            apply: |record: &mut [u8]| {
                put(record, 0, (type_bits | new.mode).to_le_bytes())?;
                put_split(record, [0x02, 0x78], new.uid)?;
                put_split(record, [0x18, 0x7a], new.gid)?;
                put(record, 0x1a, u16::to_le_bytes(links))?;
                put_size(record, size)?;
                put_blocks(record, units)?;
                if let Some(target) = short {
                    record
                        .get_mut(0x28..)?
                        .get_mut(..target.len())?
                        .copy_from_slice(target);
                } else {
                    put(record, 0x20, EXTENTS.to_le_bytes())?;
                    put(record, 0x28, new_root(run.as_ref())?)?;
                }
                for place in [[0x08, 0x8c], [0x0c, 0x84], [0x10, 0x88], [0x90, 0x94]] {
                    put_time(record, place, new.now)?;
                }

                Some(())
            },
            budget,
        })
    }

    /// Writes the block of a long link, with zeros behind the target.
    fn write_target(&mut self, target: &[u8], block: u64) -> Result<(), WriteError> {
        if !planted(Mistake::DirtyLinkTarget) {
            self.scratch.fill(0);
        }
        self.scratch
            .get_mut(..target.len())
            .ok_or(WriteError::InvalidTarget)?
            .copy_from_slice(target);

        self.write_scratch(block)
    }

    fn insert_name(
        &mut self,
        (entry, room): (NewEntry<'_>, &Room),
        work: &mut Work<'_>,
    ) -> Result<Option<Grown>, WriteError> {
        let (leaf, grown) = match room {
            Room::Block(block) => (self.leaf(*block, work)?, None),
            Room::New(growth) => {
                let (leaf, grown) = self.grow(growth, work)?;
                (leaf, Some(grown))
            }
        };
        self.add_entry((leaf, entry), work.budget)?;

        Ok(grown)
    }

    fn change_directory(
        &mut self,
        (directory, change): (&Inode, DirectoryChange),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        let DirectoryChange { links, grown, now } = change;
        let block_size = u64::from(self.reader.sb.geometry.block_size);
        let unit = block_size / u64::from(directory.block_unit);

        self.reader.edit_inode(RecordEdit {
            inode: directory,
            apply: |record: &mut [u8]| {
                if let Some(links) = links {
                    put(record, 0x1a, links.to_le_bytes())?;
                }
                if let Some(grown) = grown {
                    if let Some(root) = grown.root {
                        put(record, 0x28, root)?;
                    }
                    put_blocks(record, directory.blocks + grown.blocks * unit)?;
                    put_size(record, grown.size)?;
                }
                put_time(record, [0x10, 0x88], now)?;
                put_time(record, [0x0c, 0x84], now)
            },
            budget,
        })
    }

    fn change_links(
        &mut self,
        (file, links, now): (&Inode, u16, Timestamp),
        budget: &mut Budget,
    ) -> Result<(), WriteError> {
        self.reader.edit_inode(RecordEdit {
            inode: file,
            apply: |record: &mut [u8]| {
                put(record, 0x1a, links.to_le_bytes())?;
                put_time(record, [0x0c, 0x84], now)
            },
            budget,
        })
    }

    /// Takes one name from a file. Returns true if that was its last one.
    fn lose_name(
        &mut self,
        (file, lost): (&Inode, LastName),
        budget: &mut Budget,
    ) -> Result<bool, WriteError> {
        let is_directory = file.metadata.kind == Kind::Directory;
        let left = match file.metadata.links {
            // Its own entry and `.` go together.
            _ if is_directory => 0,
            Some(links) if links > 0 => links - 1,
            Some(_) | None => return Err(WriteError::Corrupted(file.corrupt())),
        };
        if left > 0 {
            check_metadata_change(file)?;
            self.change_links((file, left, lost.now), budget)?;
            return Ok(false);
        }

        let mut work = Work {
            inode: file,
            budget,
        };
        self.lose_last_name(lost, &mut work)?;

        Ok(true)
    }
}

/// The block that a scan found the entry in.
fn entry_block(named: &Named) -> Result<u64, WriteError> {
    named.block.ok_or(WriteError::WrongScan)
}

/// A file or directory without a name takes no new one.
pub(super) fn check_named(inode: &Inode) -> Result<(), WriteError> {
    if inode.is_nameless() {
        return Err(WriteError::NotFound);
    }

    Ok(())
}
