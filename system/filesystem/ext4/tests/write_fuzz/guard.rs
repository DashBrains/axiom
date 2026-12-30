//! The device of a volume, which judges every request.
//!
//! A write is one of these, or the test fails:
//!
//! - A new header of the journal, once everything before it is durable.
//! - The next block of the log, under a durable header. The commit block must
//!   complete a transaction that a replay accepts, and each of its images changes
//!   only what the operations since the last commit named.
//! - An image of a durable transaction that goes home.
//! - Bytes of the file that the running call names, in a block that the file has
//!   for its bytes or that the bitmap calls free. No other call may have taken
//!   that block, and the running one may not read it as metadata.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use ext4::{BlockRead, BlockWrite, DeviceError, Persistence};

use super::ground::{
    Bytes, Claims, DESCRIPTOR, Fixed, Header, Layout, MAGIC, RECORD, State, be32, crc, crc_without,
    le16, le32, orphan_entries, split,
};
use super::log::{self, COMMIT, Start, Transaction, WORD, transaction};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Requests {
    pub(crate) reads: usize,
    pub(crate) writes: usize,
    pub(crate) flushes: usize,
}

/// Whose bytes a call can write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Target {
    Nobody,
    /// A link that the call creates in this directory. All its blocks are new.
    NewLink(u32),
    /// The file, and the logical blocks that the call looks for in its tree.
    File(u32, [usize; 2]),
}

pub(crate) struct Guard {
    layout: Arc<Layout>,
    pub(crate) state: State,
    /// The volume after the last commit. With damage, bytes of one file can
    /// already lie over the tree of another one that the next commit changes.
    committed: State,
    fixed: HashMap<usize, Fixed>,
    header: Header,
    /// The next block of the log, and what lies in it from there on.
    next: usize,
    sequence: u32,
    pending: BTreeMap<usize, Bytes>,
    /// Writes since the last flush.
    waiting: usize,
    /// The last commit block is not flushed yet.
    uncertain: bool,
    /// The last header is not flushed yet.
    new_header: bool,
    /// The inodes that the operations since the last commit named.
    named: BTreeSet<u32>,
    /// Those of them that are new. What the disk has under their numbers belongs
    /// to an earlier file, which a damaged bitmap may call gone.
    new: BTreeSet<u32>,
    /// The inodes that a mount finishes.
    finishing: BTreeSet<u32>,
    pub(crate) target: Target,
    /// The free blocks that got bytes since the last commit, with the file that
    /// has them. A new link has no number yet.
    taken: BTreeMap<usize, Option<u32>>,
    pub(crate) data_writes: usize,
    pub(crate) commits: usize,
    /// Since the volume was opened.
    writes: usize,
    /// Of the running call.
    pub(crate) requests: Requests,
    pub(crate) limit: Requests,
    first_read: bool,
}

macro_rules! ensure {
    ($condition:expr, $($message:tt)*) => {
        if !$condition {
            return Err(format!($($message)*));
        }
    };
}

/// The bytes that differ are all in one of these ranges.
fn only_in(old: &[u8], new: &[u8], ranges: &[(usize, usize)]) -> bool {
    old.iter()
        .zip(new)
        .enumerate()
        .filter(|(_, (old, new))| old != new)
        .all(|(at, _)| {
            ranges
                .iter()
                .any(|&(start, length)| (start..start + length).contains(&at))
        })
}

impl Guard {
    pub(crate) fn new(layout: Arc<Layout>, state: State) -> Self {
        let header = Header::of(state.disk.read(layout.journal[0]));
        let mut guard = Self {
            fixed: HashMap::new(),
            layout,
            committed: state.clone(),
            state,
            header,
            next: 1,
            sequence: 0,
            pending: BTreeMap::new(),
            waiting: 0,
            uncertain: false,
            new_header: false,
            named: BTreeSet::new(),
            new: BTreeSet::new(),
            finishing: BTreeSet::new(),
            target: Target::Nobody,
            taken: BTreeMap::new(),
            data_writes: 0,
            commits: 0,
            writes: 0,
            requests: Requests::default(),
            limit: Requests::default(),
            first_read: true,
        };
        guard.restart();

        guard
    }

    /// The volume is about to be opened, with what is on the disk now.
    pub(crate) fn restart(&mut self) {
        log::replay(&self.layout, &mut self.state);
        self.committed = self.state.clone();
        self.fixed = self.layout.fixed(&self.state);
        self.header = Header::of(self.state.disk.read(self.layout.journal[0]));
        // Nothing goes into the log before a new header.
        self.next = usize::MAX;
        self.pending.clear();
        self.waiting = 0;
        self.uncertain = false;
        self.new_header = false;
        self.named.clear();
        self.new.clear();
        self.taken.clear();
        self.finishing = self.layout.orphans(&self.state);
        self.target = Target::Nobody;
        self.first_read = true;
        self.writes = 0;
    }

    /// Whether anything was written since the volume was opened.
    pub(crate) fn has_written(&self) -> bool {
        self.writes > 0
    }

    /// The mount has ended, so only calls change files. Its last steps can still
    /// wait for a commit.
    pub(crate) fn opened(&mut self) {
        self.named.append(&mut self.finishing);
    }

    /// A call succeeded that changed these inodes.
    pub(crate) fn name(&mut self, inodes: impl IntoIterator<Item = u32>) {
        self.named.extend(inodes);
    }

    /// A call succeeded that made this inode.
    pub(crate) fn name_new(&mut self, inode: u32) {
        self.new.insert(inode);
    }

    /// The blocks that an inode had at the last commit.
    pub(crate) fn claims(&self, inode: u32) -> Claims {
        if self.new.contains(&inode) {
            return Claims::default();
        }

        self.layout.claims(&self.committed, inode)
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) {
        let block = self.layout.block;
        let offset = usize::try_from(offset).unwrap();
        if self.first_read {
            assert_eq!((offset, output.len()), (0, 4096), "the first read");
            self.first_read = false;
        } else {
            assert!(
                offset.is_multiple_of(block) && output.len() == block,
                "a read of {} bytes at {offset}",
                output.len()
            );
        }
        self.requests.reads += 1;
        assert!(self.requests.reads <= self.limit.reads, "too many reads");

        for (index, bytes) in output.chunks_mut(block).enumerate() {
            bytes.copy_from_slice(self.state.disk.read(offset / block + index));
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) {
        let size = self.layout.block;
        let offset = usize::try_from(offset).unwrap();
        assert!(offset.is_multiple_of(size) && data.len().is_multiple_of(size));
        assert!((1..=32 * 1024).contains(&data.len()));
        let first = offset / size;
        assert!(
            first + data.len() / size <= self.layout.blocks,
            "a write outside the volume"
        );
        self.requests.writes += 1;
        self.writes += 1;
        assert!(self.requests.writes <= self.limit.writes, "too many writes");

        let is_data = data
            .chunks(size)
            .enumerate()
            .map(|(index, bytes)| {
                let block = first + index;
                let done = match self.fixed.get(&block) {
                    Some(&Fixed::Journal(0)) => self.header(bytes).map(|()| false),
                    Some(&Fixed::Journal(place)) => self.record(place, bytes).map(|()| false),
                    _ => self.home(block, bytes),
                };
                self.state.disk.write(block, bytes);

                done.unwrap_or_else(|error| panic!("a write to block {block}: {error}"))
            })
            .fold(false, |any, is_data| any | is_data);
        self.data_writes += usize::from(is_data);
        self.waiting += 1;
    }

    fn flush(&mut self) {
        self.requests.flushes += 1;
        assert!(
            self.requests.flushes <= self.limit.flushes,
            "too many flushes"
        );
        self.waiting = 0;
        self.uncertain = false;
        self.new_header = false;
    }

    fn header(&mut self, new: &[u8]) -> Result<(), String> {
        ensure!(self.waiting == 0, "a header before a flush");
        ensure!(self.pending.is_empty(), "a header in a transaction");
        for (&block, logged) in &self.state.logged {
            ensure!(
                *self.state.disk.read(block) == logged.bytes,
                "block {block} is lost with the log"
            );
        }
        let old = self.state.disk.read(self.layout.journal[0]);
        let fields = [
            (0x18, 8),
            (0x28, 4),
            (0x30, 16),
            (0x50, 1),
            (0x54, 8),
            (0xf4, 12),
        ];
        ensure!(only_in(old, new, &fields), "a wrong field of the header");
        let sb = self.superblock_at_home();
        let mark = crc(
            crc(crc(u32::MAX, &new[..0xf8]), &sb[0x2c..0x36]),
            &sb[0x40..0x44],
        );
        ensure!(
            be32(new, 0xf4) == WORD && be32(new, 0xf8) == mark,
            "the mark of the header"
        );
        ensure!(
            be32(new, 0xfc) == crc_without(u32::MAX, &new[..1024], 0xfc),
            "the checksum of the header"
        );
        let old = self.header;
        let header = Header::of(new);
        let starts = old.start == 0 && header == Header { start: 1, ..old };
        ensure!(
            header.start <= 1 && (starts || header.uuid != old.uuid),
            "{old:?} became {header:?}"
        );

        self.header = header;
        self.new_header = true;
        self.next = 1;
        // Before the start, only the flags of the superblock are logged.
        self.sequence = header.sequence.wrapping_sub(1 - header.start);
        self.state.logged.clear();

        Ok(())
    }

    fn superblock_at_home(&self) -> Vec<u8> {
        let (block, at) = self.layout.superblock_at();

        self.state.disk.read(block)[at..at + 1024].to_vec()
    }

    fn record(&mut self, place: usize, bytes: &[u8]) -> Result<(), String> {
        ensure!(place >= self.next, "log block {place} is in use");
        ensure!(!self.new_header, "a record under a header that can be lost");
        let twice = self.pending.insert(place, bytes.into()).is_some();
        ensure!(!twice, "log block {place} is written twice");
        if be32(bytes, 0) != MAGIC || be32(bytes, 4) != COMMIT {
            return Ok(());
        }

        ensure!(self.waiting == 0, "a commit block before a flush");
        let start = Start {
            at: self.next,
            sequence: self.sequence,
        };
        let done = transaction(&self.header, start, |place| self.pending.get(&place))
            .filter(|done| done.end == place && place + 1 - self.next == self.pending.len())
            .ok_or("no replay accepts the transaction")?;
        ensure!(
            done.images.len() <= 128,
            "a transaction with too many blocks"
        );
        ensure!(
            place < self.layout.journal.len(),
            "a transaction behind the log"
        );
        self.check(&done)?;

        self.state.logged.extend(done.images);
        self.committed = self.state.clone();
        self.next = place + 1;
        self.sequence = self.sequence.wrapping_add(1);
        self.pending.clear();
        self.named.clear();
        self.new.clear();
        self.taken.clear();
        self.commits += 1;
        self.uncertain = true;

        Ok(())
    }

    /// Returns true for bytes of a file.
    fn home(&mut self, block: usize, bytes: &[u8]) -> Result<bool, String> {
        if let Some(logged) = self.state.logged.get(&block) {
            ensure!(*logged.bytes == *bytes, "it has another image in the log");
            ensure!(!self.uncertain, "its image is not durable");
            return Ok(false);
        }
        ensure!(
            !self.is_fixed(block),
            "fixed metadata {:?} without a copy in the log",
            self.fixed[&block]
        );
        let (owner, inode, way) = match self.target {
            Target::Nobody => return Err("no call writes to a file".into()),
            Target::NewLink(directory) => (None, directory, Vec::new()),
            Target::File(number, _) if self.new.contains(&number) => {
                (Some(number), number, Vec::new())
            }
            Target::File(number, logical) => {
                let way =
                    logical.map(|logical| self.layout.way(&self.committed, (number, logical)));
                (Some(number), number, way.concat())
            }
        };
        let claims = self.claims(inode);
        ensure!(
            claims.attributes != Some(block) && !way.contains(&block),
            "it has metadata that {:?} reads",
            self.target
        );
        if owner.is_some() && claims.has_data(block) {
            return Ok(true);
        }

        ensure!(
            self.is_free(block),
            "it belongs to another file than {:?}",
            self.target
        );
        // Two links are two files.
        let other = self.taken.insert(block, owner);
        ensure!(
            other.is_none() || owner.is_some() && other == Some(owner),
            "{other:?} took it before {:?}",
            self.target
        );

        Ok(true)
    }

    /// True for a block that an operation can take. A bitmap that is damaged can
    /// say so of any block.
    pub(crate) fn is_free(&self, block: usize) -> bool {
        self.layout.is_free(&self.committed, block) && !self.is_fixed(block)
    }

    /// True for metadata of the volume itself, as the descriptors place it.
    pub(crate) fn is_fixed(&self, block: usize) -> bool {
        self.fixed.contains_key(&block)
    }

    /// Compares each image with the block that it replaces.
    fn check(&self, done: &Transaction) -> Result<(), String> {
        let named: BTreeSet<_> = self.named.union(&self.finishing).copied().collect();
        let claims: Vec<_> = named
            .iter()
            .map(|&number| self.layout.claims(&self.committed, number))
            .collect();
        let after = State {
            disk: self.state.disk.clone(),
            logged: done.images.clone(),
        };
        for (&block, logged) in &done.images {
            ensure!(block < self.layout.blocks, "an image outside the volume");
            let change = Change {
                guard: self,
                named: &named,
                claims: &claims,
                after: &after,
                old: self.committed.read(block),
                new: &logged.bytes,
            };
            change
                .check(block)
                .map_err(|error| format!("the image of block {block}: {error}"))?;
        }

        Ok(())
    }
}

/// One image of a transaction.
struct Change<'a> {
    guard: &'a Guard,
    named: &'a BTreeSet<u32>,
    claims: &'a [Claims],
    after: &'a State,
    old: &'a [u8],
    new: &'a [u8],
}

impl Change<'_> {
    fn check(&self, block: usize) -> Result<(), String> {
        match self.guard.fixed.get(&block) {
            Some(Fixed::Super) => self.superblock(),
            Some(Fixed::Descriptors) => self.descriptors(block),
            Some(&Fixed::BlockBitmap(group)) => self.block_bitmap(group),
            Some(&Fixed::InodeBitmap(group)) => self.inode_bitmap(group),
            Some(&Fixed::Table(first)) => self.table(first),
            Some(Fixed::OrphanFile) => self.orphans(block),
            Some(kind @ (Fixed::Spare | Fixed::Journal(_))) => Err(format!("it is {kind:?}")),
            None => {
                let owned = self.claims.iter().any(|claims| claims.has(block));
                ensure!(
                    owned || self.guard.is_free(block),
                    "it belongs to none of {:?}",
                    self.named
                );
                ensure!(
                    !self.guard.taken.contains_key(&block),
                    "a file took it since the last commit"
                );
                Ok(())
            }
        }
    }

    fn superblock(&self) -> Result<(), String> {
        let (_, at) = self.guard.layout.superblock_at();
        // Free counts, the state, features, the first orphan, and the checksum.
        let fields = [
            (0x0c, 8),
            (0x3a, 2),
            (0x60, 8),
            (0xe8, 4),
            (0x158, 4),
            (0x3fc, 4),
        ]
        .map(|(field, length)| (at + field, length));
        ensure!(only_in(self.old, self.new, &fields), "a wrong field");
        let [old, new] = [self.old, self.new].map(|block| &block[at..at + 1024]);
        let bits = |field| le32(old, field) ^ le32(new, field);
        ensure!(
            bits(0x60) & !0x4 == 0 && bits(0x64) & !0x1_0000 == 0,
            "another feature"
        );
        // The mark of an error can come, and never goes.
        let [was, is] = [old, new].map(|sb| le16(sb, 0x3a));
        ensure!(
            is & !2 == was & !2 && was & !is == 0,
            "the state {was} became {is}"
        );
        ensure!(
            crc(u32::MAX, &new[..0x3fc]) == le32(new, 0x3fc),
            "the checksum"
        );

        Ok(())
    }

    fn descriptors(&self, block: usize) -> Result<(), String> {
        let layout = &self.guard.layout;
        let first = (block - layout.first - 1) * layout.block / DESCRIPTOR;
        let rows = self
            .old
            .chunks(DESCRIPTOR)
            .zip(self.new.chunks(DESCRIPTOR))
            .enumerate();
        for (index, (old, new)) in rows.filter(|(_, (old, new))| old != new) {
            let group = first + index;
            ensure!(group < layout.groups, "a descriptor of no group");
            let fields = [(0x0c, 8), (0x18, 8), (0x2c, 6), (0x32, 2), (0x38, 4)];
            ensure!(only_in(old, new, &fields), "a wrong field of group {group}");
            let number = u32::try_from(group).unwrap();
            ensure!(
                layout.seed.descriptor(number, new) == Some(le16(new, 0x1e)),
                "the checksum of group {group}"
            );
        }

        Ok(())
    }

    fn block_bitmap(&self, group: usize) -> Result<(), String> {
        let Guard { layout, fixed, .. } = self.guard;
        let start = layout.first + group * layout.per_group;
        let raw = layout.descriptor(self.after, group);
        let sum = layout.seed.inode_bitmap(&self.new[..layout.per_group / 8]);
        ensure!(sum == split(&raw, [0x18, 0x38]), "the checksum");
        let raw = layout.descriptor(&self.guard.committed, group);
        let computed = le16(&raw, 0x12) & 2 != 0;
        for index in 0..layout.per_group {
            let block = start + index;
            let is_set = |bits: &[u8]| bits[index / 8] & (1 << (index % 8)) != 0;
            let old = if computed {
                block >= layout.blocks || fixed.contains_key(&block)
            } else {
                is_set(self.old)
            };
            let new = is_set(self.new);
            if old == new {
                continue;
            }
            ensure!(
                block < layout.blocks && !fixed.contains_key(&block),
                "the bit of block {block}, which is no block of a file"
            );
            ensure!(
                new || self.claims.iter().any(|claims| claims.has(block)),
                "block {block} became free, and belongs to none of {:?}",
                self.named
            );
        }

        Ok(())
    }

    fn inode_bitmap(&self, group: usize) -> Result<(), String> {
        let layout = &self.guard.layout;
        let count = layout.inodes_per_group as usize;
        let raw = layout.descriptor(self.after, group);
        let sum = layout.seed.inode_bitmap(&self.new[..count / 8]);
        ensure!(sum == split(&raw, [0x1a, 0x3a]), "the checksum");
        let raw = layout.descriptor(&self.guard.committed, group);
        let computed = le16(&raw, 0x12) & 1 != 0;
        for index in 0..count {
            let is_set = |bits: &[u8]| bits[index / 8] & (1 << (index % 8)) != 0;
            let old = !computed && is_set(self.old);
            if old == is_set(self.new) {
                continue;
            }
            let number = u32::try_from(group * count + index + 1).unwrap();
            ensure!(
                self.named.contains(&number) && number >= layout.first_inode,
                "the bit of inode {number}, which no operation named"
            );
        }

        Ok(())
    }

    fn table(&self, first: u32) -> Result<(), String> {
        let layout = &self.guard.layout;
        let records = self.old.chunks(RECORD).zip(self.new.chunks(RECORD));
        for (number, (old, new)) in (first..).zip(records) {
            if old == new {
                continue;
            }
            let extra = le16(new, 0x80);
            let sum = layout.inode_seed(number, new).record(new, extra);
            ensure!(
                sum == Some(split(new, [0x7c, 0x82])),
                "the checksum of inode {number}"
            );
            // On the list, the inode before one that leaves names the next one.
            let before = layout.orphan_file.is_none()
                && only_in(old, new, &[(0x14, 4), (0x7c, 2), (0x82, 2)])
                && layout.orphans(&self.guard.committed).contains(&number);
            ensure!(
                self.named.contains(&number) || before,
                "inode {number} changed, and no operation named it"
            );
        }

        Ok(())
    }

    fn orphans(&self, block: usize) -> Result<(), String> {
        let Guard {
            layout, committed, ..
        } = self.guard;
        let tail = self.old.len() - 8;
        ensure!(
            self.old[tail..tail + 4] == self.new[tail..tail + 4],
            "the magic"
        );
        ensure!(
            layout.orphan_sum(committed, (block, self.new)) == le32(self.new, tail + 4),
            "the checksum"
        );
        for (old, new) in orphan_entries(self.old).zip(orphan_entries(self.new)) {
            ensure!(
                old == new
                    || [old, new]
                        .iter()
                        .all(|inode| *inode == 0 || self.named.contains(inode)),
                "{old} became {new}"
            );
        }

        Ok(())
    }
}

/// The device that a volume gets. The test keeps the guard.
#[derive(Clone)]
pub(crate) struct Device(pub(crate) Rc<RefCell<Guard>>);

impl BlockRead for Device {
    fn size(&self) -> u64 {
        let guard = self.0.borrow();

        (guard.state.disk.count * guard.layout.block) as u64
    }

    fn read(&mut self, offset: u64, output: &mut [u8]) -> Result<(), DeviceError> {
        self.0.borrow_mut().read(offset, output);

        Ok(())
    }
}

impl BlockWrite for Device {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
        self.0.borrow_mut().write(offset, data);

        Ok(())
    }

    fn flush(&mut self) -> Result<(), DeviceError> {
        self.0.borrow_mut().flush();

        Ok(())
    }

    fn writes_lost(&self) -> bool {
        false
    }

    fn persistence(&self) -> Persistence {
        Persistence::Flush
    }
}
