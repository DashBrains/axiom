//! The mutating half of the FAT32 volume: file contents, directories, and
//! the write ordering that keeps an interrupted operation recoverable.
//!
//! - **Write-through:** every change is sent to the disk before the
//!   operation returns: metadata through the sector cache, file data
//!   directly. Durability comes from `sync`, which flushes the device.
//! - **The clean flag:** FAT entry 1's clean-shutdown bit is cleared (and
//!   flushed) before the first change after a sync, and set again by
//!   `sync`. A volume found unclean at mount is read-only (`lib.rs`).
//! - **Order:** an extension takes the free clusters, links them to the
//!   chain's end (or to the entry of an empty file), zeroes any gap,
//!   writes the data, and writes the entry's size last. A new directory
//!   cluster is zeroed before anything references it. A name is committed
//!   by its short entry, written after its long-name entries; deletion
//!   marks the entry before freeing clusters. A crash can then leave lost
//!   clusters, a chain longer than its file's size (refused as `Corrupted`
//!   by the reader), or a renamed file under both names, but never data
//!   reached through freed clusters (ADR 0018 lists every window).
//! - **Refusals:** anything that would need more clusters than are free is
//!   `NoSpace` before it changes anything. A corrupt chain is refused, not
//!   repaired. Renaming or removing an open node is `Busy`. A failed disk
//!   write or flush degrades the volume: further writes are `Io` until it
//!   is mounted again.

use alloc::vec::Vec;
use core::fmt;

use abi::AxiomError;
use abi::fs::MAX_NAME;
use vfs::{EntryName, NodeKind, Position};

use super::{
    ATTR_DIRECTORY, ATTR_LONG_NAME, CLEAN_SHUTDOWN, Contents, DELETED, Disk, ENTRY_SIZE, Entry,
    Fat32, Inner, LFN_LAST, LFN_MAX_ENTRIES, LFN_UNITS, MAX_DIRECTORY_BYTES, MAX_READ_SECTORS,
    Mode, Next, ROOT, RawEntry, SECTOR_SIZE, SLOTS_PER_SECTOR, VALIDATED, checksum, fat_slot,
    fat_word, fat_word_mut, load, slot_location, split_location, to_usize,
};

const END_OF_CHAIN: u32 = 0x0fff_ffff;
mod grow;
pub use grow::{Growth, GrowthStep, Resize};

const FREE: u32 = 0;
const ENTRY_MASK: u32 = 0x0fff_ffff;
const ATTR_ARCHIVE: u8 = 0x20;
/// 1980-01-01, the earliest DOS date: there is no wall clock.
const DOS_DATE: u16 = 0x0021;
const ZERO: [u8; SECTOR_SIZE] = [0; SECTOR_SIZE];
/// Bytes FAT forbids in names, besides control characters and `/`.
const FORBIDDEN: &[char] = &['"', '*', ':', '<', '>', '?', '\\', '|'];
/// Characters allowed in an 8.3 name besides `A-Z` and `0-9`.
const SHORT_SPECIALS: &[u8] = b"!#$%&'()-@^_`{}~";
/// Aliases tried for a long name (`NAME~1` to `NA~999`).
const MAX_ALIASES: u32 = 999;
/// Most directory levels followed when checking for a move into a subtree.
const MAX_DEPTH: usize = 64;
/// The `.` and `..` names of a directory's first two slots.
const DOT: [u8; 11] = *b".          ";
const DOT_DOT: [u8; 11] = *b"..         ";

/// Why a structural check failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    Io,
    OutOfMemory,
    Corrupted(&'static str),
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io => f.write_str("a read failed"),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::Corrupted(what) => write!(f, "corrupted: {what}"),
        }
    }
}

impl core::error::Error for CheckError {}

/// What a structural check found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub files: u32,
    pub directories: u32,
    pub used_clusters: u32,
    pub free_clusters: u32,
    /// Allocated in the FAT but reachable from no entry (harmless leftovers
    /// of an interrupted operation).
    pub lost_clusters: u32,
    /// The FAT's clean-shutdown flag.
    pub clean: bool,
}

impl From<AxiomError> for CheckError {
    fn from(error: AxiomError) -> Self {
        match error {
            AxiomError::Io => Self::Io,
            AxiomError::OutOfMemory => Self::OutOfMemory,
            AxiomError::InvalidHandle
            | AxiomError::AccessDenied
            | AxiomError::Busy
            | AxiomError::InvalidArgument
            | AxiomError::WrongKind
            | AxiomError::NotFound
            | AxiomError::AlreadyExists
            | AxiomError::NotDirectory
            | AxiomError::IsDirectory
            | AxiomError::NotEmpty
            | AxiomError::NoSpace
            | AxiomError::InvalidPath
            | AxiomError::Unsupported
            | AxiomError::InvalidImage
            | AxiomError::Corrupted
            | AxiomError::PeerClosed
            | AxiomError::TimedOut
            | AxiomError::Unavailable
            | AxiomError::AbiMismatch
            | AxiomError::BufferTooSmall
            | AxiomError::TransferBlocked
            | AxiomError::TooManyCalls
            | AxiomError::OutcomeUnknown
            | AxiomError::PageUnavailable => Self::Corrupted("unreadable metadata"),
        }
    }
}

/// Whether FAT can store `name` (already a valid VFS name).
fn storable(name: &str) -> bool {
    vfs::path::is_valid_name(name)
        && !name.contains(FORBIDDEN)
        && !name.starts_with(' ')
        && !name.ends_with(['.', ' '])
}

fn short_char(byte: u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit() || SHORT_SPECIALS.contains(&byte)
}

/// `name` split at its last dot into base and extension, if it has one.
fn split_extension(name: &str) -> (&[u8], Option<&[u8]>) {
    match name.rsplit_once('.') {
        Some((base, extension)) => (base.as_bytes(), Some(extension.as_bytes())),
        None => (name.as_bytes(), None),
    }
}

/// `name` as an 8.3 name, ignoring case, if it is one.
fn as_short(name: &str) -> Option<[u8; 11]> {
    let (base, extension) = split_extension(name);
    let ext = extension.unwrap_or(&[]);
    let fits = !base.is_empty() && base.len() <= 8 && ext.len() <= 3 && extension != Some(&[]);
    if !fits {
        return None;
    }

    let all_short_chars = base
        .iter()
        .chain(ext)
        .all(|&b| short_char(b.to_ascii_uppercase()));
    if !all_short_chars {
        return None;
    }

    let mut short = [b' '; 11];
    for (slot, &byte) in short.iter_mut().zip(base) {
        *slot = byte.to_ascii_uppercase();
    }
    for (slot, &byte) in short[8..].iter_mut().zip(ext) {
        *slot = byte.to_ascii_uppercase();
    }
    Some(short)
}

/// Copies `part` into `out` upper-cased, without spaces and dots and with
/// characters an 8.3 name cannot hold replaced by `_`, up to `out.len()`
/// characters; returns how many.
fn copy_alias_chars(part: &[u8], out: &mut [u8]) -> usize {
    let mut len = 0;
    for &byte in part.iter().filter(|&&b| b != b' ' && b != b'.') {
        let Some(slot) = out.get_mut(len) else {
            break;
        };
        let upper = byte.to_ascii_uppercase();
        *slot = if short_char(upper) { upper } else { b'_' };
        len += 1;
    }
    len
}

/// The basis for an alias: up to 8 base and 3 extension characters.
struct AliasBasis {
    base: [u8; 8],
    base_len: usize,
    ext: [u8; 3],
    ext_len: usize,
}

impl AliasBasis {
    fn new(name: &str) -> Self {
        // A leading dot does not start an extension.
        let (base, ext) = match name.rsplit_once('.') {
            Some((base, extension)) if !base.is_empty() => (base.as_bytes(), extension.as_bytes()),
            Some(_) | None => (name.as_bytes(), &[][..]),
        };

        let mut out_base = [b'_'; 8];
        let base_len = copy_alias_chars(base, &mut out_base);
        let mut out_ext = [b' '; 3];
        let ext_len = copy_alias_chars(ext, &mut out_ext);
        Self {
            base: out_base,
            base_len: base_len.max(1),
            ext: out_ext,
            ext_len,
        }
    }

    /// Alias number `n`: `BASE~n.EXT`.
    fn alias(&self, n: u32) -> [u8; 11] {
        let mut digits = [0u8; 10];
        let mut count = 0;
        let mut value = n;
        while value > 0 || count == 0 {
            let digit = (value % 10).to_le_bytes()[0];
            if let Some(slot) = digits.get_mut(count) {
                *slot = b'0' + digit;
            }
            value /= 10;
            count += 1;
        }

        let keep = self.base_len.min(8 - 1 - count);
        let name_part = self.base.iter().take(keep).copied();
        let number_part = digits.iter().take(count).rev().copied();
        let mut short = [b' '; 11];
        for (slot, byte) in short
            .iter_mut()
            .zip(name_part.chain(*b"~").chain(number_part))
        {
            *slot = byte;
        }
        for (slot, &byte) in short[8..]
            .iter_mut()
            .zip(self.ext.iter().take(self.ext_len))
        {
            *slot = byte;
        }
        short
    }
}

impl RawEntry {
    /// A short entry named `name`, dated at the FAT epoch.
    fn short(name: &[u8; 11], attr: u8, contents: Contents) -> Self {
        let mut raw = Self([0; ENTRY_SIZE]);
        raw.0[..11].copy_from_slice(name);
        raw.0[11] = attr;
        let date = DOS_DATE.to_le_bytes();
        raw.0[16..18].copy_from_slice(&date);
        raw.0[18..20].copy_from_slice(&date);
        raw.0[24..26].copy_from_slice(&date);
        raw.set_first_cluster(contents.first_cluster);
        raw.set_size(contents.size);
        raw
    }

    /// The long-name entry with `ordinal` (1-based) of `units`.
    fn long(units: &[u16], ordinal: u8, sum: u8) -> Self {
        let last = usize::from(ordinal) == units.len().div_ceil(LFN_UNITS);
        let mut raw = Self([0; ENTRY_SIZE]);
        raw.0[0] = ordinal | if last { LFN_LAST } else { 0 };
        raw.0[11] = ATTR_LONG_NAME;
        raw.0[13] = sum;

        let base = usize::from(ordinal.saturating_sub(1)) * LFN_UNITS;
        let mut name_units = [0xffff; LFN_UNITS];
        for (index, unit) in name_units.iter_mut().enumerate() {
            *unit = match units.get(base + index) {
                Some(&unit) => unit,
                None if base + index == units.len() => 0x0000,
                None => 0xffff,
            };
        }
        raw.set_name_units(name_units);
        raw
    }
}

/// Where a new entry goes, and what it holds.
struct NewEntry<'a> {
    dir_start: u32,
    name: &'a str,
    attr: u8,
    contents: Contents,
}

/// Where a new name must be unique: the directory starting at `start`,
/// apart from the entry at `ignore` (one the new name replaces).
#[derive(Clone, Copy)]
struct NameScope {
    start: u32,
    ignore: Option<u64>,
}

/// A byte position in the chain starting at cluster `first`.
#[derive(Clone, Copy)]
struct ChainPosition {
    first: u32,
    offset: u64,
}

/// An entry's move: the directory it leaves and where it goes.
struct Move<'a> {
    /// The first cluster of the directory the entry leaves.
    from_start: u32,
    to_dir: u64,
    /// The first cluster of the directory it goes to.
    to_start: u32,
    to_name: &'a str,
}

/// A directory entry found by the structural check.
struct Child {
    cluster: u32,
    size: u32,
    is_directory: bool,
}

/// Locations of the long-name entries in front of a short entry, in disk order.
struct LfnSlots {
    locations: [u64; LFN_MAX_ENTRIES],
    count: usize,
}

impl LfnSlots {
    const EMPTY: Self = Self {
        locations: [0; LFN_MAX_ENTRIES],
        count: 0,
    };

    fn copy_from(&mut self, slots: &[u64]) {
        self.count = slots.len().min(self.locations.len());
        if let (Some(dest), Some(src)) = (
            self.locations.get_mut(..self.count),
            slots.get(..self.count),
        ) {
            dest.copy_from_slice(src);
        }
    }

    fn as_slice(&self) -> &[u64] {
        self.locations.get(..self.count).unwrap_or(&[])
    }
}

/// Parameters for looking up an entry that will be deleted.
struct DeleteLookup<'a> {
    start: u32,
    name: &'a str,
    exact: Option<&'a str>,
}

/// An entry and its long-name slots, borrowed by rename helpers.
#[derive(Clone, Copy)]
struct Deletable<'a> {
    entry: &'a Entry,
    lfn: &'a LfnSlots,
}

/// The clusters a structural check has visited, as a bitmap.
struct ClusterSet(Vec<u64>);

impl ClusterSet {
    fn new(clusters: u32) -> Result<Self, CheckError> {
        let words = (clusters as usize + 2).div_ceil(64);
        let mut bits = Vec::new();
        bits.try_reserve_exact(words)
            .map_err(|_| CheckError::OutOfMemory)?;
        bits.resize(words, 0);
        Ok(Self(bits))
    }

    fn word(&self, cluster: u32) -> Option<&u64> {
        self.0.get(cluster as usize / 64)
    }

    fn contains(&self, cluster: u32) -> bool {
        self.word(cluster)
            .is_some_and(|word| word & (1 << (cluster % 64)) != 0)
    }

    /// Adds `cluster`; whether it was new.
    fn insert(&mut self, cluster: u32) -> Result<bool, CheckError> {
        let word = self
            .0
            .get_mut(cluster as usize / 64)
            .ok_or(CheckError::Corrupted("a chain leaves the data area"))?;
        let bit = 1 << (cluster % 64);
        let new = *word & bit == 0;
        *word |= bit;
        Ok(new)
    }
}

impl<D: Disk> Fat32<D> {
    /// FAT entry `cluster` with its reserved high bits.
    pub(crate) fn raw_fat(&self, cluster: u32) -> Result<u32, AxiomError> {
        let (sector, index) = fat_slot(cluster);
        let sector = u64::from(self.geometry.fat_start) + sector;
        self.with_sector(sector, |bytes| fat_word(bytes, index))?
            .ok_or(AxiomError::Corrupted)
    }

    /// Applies `f` to a cached sector and writes it through. If `f` fails,
    /// nothing is written.
    fn modify_sector(
        &self,
        sector: u64,
        f: impl FnOnce(&mut [u8; SECTOR_SIZE]) -> Result<(), AxiomError>,
    ) -> Result<(), AxiomError> {
        if sector >= u64::from(self.geometry.total_sectors) {
            return Err(AxiomError::Corrupted);
        }

        let mut inner = self.inner.borrow_mut();
        let slot = load(&mut inner, sector)?;
        let Inner {
            disk,
            cache,
            requests,
            degraded,
            written,
            ..
        } = &mut *inner;
        let line = cache.lines.get_mut(slot).ok_or(AxiomError::OutOfMemory)?;

        f(&mut line.data)?;
        *requests += 1;
        if let Err(error) = disk.write(sector, &line.data) {
            // The disk's copy is unknown now: forget ours, refuse more.
            line.sector = u64::MAX;
            *degraded = true;
            return Err(error);
        }
        *written += 1;

        Ok(())
    }

    /// Applies `f` to the directory slot at `location` and writes its
    /// sector through.
    fn modify_slot(&self, location: u64, f: impl FnOnce(&mut RawEntry)) -> Result<(), AxiomError> {
        let (sector, slot) = split_location(location);
        self.modify_sector(sector, |bytes| {
            let target = bytes
                .as_chunks_mut::<ENTRY_SIZE>()
                .0
                .get_mut(slot)
                .ok_or(AxiomError::Corrupted)?;
            let mut raw = RawEntry(*target);
            f(&mut raw);
            *target = raw.0;
            Ok(())
        })
    }

    /// Writes whole sectors directly (file data), dropping cached copies.
    fn write_sectors(&self, first: u64, data: &[u8]) -> Result<(), AxiomError> {
        let count = (data.len() / SECTOR_SIZE) as u64;
        if first
            .checked_add(count)
            .is_none_or(|end| end > u64::from(self.geometry.total_sectors))
        {
            return Err(AxiomError::Corrupted);
        }

        let mut inner = self.inner.borrow_mut();
        for line in &mut inner.cache.lines {
            if (first..first + count).contains(&line.sector) {
                line.sector = u64::MAX;
            }
        }

        for (index, chunk) in data.chunks(MAX_READ_SECTORS * SECTOR_SIZE).enumerate() {
            inner.requests += 1;
            let sector = first + (index * MAX_READ_SECTORS) as u64;
            if let Err(error) = inner.disk.write(sector, chunk) {
                inner.degraded = true;
                return Err(error);
            }
            inner.written += 1;
        }
        Ok(())
    }

    fn read_sector(&self, sector: u64, out: &mut [u8; SECTOR_SIZE]) -> Result<(), AxiomError> {
        if sector >= u64::from(self.geometry.total_sectors) {
            return Err(AxiomError::Corrupted);
        }
        let mut inner = self.inner.borrow_mut();
        inner.requests += 1;
        inner.disk.read(sector, out)
    }

    /// Writes the raw 32-bit FAT entry `cluster` in every FAT kept in use.
    fn set_fat_raw(&self, cluster: u32, value: impl Fn(u32) -> u32) -> Result<(), AxiomError> {
        let g = &self.geometry;
        let (sector_in_fat, index) = fat_slot(cluster);
        let copies = if g.mirrored { g.fats } else { 1 };

        for copy in 0..copies {
            let start = if g.mirrored {
                g.reserved + copy * g.fat_sectors
            } else {
                g.fat_start
            };
            let sector = u64::from(start) + sector_in_fat;
            self.modify_sector(sector, |bytes| {
                let word = fat_word_mut(bytes, index).ok_or(AxiomError::Corrupted)?;
                *word = value(u32::from_le_bytes(*word)).to_le_bytes();
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Sets a cluster's entry, keeping the reserved high four bits.
    fn set_fat(&self, cluster: u32, next: u32) -> Result<(), AxiomError> {
        self.set_fat_raw(cluster, |old| (old & !ENTRY_MASK) | (next & ENTRY_MASK))
    }

    fn flush_device(&self) -> Result<(), AxiomError> {
        let mut inner = self.inner.borrow_mut();
        inner.requests += 1;
        let result = inner.disk.flush();
        if result.is_err() {
            inner.degraded = true;
        }
        result
    }

    /// Whether the volume takes changes at all.
    ///
    /// # Errors
    ///
    /// `Unsupported` when mounted read-only, `Io` once a write failed. Every
    /// mutation checks this before anything else, so a refused one reads
    /// nothing.
    pub(crate) fn admit(&self) -> Result<(), AxiomError> {
        let inner = self.inner.borrow();
        if inner.mode != Mode::ReadWrite {
            return Err(AxiomError::Unsupported);
        }
        if inner.degraded {
            return Err(AxiomError::Io);
        }
        Ok(())
    }

    /// Runs one mutation. If it fails on the device or on corrupt
    /// metadata after it changed anything, it may have stopped half way:
    /// the volume is degraded, as after a failed write (V14). Failures
    /// before its first change (lookups, validation, space checks) and
    /// clean refusals leave it usable.
    ///
    /// # Errors
    ///
    /// Whatever `f` fails with, or the refusal of [`Fat32::admit`].
    pub(crate) fn mutate<R>(
        &self,
        f: impl FnOnce(&Self) -> Result<R, AxiomError>,
    ) -> Result<R, AxiomError> {
        self.mutate_chain(|fs| {
            let result = f(fs);
            let mut inner = fs.inner.borrow_mut();
            if inner.written != inner.op_start {
                inner.sync_deferred = false;
            }
            result
        })
    }

    fn mutate_chain<R>(
        &self,
        f: impl FnOnce(&Self) -> Result<R, AxiomError>,
    ) -> Result<R, AxiomError> {
        self.admit()?;
        {
            let mut inner = self.inner.borrow_mut();
            inner.op_start = inner.written;
        }

        let result = f(self);
        if let Err(AxiomError::Io | AxiomError::Corrupted) = result {
            let mut inner = self.inner.borrow_mut();
            if inner.written != inner.op_start {
                inner.degraded = true;
            }
        }
        result
    }

    /// Refuses all later changes and `sync` (V14).
    fn degrade(&self) {
        self.inner.borrow_mut().degraded = true;
    }

    /// Admits a change: writable, not degraded, and marked unclean on disk.
    fn begin(&self) -> Result<(), AxiomError> {
        self.admit()?;
        if self.inner.borrow().dirty {
            return Ok(());
        }

        self.set_fat_raw(1, |old| old & !CLEAN_SHUTDOWN)?;
        if let Some(fsinfo) = self.geometry.fsinfo {
            // The free count and next-free hint become unknown (all ones),
            // which every FAT implementation recomputes.
            self.modify_sector(u64::from(fsinfo), |bytes| {
                let valid = le32!(bytes, 0) == 0x4161_5252 && le32!(bytes, 484) == 0x6141_7272;
                if valid {
                    bytes[488..496].fill(0xff);
                }
                Ok(())
            })?;
        }
        self.flush_device()?;

        let mut inner = self.inner.borrow_mut();
        inner.dirty = true;
        // Marking the volume unclean is not a change of the mutation's own.
        inner.op_start = inner.written;
        Ok(())
    }

    /// Makes every change durable and marks the volume clean.
    ///
    /// # Errors
    ///
    /// `Io` if the device failed now or earlier: the volume is then never
    /// marked clean.
    pub fn sync(&self) -> Result<(), AxiomError> {
        let (mode, degraded, dirty) = {
            let inner = self.inner.borrow();
            (inner.mode, inner.degraded, inner.dirty)
        };
        // Clean and intact: every change was flushed by the sync that
        // cleared `dirty`.
        if mode != Mode::ReadWrite || (!dirty && !degraded) {
            return Ok(());
        }

        let flushed = self.flush_device();
        if degraded {
            // Never mark a volume clean after a failed write.
            return Err(AxiomError::Io);
        }
        flushed?;

        if self.inner.borrow().growths != 0 {
            self.inner.borrow_mut().sync_deferred = true;
            return Ok(());
        }
        if dirty {
            // One FAT copy can have the flag now and the other one not.
            self.set_fat_raw(1, |old| old | CLEAN_SHUTDOWN)
                .inspect_err(|_| self.degrade())?;
            self.flush_device()?;
            let mut inner = self.inner.borrow_mut();
            inner.dirty = false;
            inner.sync_deferred = false;
        }
        Ok(())
    }

    /// Chains changed: forget remembered positions and validations.
    fn chains_changed(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cursor = None;
        inner.validated = [u64::MAX; VALIDATED];
    }

    fn pin_version(&self, node: u64) -> Option<u64> {
        self.inner
            .borrow()
            .pins
            .iter()
            .find(|pin| pin.node == node)
            .map(|pin| pin.version)
    }

    fn file_changed(&self, node: u64) {
        if let Some(pin) = self
            .inner
            .borrow_mut()
            .pins
            .iter_mut()
            .find(|pin| pin.node == node)
        {
            pin.version = pin.version.wrapping_add(1);
        }
    }

    fn is_free(&self, cluster: u32) -> Result<bool, AxiomError> {
        Ok(self.raw_fat(cluster)? & ENTRY_MASK == FREE)
    }

    /// Every free cluster: counted once (one pass over the FAT), then kept
    /// by `take_free` and `free_chain`.
    ///
    /// # Errors
    ///
    /// `Io` or `Corrupted` if the FAT cannot be read.
    pub fn free_clusters(&self) -> Result<u32, AxiomError> {
        if let Some(free) = self.inner.borrow().free {
            return Ok(free);
        }
        let mut free = 0;
        for cluster in 2..self.geometry.clusters + 2 {
            if self.is_free(cluster)? {
                free += 1;
            }
        }
        self.inner.borrow_mut().free = Some(free);
        Ok(free)
    }

    /// Whether `count` clusters are free.
    fn have_free(&self, count: u64) -> Result<bool, AxiomError> {
        Ok(u64::from(self.free_clusters()?) >= count)
    }

    /// Records that one cluster was taken from the free count.
    fn record_taken(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.free = inner.free.map(|free| free.saturating_sub(1));
    }

    /// Records that one cluster was returned to the free count.
    fn record_freed(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.free = inner.free.map(|free| free.saturating_add(1));
    }

    /// Takes the next free cluster after the hint, marked end-of-chain.
    fn take_free(&self) -> Result<u32, AxiomError> {
        let clusters = self.geometry.clusters;
        let hint = self.inner.borrow().hint;

        for step in 0..clusters {
            let cluster = 2 + (hint.saturating_sub(2) + step) % clusters;
            if self.is_free(cluster)? {
                self.set_fat(cluster, END_OF_CHAIN)?;
                self.record_taken();
                self.inner.borrow_mut().hint = cluster + 1;
                return Ok(cluster);
            }
        }
        Err(AxiomError::NoSpace)
    }

    /// Allocates a linked chain of `count` clusters (referenced by nothing
    /// yet); returns its first cluster. Callers check the free count first.
    fn allocate_chain(&self, count: u64) -> Result<u32, AxiomError> {
        let first = self.take_free()?;
        let mut previous = first;
        for _ in 1..count {
            let next = self.take_free()?;
            self.set_fat(previous, next)?;
            previous = next;
        }
        Ok(first)
    }

    /// Frees a chain, bounded by the cluster count.
    fn free_chain(&self, start: u32) -> Result<(), AxiomError> {
        if !self.geometry.is_cluster(start) {
            return Err(AxiomError::Corrupted);
        }

        let mut cluster = start;
        for _ in 0..self.geometry.clusters {
            let next = self.fat_entry(cluster)?;
            self.set_fat(cluster, FREE)?;
            self.record_freed();
            match next {
                Next::End => return Ok(()),
                Next::Cluster(next) => cluster = next,
            }
        }
        Err(AxiomError::Corrupted)
    }

    fn zero_cluster(&self, cluster: u32) -> Result<(), AxiomError> {
        let first = self.geometry.cluster_sector(cluster);
        for sector in first..first + u64::from(self.geometry.sectors_per_cluster) {
            self.write_sectors(sector, &ZERO)?;
        }
        Ok(())
    }

    /// Writes `data` at `at` inside its chain, which already covers it.
    fn write_range(&self, at: ChainPosition, data: &[u8]) -> Result<(), AxiomError> {
        let cluster_bytes = self.geometry.cluster_bytes();
        let mut done = 0;
        while done < data.len() {
            let position = at.offset + done as u64;
            let cluster = self.cluster_at(at.first, position / cluster_bytes)?;
            let within = position % cluster_bytes;
            let sector = self.geometry.cluster_sector(cluster) + within / SECTOR_SIZE as u64;
            let skip = to_usize(within % SECTOR_SIZE as u64)?;
            let remaining = data.len() - done;

            if skip == 0 && remaining >= SECTOR_SIZE {
                let in_cluster = to_usize(cluster_bytes - within)? / SECTOR_SIZE;
                let whole = in_cluster.min(remaining / SECTOR_SIZE) * SECTOR_SIZE;
                let chunk = data
                    .get(done..done + whole)
                    .ok_or(AxiomError::InvalidArgument)?;
                self.write_sectors(sector, chunk)?;
                done += whole;
            } else {
                let piece = remaining.min(SECTOR_SIZE - skip);
                let source = data
                    .get(done..done + piece)
                    .ok_or(AxiomError::InvalidArgument)?;
                let mut bounce = [0u8; SECTOR_SIZE];
                self.read_sector(sector, &mut bounce)?;
                bounce
                    .get_mut(skip..skip + piece)
                    .ok_or(AxiomError::InvalidArgument)?
                    .copy_from_slice(source);
                self.write_sectors(sector, &bounce)?;
                done += piece;
            }
        }
        Ok(())
    }

    /// Zeroes `[at.offset, to)` inside the chain starting at `at.first`.
    fn zero_range(&self, at: ChainPosition, to: u64) -> Result<(), AxiomError> {
        let mut from = at.offset;
        while from < to {
            let piece = to_usize((to - from).min(SECTOR_SIZE as u64))?;
            let zeros = ZERO.get(..piece).ok_or(AxiomError::InvalidArgument)?;
            self.write_range(
                ChainPosition {
                    first: at.first,
                    offset: from,
                },
                zeros,
            )?;
            from += piece as u64;
        }
        Ok(())
    }

    /// Rewrites an entry's first cluster and size.
    fn update_entry(&self, location: u64, contents: Contents) -> Result<(), AxiomError> {
        self.modify_slot(location, |raw| {
            raw.set_first_cluster(contents.first_cluster);
            raw.set_size(contents.size);
        })
    }

    /// Makes the file's chain long enough for `size` bytes, linking new
    /// clusters at its end; returns its (possibly new) first cluster.
    fn ensure_clusters(&self, entry: &Entry, size: u64) -> Result<u32, AxiomError> {
        let cluster_bytes = self.geometry.cluster_bytes();
        let have = u64::from(entry.size).div_ceil(cluster_bytes);
        let need = size.div_ceil(cluster_bytes);
        if need <= have {
            return Ok(entry.first_cluster);
        }

        let extra = need - have;
        if !self.have_free(extra)? {
            return Err(AxiomError::NoSpace);
        }

        let added = self.allocate_chain(extra)?;
        let first = if have == 0 {
            // An empty file: the entry points at the new chain (size 0, so
            // the chain is not yet part of the file's contents).
            let contents = Contents {
                first_cluster: added,
                size: entry.size,
            };
            self.update_entry(entry.location, contents)?;
            added
        } else {
            let last = self.cluster_at(entry.first_cluster, have - 1)?;
            self.set_fat(last, added)?;
            entry.first_cluster
        };

        self.chains_changed();
        Ok(first)
    }

    /// Writes `data` at `at` in a file, extending it as needed.
    pub(crate) fn write_file(&self, at: Position, data: &[u8]) -> Result<usize, AxiomError> {
        let node = at.node.to_raw();
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        if data.is_empty() {
            return Ok(0);
        }
        self.validate_chain(node, &entry)?;
        let end = at
            .offset
            .checked_add(data.len() as u64)
            .ok_or(AxiomError::NoSpace)?;
        let end_size = u32::try_from(end).map_err(|_| AxiomError::NoSpace)?;

        self.begin()?;
        let old = u64::from(entry.size);
        if end > old {
            self.file_changed(node);
        }
        let first = self.ensure_clusters(&entry, end.max(old))?;
        if at.offset > old {
            // Bytes between the old end and the write read as zero.
            self.zero_range(ChainPosition { first, offset: old }, at.offset)?;
        }
        self.write_range(
            ChainPosition {
                first,
                offset: at.offset,
            },
            data,
        )?;
        if end > old {
            let contents = Contents {
                first_cluster: first,
                size: end_size,
            };
            self.update_entry(node, contents)?;
        }

        Ok(data.len())
    }

    pub(crate) fn truncate_file(&self, node: u64, size: u64) -> Result<(), AxiomError> {
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        let new_size = u32::try_from(size).map_err(|_| AxiomError::NoSpace)?;
        self.validate_chain(node, &entry)?;
        let old = u64::from(entry.size);
        if size == old {
            return Ok(());
        }

        self.begin()?;
        self.file_changed(node);
        if size > old {
            let first = self.ensure_clusters(&entry, size)?;
            self.zero_range(ChainPosition { first, offset: old }, size)?;
            let contents = Contents {
                first_cluster: first,
                size: new_size,
            };
            self.update_entry(node, contents)?;
        } else {
            self.shrink(&entry, new_size)?;
        }

        self.chains_changed();
        Ok(())
    }

    /// Cuts the file to `size` bytes: the entry's size first, then the end
    /// of the chain, then the clusters past it.
    fn shrink(&self, entry: &Entry, size: u32) -> Result<(), AxiomError> {
        let cluster_bytes = self.geometry.cluster_bytes();
        let need = u64::from(size).div_ceil(cluster_bytes);
        let have = u64::from(entry.size).div_ceil(cluster_bytes);

        if need == 0 {
            let empty = Contents {
                first_cluster: 0,
                size: 0,
            };
            self.update_entry(entry.location, empty)?;
            return self.free_chain(entry.first_cluster);
        }

        let shorter = Contents {
            first_cluster: entry.first_cluster,
            size,
        };
        self.update_entry(entry.location, shorter)?;
        if need < have {
            let last = self.cluster_at(entry.first_cluster, need - 1)?;
            let rest = self.fat_entry(last)?;
            self.set_fat(last, END_OF_CHAIN)?;
            if let Next::Cluster(rest) = rest {
                self.free_chain(rest)?;
            }
        }
        Ok(())
    }

    /// Calls `visit` with each raw slot of the directory starting at
    /// `start` (stopping when it returns `true`); returns the chain's last
    /// cluster and the slots seen. Bounded like `scan`.
    fn for_each_slot(
        &self,
        start: u32,
        mut visit: impl FnMut(u64, &RawEntry) -> bool,
    ) -> Result<(u32, u64), AxiomError> {
        if !self.geometry.is_cluster(start) {
            return Err(AxiomError::Corrupted);
        }

        let per_cluster = u64::from(self.geometry.sectors_per_cluster);
        let max_clusters = (MAX_DIRECTORY_BYTES / self.geometry.cluster_bytes()).max(1);
        let mut cluster = start;
        let mut seen = 0;
        for _ in 0..max_clusters {
            let first = self.geometry.cluster_sector(cluster);
            for sector in first..first + per_cluster {
                for slot in 0..SLOTS_PER_SECTOR {
                    let raw = self.read_slot(sector, slot)?;
                    seen += 1;
                    if visit(slot_location(sector, slot), &raw) {
                        return Ok((cluster, seen));
                    }
                }
            }

            match self.fat_entry(cluster)? {
                Next::Cluster(next) => cluster = next,
                Next::End => return Ok((cluster, seen)),
            }
        }
        Err(AxiomError::Corrupted)
    }

    /// The presented entry named `name` (ignoring ASCII case), if any.
    fn find(&self, start: u32, name: &str) -> Result<Option<Entry>, AxiomError> {
        let mut found = None;
        self.scan(start, |visited| {
            let hit = visited.name.eq_ignore_ascii_case(name.as_bytes());
            if hit {
                found = Some(visited.entry);
            }
            hit
        })?;
        Ok(found)
    }

    /// As [`Fat32::find`], also recording the entry's long-name slots in `lfn`
    /// and whether its exact name matches `lookup.exact` (if given).
    fn find_for_delete(
        &self,
        lookup: DeleteLookup<'_>,
        lfn: &mut LfnSlots,
    ) -> Result<Option<(Entry, bool)>, AxiomError> {
        let mut found = None;
        self.scan(lookup.start, |visited| {
            let hit = visited.name.eq_ignore_ascii_case(lookup.name.as_bytes());
            if hit {
                lfn.copy_from(visited.lfn);
                let exact_match = lookup
                    .exact
                    .is_some_and(|want| visited.name == want.as_bytes());
                found = Some((visited.entry, exact_match));
            }
            hit
        })?;
        Ok(found)
    }

    /// Whether any entry (presented or not) in `scope` uses the 8.3 name
    /// `short`.
    fn short_taken(&self, scope: NameScope, short: &[u8; 11]) -> Result<bool, AxiomError> {
        let mut taken = false;
        self.for_each_slot(scope.start, |location, raw| {
            if raw.first_byte() == 0 {
                return true;
            }
            let in_use = raw.first_byte() != DELETED && !raw.is_long_name();
            if in_use && Some(location) != scope.ignore && raw.short_name() == *short {
                taken = true;
            }
            taken
        })?;
        Ok(taken)
    }

    /// Fills `out` with consecutive free slots, growing the directory by a
    /// zeroed cluster if needed (up to `MAX_DIRECTORY_BYTES`).
    fn find_slots(&self, start: u32, out: &mut [u64]) -> Result<(), AxiomError> {
        let need = out.len();
        if need == 0 || need > LFN_MAX_ENTRIES + 1 {
            return Err(AxiomError::InvalidPath);
        }

        let mut count = 0;
        let (last, seen) = self.for_each_slot(start, |location, raw| {
            if matches!(raw.first_byte(), 0 | DELETED) {
                if let Some(slot) = out.get_mut(count) {
                    *slot = location;
                    count += 1;
                }
            } else {
                count = 0;
            }
            count == need
        })?;
        if count == need {
            return Ok(());
        }

        // Grow: the run may continue from the old end into the new cluster.
        let per_cluster = u64::from(self.geometry.sectors_per_cluster) * SLOTS_PER_SECTOR as u64;
        if (seen + per_cluster) * ENTRY_SIZE as u64 > MAX_DIRECTORY_BYTES {
            return Err(AxiomError::NoSpace);
        }
        if !self.have_free(1)? {
            return Err(AxiomError::NoSpace);
        }

        let added = self.take_free()?;
        self.zero_cluster(added)?;
        self.set_fat(last, added)?;
        self.chains_changed();

        let first = self.geometry.cluster_sector(added);
        let mut slot = 0;
        while count < need {
            let sector = first + (slot / SLOTS_PER_SECTOR) as u64;
            let Some(target) = out.get_mut(count) else {
                return Err(AxiomError::InvalidPath);
            };
            *target = slot_location(sector, slot % SLOTS_PER_SECTOR);
            count += 1;
            slot += 1;
        }

        Ok(())
    }

    fn write_slot(&self, location: u64, raw: &RawEntry) -> Result<(), AxiomError> {
        self.modify_slot(location, |target| *target = *raw)
    }

    /// The 8.3 name a new entry gets, and whether it also needs long-name
    /// entries (to keep its exact case or because it is not an 8.3 name).
    fn choose_short_name(
        &self,
        scope: NameScope,
        name: &str,
    ) -> Result<([u8; 11], bool), AxiomError> {
        if let Some(short) = as_short(name)
            && !self.short_taken(scope, &short)?
        {
            return Ok((short, name.bytes().any(|b| b.is_ascii_lowercase())));
        }

        let basis = AliasBasis::new(name);
        for n in 1..=MAX_ALIASES {
            let candidate = basis.alias(n);
            if !self.short_taken(scope, &candidate)? {
                return Ok((candidate, true));
            }
        }
        Err(AxiomError::NoSpace)
    }

    /// Adds the entry `new` to its directory (whose first cluster, storable
    /// name, and uniqueness were already checked before `begin`), with a long
    /// name when it is not an upper-case 8.3 name; returns the short entry's
    /// location. `ignore` is an entry the new one replaces (a rename of
    /// itself).
    fn add_entry(&self, new: &NewEntry, ignore: Option<u64>) -> Result<u64, AxiomError> {
        let start = new.dir_start;
        let scope = NameScope { start, ignore };
        let (short, needs_long) = self.choose_short_name(scope, new.name)?;
        let mut units = [0u16; MAX_NAME];
        let mut unit_count = 0;
        for unit in new.name.encode_utf16() {
            *units.get_mut(unit_count).ok_or(AxiomError::InvalidPath)? = unit;
            unit_count += 1;
        }
        let name_units = units.get(..unit_count).ok_or(AxiomError::InvalidPath)?;
        let long_entries = if needs_long {
            unit_count.div_ceil(LFN_UNITS)
        } else {
            0
        };

        const MAX_NEW_SLOTS: usize = MAX_NAME.div_ceil(LFN_UNITS) + 1;
        let mut slots = [0u64; MAX_NEW_SLOTS];
        let needed = slots
            .get_mut(..long_entries + 1)
            .ok_or(AxiomError::InvalidPath)?;
        self.find_slots(start, needed)?;

        let sum = checksum(&short);
        let (long_slots, rest) = needed
            .split_at_checked(long_entries)
            .ok_or(AxiomError::InvalidPath)?;

        // The long-name entries come first, so the name appears with the
        // short entry's single sector write.
        for (index, &location) in long_slots.iter().enumerate() {
            let ordinal =
                u8::try_from(long_entries - index).map_err(|_| AxiomError::InvalidPath)?;
            let raw = RawEntry::long(name_units, ordinal, sum);
            self.write_slot(location, &raw)?;
        }
        let location = *rest.first().ok_or(AxiomError::Corrupted)?;
        let raw = RawEntry::short(&short, new.attr, new.contents);
        self.write_slot(location, &raw)?;

        Ok(location)
    }

    /// Marks an entry deleted: the short entry first (which removes the
    /// name), then its long-name entries.
    fn delete_entry(&self, location: u64, lfn: &LfnSlots) -> Result<(), AxiomError> {
        self.modify_slot(location, RawEntry::mark_deleted)?;

        for &lfn_location in lfn.as_slice() {
            self.modify_slot(lfn_location, RawEntry::mark_deleted)?;
        }
        Ok(())
    }

    pub(crate) fn create_file(&self, dir: u64, name: &str) -> Result<u64, AxiomError> {
        let start = self.directory(dir)?;
        if !storable(name) {
            return Err(AxiomError::InvalidPath);
        }
        if self.find(start, name)?.is_some() {
            return Err(AxiomError::AlreadyExists);
        }

        self.begin()?;
        let new = NewEntry {
            dir_start: start,
            name,
            attr: ATTR_ARCHIVE,
            contents: Contents {
                first_cluster: 0,
                size: 0,
            },
        };
        self.add_entry(&new, None)
    }

    pub(crate) fn make_directory(&self, dir: u64, name: &str) -> Result<u64, AxiomError> {
        let start = self.directory(dir)?;
        if !storable(name) {
            return Err(AxiomError::InvalidPath);
        }
        if self.find(start, name)?.is_some() {
            return Err(AxiomError::AlreadyExists);
        }

        self.begin()?;
        if !self.have_free(1)? {
            return Err(AxiomError::NoSpace);
        }

        let cluster = self.take_free()?;
        self.zero_cluster(cluster)?;
        let parent = if dir == ROOT { 0 } else { start };
        let first = self.geometry.cluster_sector(cluster);
        let dot_contents = Contents {
            first_cluster: cluster,
            size: 0,
        };
        let dot_dot_contents = Contents {
            first_cluster: parent,
            size: 0,
        };
        let dot = RawEntry::short(&DOT, ATTR_DIRECTORY, dot_contents);
        let dot_dot = RawEntry::short(&DOT_DOT, ATTR_DIRECTORY, dot_dot_contents);
        self.modify_sector(first, |bytes| {
            bytes[..ENTRY_SIZE].copy_from_slice(&dot.0);
            bytes[ENTRY_SIZE..2 * ENTRY_SIZE].copy_from_slice(&dot_dot.0);
            Ok(())
        })?;

        // On a damaged volume the cleared cluster can be one that a directory
        // above still uses, so the way to this directory may be gone. It was there
        // before the change.
        let parent_start = self.directory(dir).map_err(|error| {
            if error == AxiomError::Io {
                error
            } else {
                AxiomError::Corrupted
            }
        });
        let added = parent_start.and_then(|dir_start| {
            let new = NewEntry {
                dir_start,
                name,
                attr: ATTR_DIRECTORY,
                contents: Contents {
                    first_cluster: cluster,
                    size: 0,
                },
            };
            self.add_entry(&new, None)
        });
        match added {
            Ok(location) => {
                self.chains_changed();
                Ok(location)
            }
            Err(error) => {
                // Give the unreferenced cluster back. If that fails, it stays lost.
                match self.set_fat(cluster, FREE) {
                    Ok(()) => self.record_freed(),
                    Err(_) => self.degrade(),
                }
                Err(error)
            }
        }
    }

    /// Whether a directory holds anything besides `.`, `..`, and deleted
    /// or long-name slots.
    fn directory_empty(&self, start: u32) -> Result<bool, AxiomError> {
        let mut empty = true;
        self.for_each_slot(start, |_, raw| {
            if raw.first_byte() == 0 {
                return true;
            }
            let used = raw.first_byte() != DELETED
                && raw.first_byte() != b'.'
                && !raw.is_long_name()
                && !raw.is_volume_label();
            if used {
                empty = false;
            }
            !empty
        })?;
        Ok(empty)
    }

    /// `unlink` (`kind` File) or `rmdir` (`kind` Directory).
    pub(crate) fn remove(&self, at: EntryName<'_>, kind: NodeKind) -> Result<(), AxiomError> {
        let start = self.directory(at.dir.to_raw())?;
        let mut lfn = LfnSlots::EMPTY;
        let lookup = DeleteLookup {
            start,
            name: at.name,
            exact: None,
        };
        let (entry, _) = self
            .find_for_delete(lookup, &mut lfn)?
            .ok_or(AxiomError::NotFound)?;
        match (entry.kind, kind) {
            (NodeKind::Directory, NodeKind::File) => return Err(AxiomError::IsDirectory),
            (NodeKind::File, NodeKind::Directory) => return Err(AxiomError::NotDirectory),
            (NodeKind::File, NodeKind::File) | (NodeKind::Directory, NodeKind::Directory) => {}
        }
        if self.pinned(entry.location) {
            return Err(AxiomError::Busy);
        }

        let owns_chain = match kind {
            NodeKind::File => {
                self.validate_chain(entry.location, &entry)?;
                entry.size > 0
            }
            NodeKind::Directory => {
                let own = self.directory(entry.location)?;
                if !self.directory_empty(own)? {
                    return Err(AxiomError::NotEmpty);
                }
                true
            }
        };

        self.begin()?;
        self.delete_entry(entry.location, &lfn)?;
        if owns_chain {
            self.free_chain(entry.first_cluster)?;
        }

        self.chains_changed();
        Ok(())
    }

    /// The `..` entry of a directory: its slot in the directory's first
    /// sector and the parent cluster it names. `fatfs` puts long-name
    /// entries before `.` and `..`, so it is found by name, not position.
    fn dot_dot(&self, start: u32) -> Result<Option<(usize, u32)>, AxiomError> {
        let sector = self.geometry.cluster_sector(start);
        self.with_sector(sector, |bytes| {
            bytes
                .as_chunks::<ENTRY_SIZE>()
                .0
                .iter()
                .map(|raw| RawEntry(*raw))
                .enumerate()
                .take_while(|(_, raw)| raw.first_byte() != 0)
                .find(|(_, raw)| raw.short_name() == DOT_DOT && !raw.is_long_name())
                .map(|(slot, raw)| (slot, raw.first_cluster()))
        })
    }

    /// Whether the directory starting at `start` is `ancestor` or beneath
    /// it, following `..` entries.
    fn within(&self, start: u32, ancestor: u32) -> Result<bool, AxiomError> {
        let mut cluster = start;
        for _ in 0..MAX_DEPTH {
            if cluster == ancestor {
                return Ok(true);
            }
            if cluster == self.geometry.root_cluster {
                return Ok(false);
            }
            match self.dot_dot(cluster)?.map(|(_, parent)| parent) {
                Some(0) => return Ok(false),
                Some(parent) if self.geometry.is_cluster(parent) => cluster = parent,
                _ => return Err(AxiomError::Corrupted),
            }
        }
        Err(AxiomError::Corrupted)
    }

    pub(crate) fn move_entry(
        &self,
        from: EntryName<'_>,
        to: EntryName<'_>,
    ) -> Result<(), AxiomError> {
        let from_start = self.directory(from.dir.to_raw())?;
        let route = Move {
            from_start,
            to_dir: to.dir.to_raw(),
            to_start: self.directory(to.dir.to_raw())?,
            to_name: to.name,
        };
        let mut source_lfn = LfnSlots::EMPTY;
        let lookup = DeleteLookup {
            start: from_start,
            name: from.name,
            exact: Some(to.name),
        };
        let (source, same_case) = self
            .find_for_delete(lookup, &mut source_lfn)?
            .ok_or(AxiomError::NotFound)?;
        if !storable(to.name) {
            return Err(AxiomError::InvalidPath);
        }
        if self.pinned(source.location) {
            return Err(AxiomError::Busy);
        }
        if source.kind == NodeKind::File {
            self.validate_chain(source.location, &source)?;
        }

        let deletable = Deletable {
            entry: &source,
            lfn: &source_lfn,
        };
        match self.find(route.to_start, to.name)? {
            Some(target) if target.location == source.location => {
                if same_case {
                    return Ok(());
                }
                self.rename_in_place(&route, deletable)?;
            }
            Some(target) => self.replace_file(deletable, &target)?,
            None => self.relocate(&route, deletable)?,
        }

        self.chains_changed();
        Ok(())
    }

    /// A change of case: writes the new name, then drops the old.
    fn rename_in_place(&self, route: &Move, source: Deletable<'_>) -> Result<(), AxiomError> {
        self.begin()?;
        let new = NewEntry {
            dir_start: route.to_start,
            name: route.to_name,
            attr: source.entry.attr,
            contents: source.entry.contents(),
        };
        self.add_entry(&new, Some(source.entry.location))?;
        self.delete_entry(source.entry.location, source.lfn)
    }

    /// Renames a file onto an existing file: the target name switches to
    /// the source's contents in one sector write, then the source name and
    /// the old contents go.
    fn replace_file(&self, source: Deletable<'_>, target: &Entry) -> Result<(), AxiomError> {
        match (source.entry.kind, target.kind) {
            (NodeKind::File, NodeKind::File) => {}
            (NodeKind::File, NodeKind::Directory) => return Err(AxiomError::IsDirectory),
            (NodeKind::Directory, NodeKind::File | NodeKind::Directory) => {
                return Err(AxiomError::AlreadyExists);
            }
        }
        if self.pinned(target.location) {
            return Err(AxiomError::Busy);
        }
        self.validate_chain(target.location, target)?;

        self.begin()?;
        self.update_entry(target.location, source.entry.contents())?;
        self.delete_entry(source.entry.location, source.lfn)?;
        if target.size > 0 {
            self.free_chain(target.first_cluster)?;
        }
        Ok(())
    }

    /// Renames to a name that is free: adds the new entry, then deletes the
    /// old, and a moved directory's `..` is updated last.
    fn relocate(&self, route: &Move, source: Deletable<'_>) -> Result<(), AxiomError> {
        let moves_directory =
            source.entry.kind == NodeKind::Directory && route.from_start != route.to_start;
        if moves_directory && self.within(route.to_start, source.entry.first_cluster)? {
            return Err(AxiomError::InvalidArgument);
        }
        let dot_dot_slot = if moves_directory {
            let (slot, _) = self
                .dot_dot(source.entry.first_cluster)?
                .ok_or(AxiomError::Corrupted)?;
            Some(slot)
        } else {
            None
        };

        self.begin()?;
        let new = NewEntry {
            dir_start: route.to_start,
            name: route.to_name,
            attr: source.entry.attr,
            contents: source.entry.contents(),
        };
        self.add_entry(&new, None)?;
        self.delete_entry(source.entry.location, source.lfn)?;

        let Some(slot) = dot_dot_slot else {
            return Ok(());
        };
        let parent = if route.to_dir == ROOT {
            0
        } else {
            route.to_start
        };
        let sector = self.geometry.cluster_sector(source.entry.first_cluster);
        self.modify_slot(slot_location(sector, slot), |raw| {
            raw.set_first_cluster(parent);
        })
    }

    /// Verifies the whole volume: every chain matches its entry, no cluster
    /// belongs to two chains, every allocated cluster is reachable (or
    /// counted lost), `.`/`..` point where they should, and the FAT copies
    /// agree. For tests and host tools; allocates a bitmap.
    ///
    /// # Errors
    ///
    /// A [`CheckError`] naming the first inconsistency, `Io` if the volume
    /// cannot be read, or `OutOfMemory` if the bitmap cannot be reserved.
    pub fn check(&self) -> Result<Report, CheckError> {
        let g = self.geometry;
        let mut seen = ClusterSet::new(g.clusters)?;
        let mut report = Report::default();

        self.mark_chain(&mut seen, g.root_cluster)?;
        let mut pending: Vec<(u32, u32)> = Vec::new();
        pending.push((g.root_cluster, 0));
        while let Some((dir, parent)) = pending.pop() {
            let is_root = dir == g.root_cluster;
            for child in self.checked_children(dir, parent)? {
                if child.is_directory {
                    report.directories += 1;
                    self.mark_chain(&mut seen, child.cluster)?;
                    pending.push((child.cluster, if is_root { 0 } else { dir }));
                    continue;
                }

                report.files += 1;
                let needed = u64::from(child.size).div_ceil(g.cluster_bytes());
                if needed > 0 {
                    let count = self.mark_chain(&mut seen, child.cluster)?;
                    if count != needed {
                        return Err(CheckError::Corrupted(
                            "a chain does not match its file's size",
                        ));
                    }
                }
            }
        }

        for cluster in 2..g.clusters + 2 {
            let allocated = self.raw_fat(cluster)? & ENTRY_MASK != FREE;
            let reachable = seen.contains(cluster);
            match (allocated, reachable) {
                (true, true) => report.used_clusters += 1,
                (true, false) => report.lost_clusters += 1,
                (false, true | false) => report.free_clusters += 1,
            }
        }

        self.check_fat_copies()?;
        report.clean = self.raw_fat(1)? & CLEAN_SHUTDOWN != 0;
        Ok(report)
    }

    /// Marks the chain starting at `start` in the `seen` set, refusing a
    /// cluster already marked; returns the chain's length.
    fn mark_chain(&self, seen: &mut ClusterSet, start: u32) -> Result<u64, CheckError> {
        if !self.geometry.is_cluster(start) {
            return Err(CheckError::Corrupted(
                "a chain starts outside the data area",
            ));
        }

        let mut cluster = start;
        let mut count = 0u64;
        loop {
            if !seen.insert(cluster)? {
                return Err(CheckError::Corrupted("two chains share a cluster"));
            }
            count += 1;
            match self.fat_entry(cluster)? {
                Next::End => return Ok(count),
                Next::Cluster(next) => cluster = next,
            }
        }
    }

    /// The entries of directory `dir` other than `.` and `..`, after
    /// checking that those two point where they should. `parent` is the
    /// parent's cluster, or 0 for a child of the root.
    fn checked_children(&self, dir: u32, parent: u32) -> Result<Vec<Child>, CheckError> {
        let root_cluster = self.geometry.root_cluster;
        let is_root = dir == root_cluster;
        let mut problem = None;
        let mut children: Vec<Child> = Vec::new();

        self.for_each_slot(dir, |_, raw| {
            if raw.first_byte() == 0 {
                return true;
            }
            let skipped =
                raw.first_byte() == DELETED || raw.is_long_name() || raw.is_volume_label();
            if skipped {
                return false;
            }

            let cluster = raw.first_cluster();
            if raw.short_name() == DOT {
                if !is_root && cluster != dir {
                    problem = Some("a `.` entry points elsewhere");
                }
                return problem.is_some();
            }
            if raw.short_name() == DOT_DOT {
                // Children of the root hold 0, or (as `fatfs` writes) the
                // root cluster.
                let root_parent = parent == 0 && cluster == root_cluster;
                if !is_root && cluster != parent && !root_parent {
                    problem = Some("a `..` entry points elsewhere");
                }
                return problem.is_some();
            }

            children.push(Child {
                cluster,
                size: raw.size(),
                is_directory: raw.attr() & ATTR_DIRECTORY != 0,
            });
            false
        })?;

        match problem {
            Some(problem) => Err(CheckError::Corrupted(problem)),
            None => Ok(children),
        }
    }

    /// Fails if the FAT copies differ.
    fn check_fat_copies(&self) -> Result<(), CheckError> {
        let g = &self.geometry;
        if !(g.mirrored && g.fats == 2) {
            return Ok(());
        }

        let mut first = [0u8; SECTOR_SIZE];
        let mut second = [0u8; SECTOR_SIZE];
        for index in 0..g.fat_sectors {
            self.read_sector(u64::from(g.reserved + index), &mut first)?;
            self.read_sector(u64::from(g.reserved + g.fat_sectors + index), &mut second)?;
            if first != second {
                return Err(CheckError::Corrupted("the FAT copies differ"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn short_names_and_aliases() {
        assert_eq!(as_short("README.TXT"), Some(*b"README  TXT"));
        assert_eq!(as_short("hello.txt"), Some(*b"HELLO   TXT"));
        assert_eq!(as_short("NOEXT"), Some(*b"NOEXT      "));
        assert_eq!(as_short("toolongname.txt"), None);
        assert_eq!(as_short("a.text"), None);
        assert_eq!(as_short("two.dots.txt"), None);
        assert_eq!(as_short("sp ace.txt"), None);
        assert_eq!(as_short("trailing."), None);
        let basis = AliasBasis::new("My Long File.name.txt");
        assert_eq!(&basis.alias(1), b"MYLONG~1TXT");
        assert_eq!(&basis.alias(42), b"MYLON~42TXT");
        assert_eq!(&AliasBasis::new("ab+c.d").alias(3), b"AB_C~3  D  ");
        assert_eq!(&AliasBasis::new(".hidden").alias(1), b"HIDDEN~1   ");
        assert!(storable("hello.txt") && storable("Mixed Case.md"));
        assert!(!storable("a:b") && !storable("q?") && !storable("dot.") && !storable(" lead"));
    }

    #[test]
    fn long_entries_pad_after_the_terminator() {
        let units: Vec<u16> = "abc".encode_utf16().collect();
        let raw = RawEntry::long(&units, 1, 0x5a);
        assert_eq!(raw.first_byte(), 0x41);
        assert_eq!(raw.attr(), ATTR_LONG_NAME);
        assert_eq!(raw.lfn_checksum(), 0x5a);
        let name_units = raw.name_units();
        assert_eq!(name_units[0], u16::from(b'a'));
        assert_eq!(name_units[3], 0x0000, "terminator after the name");
        assert_eq!(name_units[4], 0xffff, "padding after it");
        assert_eq!(name_units[12], 0xffff);
    }
}
