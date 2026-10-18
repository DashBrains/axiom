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
//!   reached through freed clusters (`docs/adr/0018-*` lists every window).
//! - **Refusals:** anything that would need more clusters than are free is
//!   `NoSpace` before it changes anything. A corrupt chain is refused, not
//!   repaired. Renaming or removing an open node is `Busy`. A failed disk
//!   write or flush degrades the volume: further writes are `Io` until it
//!   is mounted again.

use alloc::vec::Vec;

use abi::AxiomError;
use abi::fs::MAX_NAME;
use vfs::NodeKind;

use super::{
    ATTR_DIRECTORY, ATTR_LONG_NAME, ATTR_VOLUME_ID, CLEAN_SHUTDOWN, Disk, Entry, Fat32, Inner,
    LFN_MAX_ENTRIES, LFN_UNITS, MAX_DIRECTORY_BYTES, MAX_READ_SECTORS, Mode, Next, ROOT,
    SECTOR_SIZE, SLOTS_PER_SECTOR, VALIDATED, checksum, load, u16_at, u32_at,
};

const END_OF_CHAIN: u32 = 0x0fff_ffff;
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

/// Why a structural check failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckError {
    Io,
    OutOfMemory,
    Corrupted(&'static str),
}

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
            _ => Self::Corrupted("unreadable metadata"),
        }
    }
}

fn put16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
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

/// `name` as an 8.3 name, ignoring case, if it is one.
fn as_short(name: &str) -> Option<[u8; 11]> {
    let upper = name.as_bytes();
    let (base, ext) = match upper.iter().rposition(|&b| b == b'.') {
        Some(dot) => (&upper[..dot], &upper[dot + 1..]),
        None => (upper, &upper[..0]),
    };
    let fits = !base.is_empty()
        && base.len() <= 8
        && ext.len() <= 3
        && !(ext.is_empty() && upper.contains(&b'.'));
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
fn alias_basis(name: &str) -> ([u8; 8], usize, [u8; 3], usize) {
    let bytes = name.as_bytes();
    let dot = bytes
        .iter()
        .rposition(|&b| b == b'.')
        .filter(|&dot| dot > 0);
    let (base, ext) = match dot {
        Some(dot) => (&bytes[..dot], &bytes[dot + 1..]),
        None => (bytes, &bytes[..0]),
    };

    let mut out_base = [b'_'; 8];
    let base_len = copy_alias_chars(base, &mut out_base);
    let mut out_ext = [b' '; 3];
    let ext_len = copy_alias_chars(ext, &mut out_ext);

    (out_base, base_len.max(1), out_ext, ext_len)
}

/// Alias number `n` of a basis: `BASE~n.EXT`.
fn alias(basis: &([u8; 8], usize, [u8; 3], usize), n: u32) -> [u8; 11] {
    let (base, base_len, ext, ext_len) = basis;

    let mut digits = [0u8; 10];
    let mut count = 0;
    let mut value = n;
    while value > 0 || count == 0 {
        digits[count] = b'0' + (value % 10) as u8;
        value /= 10;
        count += 1;
    }

    let keep = (*base_len).min(8 - 1 - count);
    let mut short = [b' '; 11];
    short[..keep].copy_from_slice(&base[..keep]);
    short[keep] = b'~';
    for index in 0..count {
        short[keep + 1 + index] = digits[count - 1 - index];
    }
    short[8..8 + ext_len].copy_from_slice(&ext[..*ext_len]);

    short
}

/// A raw 32-byte short entry.
fn short_entry(short: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut raw = [0u8; 32];
    raw[..11].copy_from_slice(short);
    raw[11] = attr;
    put16(&mut raw, 16, DOS_DATE);
    put16(&mut raw, 18, DOS_DATE);
    put16(&mut raw, 20, (cluster >> 16) as u16);
    put16(&mut raw, 24, DOS_DATE);
    put16(&mut raw, 26, cluster as u16);
    put32(&mut raw, 28, size);
    raw
}

/// The long-name entry with `ordinal` (1-based) of `units`.
fn long_entry(units: &[u16], ordinal: usize, last: bool, sum: u8) -> [u8; 32] {
    let mut raw = [0u8; 32];
    raw[0] = ordinal as u8 | if last { 0x40 } else { 0 };
    raw[11] = ATTR_LONG_NAME;
    raw[13] = sum;
    let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    let base = (ordinal - 1) * LFN_UNITS;
    for (index, offset) in offsets.iter().enumerate() {
        let unit = match units.get(base + index) {
            Some(&unit) => unit,
            None if base + index == units.len() => 0x0000,
            None => 0xffff,
        };
        put16(&mut raw, *offset, unit);
    }
    raw
}

/// Where a renamed entry goes.
struct Destination<'a> {
    dir: u64,
    /// The directory's first cluster.
    start: u32,
    name: &'a str,
}

/// A directory entry found by the structural check.
struct Child {
    cluster: u32,
    size: u32,
    is_directory: bool,
}

/// Locations of free slots found for a new entry.
struct Slots {
    locations: [u64; LFN_MAX_ENTRIES + 1],
    count: usize,
}

impl<D: Disk> Fat32<D> {
    /// FAT entry `cluster` with its reserved high bits.
    pub(crate) fn raw_fat(&self, cluster: u32) -> Result<u32, AxiomError> {
        let offset = u64::from(cluster) * 4;
        let sector = u64::from(self.geometry.fat_start) + offset / SECTOR_SIZE as u64;
        let within = (offset % SECTOR_SIZE as u64) as usize;
        self.with_sector(sector, |bytes| u32_at(bytes, within))
    }

    /// Applies `f` to a cached sector and writes it through.
    fn modify_sector(
        &self,
        sector: u64,
        f: impl FnOnce(&mut [u8; SECTOR_SIZE]),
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
        let data = cache.data.get_mut(slot).ok_or(AxiomError::OutOfMemory)?;

        f(data);
        *requests += 1;
        if let Err(error) = disk.write(sector, &data[..]) {
            // The disk's copy is unknown now: forget ours, refuse more.
            cache.sectors[slot] = u64::MAX;
            *degraded = true;
            return Err(error);
        }
        *written += 1;

        Ok(())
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
        for slot in 0..inner.cache.sectors.len() {
            if (first..first + count).contains(&inner.cache.sectors[slot]) {
                inner.cache.sectors[slot] = u64::MAX;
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
        let offset = u64::from(cluster) * 4;
        let within = (offset % SECTOR_SIZE as u64) as usize;
        let copies = if g.mirrored { g.fats } else { 1 };

        for copy in 0..copies {
            let start = if g.mirrored {
                g.reserved + copy * g.fat_sectors
            } else {
                g.fat_start
            };
            let sector = u64::from(start) + offset / SECTOR_SIZE as u64;
            self.modify_sector(sector, |bytes| {
                let old = u32_at(bytes, within);
                put32(bytes, within, value(old));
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

    /// Whether the volume takes changes at all: `Unsupported` when
    /// mounted read-only, `Io` once a write failed. Every mutation checks
    /// this before anything else, so a refused one reads nothing.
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
    /// the volume is degraded, as after a failed write (V13). Failures
    /// before its first change (lookups, validation, space checks) and
    /// clean refusals leave it usable.
    pub(crate) fn mutate<R>(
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
                let valid = u32_at(bytes, 0) == 0x4161_5252 && u32_at(bytes, 484) == 0x6141_7272;
                if valid {
                    bytes[488..496].fill(0xff);
                }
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

        if dirty {
            self.set_fat_raw(1, |old| old | CLEAN_SHUTDOWN)?;
            self.flush_device()?;
            self.inner.borrow_mut().dirty = false;
        }
        Ok(())
    }

    /// Chains changed: forget remembered positions and validations.
    fn chains_changed(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.cursor = None;
        inner.validated = [u64::MAX; VALIDATED];
    }

    fn is_free(&self, cluster: u32) -> Result<bool, AxiomError> {
        Ok(self.raw_fat(cluster)? & ENTRY_MASK == FREE)
    }

    /// Every free cluster: counted once (one pass over the FAT), then kept
    /// by `take_free` and `free_chain`.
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

    fn adjust_free(&self, taken: bool) {
        let mut inner = self.inner.borrow_mut();
        inner.free = inner.free.map(|free| match taken {
            true => free.saturating_sub(1),
            false => free.saturating_add(1),
        });
    }

    /// Takes the next free cluster after the hint, marked end-of-chain.
    fn take_free(&self) -> Result<u32, AxiomError> {
        let clusters = self.geometry.clusters;
        let hint = self.inner.borrow().hint;

        for step in 0..clusters {
            let cluster = 2 + (hint.saturating_sub(2) + step) % clusters;
            if self.is_free(cluster)? {
                self.set_fat(cluster, END_OF_CHAIN)?;
                self.adjust_free(true);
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
            self.adjust_free(false);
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

    /// Writes `data` at `offset` inside the chain starting at `first`,
    /// which already covers it.
    fn write_range(&self, first: u32, offset: u64, data: &[u8]) -> Result<(), AxiomError> {
        let cluster_bytes = self.geometry.cluster_bytes();
        let mut done = 0;
        while done < data.len() {
            let position = offset + done as u64;
            let cluster = self.cluster_at(first, position / cluster_bytes)?;
            let within = position % cluster_bytes;
            let sector = self.geometry.cluster_sector(cluster) + within / SECTOR_SIZE as u64;
            let skip = (within % SECTOR_SIZE as u64) as usize;
            let remaining = data.len() - done;

            if skip == 0 && remaining >= SECTOR_SIZE {
                let in_cluster = ((cluster_bytes - within) as usize) / SECTOR_SIZE;
                let whole = in_cluster.min(remaining / SECTOR_SIZE) * SECTOR_SIZE;
                self.write_sectors(sector, &data[done..done + whole])?;
                done += whole;
            } else {
                let piece = remaining.min(SECTOR_SIZE - skip);
                let mut bounce = [0u8; SECTOR_SIZE];
                self.read_sector(sector, &mut bounce)?;
                bounce[skip..skip + piece].copy_from_slice(&data[done..done + piece]);
                self.write_sectors(sector, &bounce)?;
                done += piece;
            }
        }
        Ok(())
    }

    /// Zeroes `[from, to)` inside the chain starting at `first`.
    fn zero_range(&self, first: u32, mut from: u64, to: u64) -> Result<(), AxiomError> {
        while from < to {
            let piece = (to - from).min(SECTOR_SIZE as u64) as usize;
            self.write_range(first, from, &ZERO[..piece])?;
            from += piece as u64;
        }
        Ok(())
    }

    /// Rewrites an entry's first cluster and size.
    fn update_entry(&self, location: u64, cluster: u32, size: u32) -> Result<(), AxiomError> {
        let at = (location & 0xf) as usize * 32;
        self.modify_sector(location >> 4, |bytes| {
            put16(bytes, at + 20, (cluster >> 16) as u16);
            put16(bytes, at + 26, cluster as u16);
            put32(bytes, at + 28, size);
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
            self.update_entry(entry.location, added, entry.size)?;
            added
        } else {
            let last = self.cluster_at(entry.first_cluster, have - 1)?;
            self.set_fat(last, added)?;
            entry.first_cluster
        };

        self.chains_changed();
        Ok(first)
    }

    pub(crate) fn write_file(
        &self,
        node: u64,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, AxiomError> {
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        if data.is_empty() {
            return Ok(0);
        }
        self.validate_chain(node, &entry)?;
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&end| end <= u64::from(u32::MAX))
            .ok_or(AxiomError::NoSpace)?;

        self.begin()?;
        let old = u64::from(entry.size);
        let first = self.ensure_clusters(&entry, end.max(old))?;
        if offset > old {
            // Bytes between the old end and the write read as zero.
            self.zero_range(first, old, offset)?;
        }
        self.write_range(first, offset, data)?;
        if end > old {
            self.update_entry(node, first, end as u32)?;
        }

        Ok(data.len())
    }

    pub(crate) fn truncate_file(&self, node: u64, size: u64) -> Result<(), AxiomError> {
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        if size > u64::from(u32::MAX) {
            return Err(AxiomError::NoSpace);
        }
        self.validate_chain(node, &entry)?;
        let old = u64::from(entry.size);
        if size == old {
            return Ok(());
        }

        self.begin()?;
        if size > old {
            let first = self.ensure_clusters(&entry, size)?;
            self.zero_range(first, old, size)?;
            self.update_entry(node, first, size as u32)?;
        } else {
            self.shrink(node, &entry, size)?;
        }

        self.chains_changed();
        Ok(())
    }

    /// Cuts the file to `size` bytes: the entry's size first, then the end
    /// of the chain, then the clusters past it.
    fn shrink(&self, node: u64, entry: &Entry, size: u64) -> Result<(), AxiomError> {
        let cluster_bytes = self.geometry.cluster_bytes();
        let need = size.div_ceil(cluster_bytes);
        let have = u64::from(entry.size).div_ceil(cluster_bytes);

        if need == 0 {
            self.update_entry(node, 0, 0)?;
            return self.free_chain(entry.first_cluster);
        }

        self.update_entry(node, entry.first_cluster, size as u32)?;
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
        mut visit: impl FnMut(u64, &[u8; 32]) -> bool,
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
                    let mut raw = [0u8; 32];
                    let at = slot as usize * 32;
                    self.with_sector(sector, |bytes| raw.copy_from_slice(&bytes[at..at + 32]))?;
                    seen += 1;
                    if visit((sector << 4) | slot, &raw) {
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
        self.scan(start, |entry| {
            let hit = entry.name().eq_ignore_ascii_case(name.as_bytes());
            if hit {
                found = Some(*entry);
            }
            hit
        })?;
        Ok(found)
    }

    /// Whether any entry (presented or not) uses the 8.3 name `short`.
    fn short_taken(
        &self,
        start: u32,
        short: &[u8; 11],
        ignore: Option<u64>,
    ) -> Result<bool, AxiomError> {
        let mut taken = false;
        self.for_each_slot(start, |location, raw| {
            if raw[0] == 0 {
                return true;
            }
            let in_use = raw[0] != 0xe5 && raw[11] & 0x3f != ATTR_LONG_NAME;
            if in_use && Some(location) != ignore && raw[..11] == short[..] {
                taken = true;
            }
            taken
        })?;
        Ok(taken)
    }

    /// Finds `need` consecutive free slots, growing the directory by a
    /// zeroed cluster if needed (up to `MAX_DIRECTORY_BYTES`).
    fn find_slots(&self, start: u32, need: usize) -> Result<Slots, AxiomError> {
        let mut slots = Slots {
            locations: [0; LFN_MAX_ENTRIES + 1],
            count: 0,
        };
        let (last, seen) = self.for_each_slot(start, |location, raw| {
            if raw[0] == 0 || raw[0] == 0xe5 {
                slots.locations[slots.count] = location;
                slots.count += 1;
            } else {
                slots.count = 0;
            }
            slots.count == need
        })?;
        if slots.count == need {
            return Ok(slots);
        }

        // Grow: the run may continue from the old end into the new cluster.
        let per_cluster = u64::from(self.geometry.sectors_per_cluster) * SLOTS_PER_SECTOR;
        if (seen + per_cluster) * 32 > MAX_DIRECTORY_BYTES {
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
        let mut slot = 0u64;
        while slots.count < need {
            slots.locations[slots.count] =
                ((first + slot / SLOTS_PER_SECTOR) << 4) | (slot % SLOTS_PER_SECTOR);
            slots.count += 1;
            slot += 1;
        }

        Ok(slots)
    }

    fn write_slot(&self, location: u64, raw: &[u8; 32]) -> Result<(), AxiomError> {
        let at = (location & 0xf) as usize * 32;
        self.modify_sector(location >> 4, |bytes| {
            bytes[at..at + 32].copy_from_slice(raw)
        })
    }

    /// The 8.3 name a new entry gets, and whether it also needs long-name
    /// entries (to keep its exact case or because it is not an 8.3 name).
    fn choose_short_name(
        &self,
        start: u32,
        name: &str,
        ignore: Option<u64>,
    ) -> Result<([u8; 11], bool), AxiomError> {
        if let Some(short) = as_short(name)
            && !self.short_taken(start, &short, ignore)?
        {
            return Ok((short, name.bytes().any(|b| b.is_ascii_lowercase())));
        }

        let basis = alias_basis(name);
        for n in 1..=MAX_ALIASES {
            let candidate = alias(&basis, n);
            if !self.short_taken(start, &candidate, ignore)? {
                return Ok((candidate, true));
            }
        }
        Err(AxiomError::NoSpace)
    }

    /// Adds the entry `name` to the directory `dir`, with a long name when
    /// it is not an upper-case 8.3 name; returns the short entry's location.
    /// `ignore` is an entry the new one replaces (a rename of itself).
    fn add_entry(
        &self,
        dir: u64,
        name: &str,
        attr: u8,
        cluster: u32,
        size: u32,
        ignore: Option<u64>,
    ) -> Result<u64, AxiomError> {
        let start = self.directory(dir)?;
        if !storable(name) {
            return Err(AxiomError::InvalidPath);
        }
        if self
            .find(start, name)?
            .is_some_and(|existing| Some(existing.location) != ignore)
        {
            return Err(AxiomError::AlreadyExists);
        }

        let (short, needs_long) = self.choose_short_name(start, name, ignore)?;
        let mut units = [0u16; MAX_NAME];
        let mut unit_count = 0;
        for unit in name.encode_utf16() {
            *units.get_mut(unit_count).ok_or(AxiomError::InvalidPath)? = unit;
            unit_count += 1;
        }
        let long_entries = if needs_long {
            unit_count.div_ceil(LFN_UNITS)
        } else {
            0
        };

        let slots = self.find_slots(start, long_entries + 1)?;
        let sum = checksum(&short);
        let (long_slots, rest) = slots
            .locations
            .split_at_checked(long_entries)
            .ok_or(AxiomError::InvalidPath)?;

        // The long-name entries come first, so the name appears with the
        // short entry's single sector write.
        for (index, &location) in long_slots.iter().enumerate() {
            let ordinal = long_entries - index;
            let raw = long_entry(&units[..unit_count], ordinal, index == 0, sum);
            self.write_slot(location, &raw)?;
        }
        let location = *rest.first().ok_or(AxiomError::Corrupted)?;
        self.write_slot(location, &short_entry(&short, attr, cluster, size))?;

        Ok(location)
    }

    /// Marks an entry deleted: the short entry first (which removes the
    /// name), then its long-name entries.
    fn delete_entry(&self, entry: &Entry) -> Result<(), AxiomError> {
        let at = (entry.location & 0xf) as usize * 32;
        self.modify_sector(entry.location >> 4, |bytes| bytes[at] = 0xe5)?;

        for &location in entry.lfn.iter().take(entry.lfn_count) {
            let at = (location & 0xf) as usize * 32;
            self.modify_sector(location >> 4, |bytes| bytes[at] = 0xe5)?;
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
        self.add_entry(dir, name, ATTR_ARCHIVE, 0, 0, None)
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
        self.modify_sector(first, |bytes| {
            bytes[..32].copy_from_slice(&short_entry(b".          ", ATTR_DIRECTORY, cluster, 0));
            bytes[32..64].copy_from_slice(&short_entry(b"..         ", ATTR_DIRECTORY, parent, 0));
        })?;

        match self.add_entry(dir, name, ATTR_DIRECTORY, cluster, 0, None) {
            Ok(location) => {
                self.chains_changed();
                Ok(location)
            }
            Err(error) => {
                // Give the unreferenced cluster back (best effort).
                if self.set_fat(cluster, FREE).is_ok() {
                    self.adjust_free(false);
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
            if raw[0] == 0 {
                return true;
            }
            let used = raw[0] != 0xe5
                && raw[0] != b'.'
                && raw[11] & 0x3f != ATTR_LONG_NAME
                && raw[11] & ATTR_VOLUME_ID == 0;
            if used {
                empty = false;
            }
            !empty
        })?;
        Ok(empty)
    }

    /// `unlink` (`kind` File) or `rmdir` (`kind` Directory).
    pub(crate) fn remove(&self, dir: u64, name: &str, kind: NodeKind) -> Result<(), AxiomError> {
        let start = self.directory(dir)?;
        let entry = self.find(start, name)?.ok_or(AxiomError::NotFound)?;
        match (entry.kind, kind) {
            (NodeKind::Directory, NodeKind::File) => return Err(AxiomError::IsDirectory),
            (NodeKind::File, NodeKind::Directory) => return Err(AxiomError::NotDirectory),
            _ => {}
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
        self.delete_entry(&entry)?;
        if owns_chain {
            self.free_chain(entry.first_cluster)?;
        }

        self.chains_changed();
        Ok(())
    }

    /// The `..` entry of a directory: its offset in the directory's first
    /// sector and the parent cluster it names. `fatfs` puts long-name
    /// entries before `.` and `..`, so it is found by name, not position.
    fn dot_dot(&self, start: u32) -> Result<Option<(usize, u32)>, AxiomError> {
        let sector = self.geometry.cluster_sector(start);
        self.with_sector(sector, |bytes| {
            bytes
                .as_chunks::<32>()
                .0
                .iter()
                .take_while(|raw| raw[0] != 0)
                .position(|raw| raw[..11] == *b"..         " && raw[11] & 0x3f != ATTR_LONG_NAME)
                .map(|slot| {
                    let at = slot * 32;
                    let parent = (u32::from(u16_at(bytes, at + 20)) << 16)
                        | u32::from(u16_at(bytes, at + 26));
                    (at, parent)
                })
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
        from: u64,
        from_name: &str,
        to: u64,
        to_name: &str,
    ) -> Result<(), AxiomError> {
        let from_start = self.directory(from)?;
        let destination = Destination {
            dir: to,
            start: self.directory(to)?,
            name: to_name,
        };
        let source = self
            .find(from_start, from_name)?
            .ok_or(AxiomError::NotFound)?;
        if !storable(to_name) {
            return Err(AxiomError::InvalidPath);
        }
        if self.pinned(source.location) {
            return Err(AxiomError::Busy);
        }
        if source.kind == NodeKind::File {
            self.validate_chain(source.location, &source)?;
        }

        match self.find(destination.start, to_name)? {
            Some(target) if target.location == source.location => {
                if source.name() == to_name.as_bytes() {
                    return Ok(());
                }
                self.rename_in_place(&destination, &source)?;
            }
            Some(target) => self.replace_file(&source, &target)?,
            None => self.relocate(from_start, &destination, &source)?,
        }

        self.chains_changed();
        Ok(())
    }

    /// A change of case: writes the new name, then drops the old.
    fn rename_in_place(&self, to: &Destination, source: &Entry) -> Result<(), AxiomError> {
        self.begin()?;
        self.add_entry(
            to.dir,
            to.name,
            source.attr,
            source.first_cluster,
            source.size,
            Some(source.location),
        )?;
        self.delete_entry(source)
    }

    /// Renames a file onto an existing file: the target name switches to
    /// the source's contents in one sector write, then the source name and
    /// the old contents go.
    fn replace_file(&self, source: &Entry, target: &Entry) -> Result<(), AxiomError> {
        match (source.kind, target.kind) {
            (NodeKind::File, NodeKind::File) => {}
            (NodeKind::File, NodeKind::Directory) => return Err(AxiomError::IsDirectory),
            (NodeKind::Directory, _) => return Err(AxiomError::AlreadyExists),
        }
        if self.pinned(target.location) {
            return Err(AxiomError::Busy);
        }
        self.validate_chain(target.location, target)?;

        self.begin()?;
        self.update_entry(target.location, source.first_cluster, source.size)?;
        self.delete_entry(source)?;
        if target.size > 0 {
            self.free_chain(target.first_cluster)?;
        }
        Ok(())
    }

    /// Renames to a name that is free: adds the new entry, then deletes the
    /// old, and a moved directory's `..` is updated last.
    fn relocate(
        &self,
        from_start: u32,
        to: &Destination,
        source: &Entry,
    ) -> Result<(), AxiomError> {
        let moves_directory = source.kind == NodeKind::Directory && from_start != to.start;
        if moves_directory && self.within(to.start, source.first_cluster)? {
            return Err(AxiomError::InvalidArgument);
        }
        let dot_dot = match moves_directory {
            true => Some(
                self.dot_dot(source.first_cluster)?
                    .ok_or(AxiomError::Corrupted)?
                    .0,
            ),
            false => None,
        };

        self.begin()?;
        self.add_entry(
            to.dir,
            to.name,
            source.attr,
            source.first_cluster,
            source.size,
            None,
        )?;
        self.delete_entry(source)?;

        let Some(at) = dot_dot else {
            return Ok(());
        };
        let parent = if to.dir == ROOT { 0 } else { to.start };
        let sector = self.geometry.cluster_sector(source.first_cluster);
        self.modify_sector(sector, |bytes| {
            put16(bytes, at + 20, (parent >> 16) as u16);
            put16(bytes, at + 26, parent as u16);
        })
    }

    /// Verifies the whole volume: every chain matches its entry, no cluster
    /// belongs to two chains, every allocated cluster is reachable (or
    /// counted lost), `.`/`..` point where they should, and the FAT copies
    /// agree. For tests and host tools; allocates a bitmap.
    pub fn check(&self) -> Result<Report, CheckError> {
        let g = self.geometry;
        let words = (g.clusters as usize + 2).div_ceil(64);
        let mut seen: Vec<u64> = Vec::new();
        seen.try_reserve_exact(words)
            .map_err(|_| CheckError::OutOfMemory)?;
        seen.resize(words, 0);
        let mut report = Report::default();

        self.mark_chain(&mut seen, g.root_cluster, None)?;
        let mut pending: Vec<(u32, u32)> = Vec::new();
        pending.push((g.root_cluster, 0));
        while let Some((dir, parent)) = pending.pop() {
            let is_root = dir == g.root_cluster;
            for child in self.checked_children(dir, parent)? {
                if child.is_directory {
                    report.directories += 1;
                    self.mark_chain(&mut seen, child.cluster, None)?;
                    pending.push((child.cluster, if is_root { 0 } else { dir }));
                    continue;
                }

                report.files += 1;
                let needed = u64::from(child.size).div_ceil(g.cluster_bytes());
                if needed > 0 {
                    self.mark_chain(&mut seen, child.cluster, Some(needed))?;
                }
            }
        }

        for cluster in 2..g.clusters + 2 {
            let allocated = self.raw_fat(cluster)? & ENTRY_MASK != FREE;
            let reachable = seen[cluster as usize / 64] & (1 << (cluster % 64)) != 0;
            match (allocated, reachable) {
                (true, true) => report.used_clusters += 1,
                (true, false) => report.lost_clusters += 1,
                (false, _) => report.free_clusters += 1,
            }
        }

        self.check_fat_copies()?;
        report.clean = self.raw_fat(1)? & CLEAN_SHUTDOWN != 0;
        Ok(report)
    }

    /// Marks the chain starting at `start` in the `seen` bitmap, refusing a
    /// cluster already marked. With `expected`, the chain must have exactly
    /// that many clusters.
    fn mark_chain(
        &self,
        seen: &mut [u64],
        start: u32,
        expected: Option<u64>,
    ) -> Result<(), CheckError> {
        if !self.geometry.is_cluster(start) {
            return Err(CheckError::Corrupted(
                "a chain starts outside the data area",
            ));
        }

        let mut cluster = start;
        let mut count = 0u64;
        loop {
            let (word, bit) = (cluster as usize / 64, cluster % 64);
            if seen[word] & (1 << bit) != 0 {
                return Err(CheckError::Corrupted("two chains share a cluster"));
            }
            seen[word] |= 1 << bit;
            count += 1;
            match self.fat_entry(cluster)? {
                Next::End => break,
                Next::Cluster(next) => cluster = next,
            }
        }

        if expected.is_some_and(|expected| expected != count) {
            return Err(CheckError::Corrupted(
                "a chain does not match its file's size",
            ));
        }
        Ok(())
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
            if raw[0] == 0 {
                return true;
            }
            let skipped =
                raw[0] == 0xe5 || raw[11] & 0x3f == ATTR_LONG_NAME || raw[11] & ATTR_VOLUME_ID != 0;
            if skipped {
                return false;
            }

            let cluster = (u32::from(u16_at(raw, 20)) << 16) | u32::from(u16_at(raw, 26));
            if raw[..11] == *b".          " {
                if !is_root && cluster != dir {
                    problem = Some("a `.` entry points elsewhere");
                }
                return problem.is_some();
            }
            if raw[..11] == *b"..         " {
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
                size: u32_at(raw, 28),
                is_directory: raw[11] & ATTR_DIRECTORY != 0,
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
        let basis = alias_basis("My Long File.name.txt");
        assert_eq!(&alias(&basis, 1), b"MYLONG~1TXT");
        assert_eq!(&alias(&basis, 42), b"MYLON~42TXT");
        assert_eq!(&alias(&alias_basis("ab+c.d"), 3), b"AB_C~3  D  ");
        assert_eq!(&alias(&alias_basis(".hidden"), 1), b"HIDDEN~1   ");
        assert!(storable("hello.txt") && storable("Mixed Case.md"));
        assert!(!storable("a:b") && !storable("q?") && !storable("dot.") && !storable(" lead"));
    }

    #[test]
    fn long_entries_pad_after_the_terminator() {
        let units: Vec<u16> = "abc".encode_utf16().collect();
        let raw = long_entry(&units, 1, true, 0x5a);
        assert_eq!(raw[0], 0x41);
        assert_eq!(raw[11], ATTR_LONG_NAME);
        assert_eq!(raw[13], 0x5a);
        assert_eq!(u16_at(&raw, 1), u16::from(b'a'));
        assert_eq!(u16_at(&raw, 7), 0x0000, "terminator after the name");
        assert_eq!(u16_at(&raw, 9), 0xffff, "padding after it");
        assert_eq!(u16_at(&raw, 30), 0xffff);
    }
}
