//! A FAT32 backend for the VFS (M14, M15; ADR 0017, ADR 0018): read-only
//! by default, and writable on a writable disk that was cleanly unmounted.
//!
//! The volume is a whole disk of 512-byte sectors (no partition table). The
//! boot sector, every FAT entry, every directory entry, and every file size
//! are untrusted: each is validated before it is used, every walk is
//! bounded, and violations are `Corrupted`, never a panic or an access
//! outside the volume.
//!
//! - **Node ids:** the root is 0. Any other node is the location of its
//!   directory entry (`sector << 4 | slot`). An open node cannot be removed
//!   or moved (`Busy`), so the ids that handles hold never go stale, and no
//!   node table is needed.
//! - **Names:** a valid long name (VFAT) is presented if it fits the VFS's
//!   64-byte limit. Otherwise the 8.3 name is, lowercased where the NT case
//!   flags say so. Entries with neither a valid long name nor a printable
//!   ASCII short name are hidden. Lookup ignores ASCII case, as FAT does.
//! - **Chains:** a file's whole cluster chain is checked once, before any of
//!   its data is returned. It must have exactly as many clusters as its size
//!   needs, then end, so loops and truncation are caught. Directory chains
//!   are bounded by [`MAX_DIRECTORY_BYTES`].
//! - **Caching:** a fixed [`CACHE_SECTORS`]-sector cache holds FAT and
//!   directory sectors. It is allocated once, at mount, on the heap (8 KiB
//!   is too much for a kernel stack). File data is read directly.
//! - **Writes** (`write.rs`): write-through in a crash-conscious order, with
//!   the FAT's clean-shutdown flag tracking unsynced changes. Every
//!   validation above also guards writes: a corrupt chain is refused, never
//!   repaired.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::vec::Vec;
use core::cell::RefCell;

use abi::AxiomError;
use abi::fs::MAX_NAME;
use vfs::{FileSystem, NodeId, NodeKind, Stat};

pub const SECTOR_SIZE: usize = 512;
/// The most sectors one `Disk::read` may ask for.
pub const MAX_READ_SECTORS: usize = 64;
/// Sectors in the metadata cache.
pub const CACHE_SECTORS: usize = 16;
/// The largest directory this backend reads, in bytes: 4,096 slots. FAT
/// allows 65,536, but `readdir` is by index, so listing costs grow with the
/// square of the size; larger directories are refused as `Corrupted`.
pub const MAX_DIRECTORY_BYTES: u64 = 4_096 * 32;
/// The fewest clusters a FAT32 volume has (fewer means FAT12 or FAT16).
pub const MIN_CLUSTERS: u32 = 65_525;
/// The most clusters a FAT32 volume can address.
pub const MAX_CLUSTERS: u32 = 0x0fff_fff4;

/// Sector-granular access to the volume.
pub trait Disk {
    /// Reads `buffer.len() / SECTOR_SIZE` whole sectors starting at
    /// `first`. Callers keep the request inside `sectors()` and at most
    /// `MAX_READ_SECTORS` long. Fails with `Io`.
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError>;
    fn sectors(&self) -> u64;
    /// Writes whole sectors, under the same limits as `read`. Fails with
    /// `Io`. A disk that is not `writable` never sees a write.
    fn write(&mut self, _first: u64, _buffer: &[u8]) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }
    /// Makes completed writes durable.
    fn flush(&mut self) -> Result<(), AxiomError> {
        Ok(())
    }
    /// Whether the volume may be modified at all.
    fn writable(&self) -> bool {
        false
    }
}

/// Why a volume was not mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountError {
    /// Reading the boot sector failed.
    Io,
    /// No `55 AA` boot signature, or no x86 jump instruction.
    NotBootSector,
    /// Sectors are not 512 bytes.
    SectorSize,
    /// Sectors per cluster is not a power of two up to 64.
    ClusterSize,
    /// No reserved sectors, or not 1 or 2 FATs.
    Layout,
    /// FAT12/FAT16 fields are set, or there are too few clusters.
    NotFat32,
    /// The volume claims more sectors than the disk has.
    Truncated,
    /// The FAT cannot hold an entry for every cluster.
    FatTooSmall,
    /// The root directory's cluster is out of range.
    RootCluster,
    /// The file-system version is not 0.0, or the active FAT does not exist.
    Unsupported,
    /// The sector cache could not be allocated.
    OutOfMemory,
}

impl From<MountError> for AxiomError {
    fn from(error: MountError) -> Self {
        match error {
            MountError::Io => Self::Io,
            MountError::SectorSize | MountError::Unsupported => Self::Unsupported,
            MountError::OutOfMemory => Self::OutOfMemory,
            _ => Self::Corrupted,
        }
    }
}

/// The validated geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub sectors_per_cluster: u32,
    pub total_sectors: u32,
    /// First sector of the FAT in use.
    pub fat_start: u32,
    pub fat_sectors: u32,
    pub data_start: u32,
    pub clusters: u32,
    pub root_cluster: u32,
    pub volume_id: u32,
    pub label: [u8; 11],
    /// First sector of FAT 0.
    pub reserved: u32,
    pub fats: u32,
    /// Whether every FAT is kept identical (no active-FAT flag).
    pub mirrored: bool,
    /// The FSInfo sector, if the boot sector names a plausible one.
    pub fsinfo: Option<u32>,
}

impl Geometry {
    pub fn cluster_bytes(&self) -> u64 {
        u64::from(self.sectors_per_cluster) * SECTOR_SIZE as u64
    }

    fn is_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster - 2 < self.clusters
    }

    fn cluster_sector(&self, cluster: u32) -> u64 {
        u64::from(self.data_start) + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster)
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// Validates a boot sector against a disk of `disk_sectors` sectors.
pub fn parse_boot_sector(
    sector: &[u8; SECTOR_SIZE],
    disk_sectors: u64,
) -> Result<Geometry, MountError> {
    if sector[510..] != [0x55, 0xaa]
        || !((sector[0] == 0xeb && sector[2] == 0x90) || sector[0] == 0xe9)
    {
        return Err(MountError::NotBootSector);
    }
    if u16_at(sector, 11) != SECTOR_SIZE as u16 {
        return Err(MountError::SectorSize);
    }
    let sectors_per_cluster = u32::from(sector[13]);
    if !sectors_per_cluster.is_power_of_two() || sectors_per_cluster > MAX_READ_SECTORS as u32 {
        return Err(MountError::ClusterSize);
    }
    let reserved = u32::from(u16_at(sector, 14));
    let fats = u32::from(sector[16]);
    if reserved == 0 || !(1..=2).contains(&fats) {
        return Err(MountError::Layout);
    }
    if u16_at(sector, 17) != 0 || u16_at(sector, 19) != 0 || u16_at(sector, 22) != 0 {
        return Err(MountError::NotFat32);
    }
    let total_sectors = u32_at(sector, 32);
    let fat_sectors = u32_at(sector, 36);
    if total_sectors == 0 || fat_sectors == 0 {
        return Err(MountError::NotFat32);
    }
    if u64::from(total_sectors) > disk_sectors {
        return Err(MountError::Truncated);
    }
    let flags = u16_at(sector, 40);
    let active = if flags & 0x80 != 0 {
        u32::from(flags & 0xf)
    } else {
        0
    };
    if u16_at(sector, 42) != 0 || active >= fats {
        return Err(MountError::Unsupported);
    }
    let data_start = fats
        .checked_mul(fat_sectors)
        .and_then(|fat_region| fat_region.checked_add(reserved))
        .filter(|&start| start < total_sectors)
        .ok_or(MountError::Layout)?;
    let clusters = (total_sectors - data_start) / sectors_per_cluster;
    if !(MIN_CLUSTERS..=MAX_CLUSTERS).contains(&clusters) {
        return Err(MountError::NotFat32);
    }
    if u64::from(fat_sectors) * (SECTOR_SIZE as u64 / 4) < u64::from(clusters) + 2 {
        return Err(MountError::FatTooSmall);
    }
    let root_cluster = u32_at(sector, 44);
    let mut label = [0u8; 11];
    label.copy_from_slice(&sector[71..82]);
    let geometry = Geometry {
        sectors_per_cluster,
        total_sectors,
        fat_start: reserved + active * fat_sectors,
        fat_sectors,
        data_start,
        clusters,
        root_cluster,
        volume_id: u32_at(sector, 67),
        label,
        reserved,
        fats,
        mirrored: flags & 0x80 == 0,
        fsinfo: match u32::from(u16_at(sector, 48)) {
            fsinfo if fsinfo > 0 && fsinfo < reserved => Some(fsinfo),
            _ => None,
        },
    };
    if !geometry.is_cluster(root_cluster) {
        return Err(MountError::RootCluster);
    }
    Ok(geometry)
}

/// What a FAT entry says about the next cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Cluster(u32),
    End,
}

/// A directory entry, decoded and validated as far as presenting it goes.
#[derive(Clone, Copy, Debug)]
struct Entry {
    name: [u8; MAX_NAME],
    name_len: usize,
    /// The attribute byte.
    attr: u8,
    /// Locations of the long-name entries in front of it, in disk order.
    lfn: [u64; LFN_MAX_ENTRIES],
    lfn_count: usize,
    kind: NodeKind,
    first_cluster: u32,
    size: u32,
    location: u64,
}

impl Entry {
    fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }
}

const SLOTS_PER_SECTOR: u64 = (SECTOR_SIZE / 32) as u64;
const ATTR_LONG_NAME: u8 = 0x0f;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const LFN_UNITS: usize = 13;
const LFN_MAX_ENTRIES: usize = 20;

/// Accumulates a long name across its entries (stored last part first).
struct LongName {
    units: [u16; LFN_UNITS * LFN_MAX_ENTRIES],
    /// The ordinal expected next; 0 when no sequence is in progress.
    expected: u8,
    count: u8,
    checksum: u8,
    complete: bool,
}

impl LongName {
    const fn new() -> Self {
        Self {
            units: [0; LFN_UNITS * LFN_MAX_ENTRIES],
            expected: 0,
            count: 0,
            checksum: 0,
            complete: false,
        }
    }

    fn reset(&mut self) {
        self.expected = 0;
        self.complete = false;
    }

    fn feed(&mut self, raw: &[u8]) {
        let ordinal = raw[0];
        let number = ordinal & 0x1f;
        let valid_shape =
            raw[12] == 0 && u16_at(raw, 26) == 0 && (1..=LFN_MAX_ENTRIES as u8).contains(&number);
        if !valid_shape {
            self.reset();
            return;
        }
        if ordinal & 0x40 != 0 {
            self.count = number;
            self.checksum = raw[13];
            self.complete = false;
        } else if self.expected == 0 || number != self.expected || raw[13] != self.checksum {
            self.reset();
            return;
        }
        let base = usize::from(number - 1) * LFN_UNITS;
        let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (index, offset) in offsets.iter().enumerate() {
            self.units[base + index] = u16_at(raw, *offset);
        }
        if number == 1 {
            self.complete = true;
            self.expected = 0;
        } else {
            self.expected = number - 1;
        }
    }

    /// The name, if a complete sequence matches `short`'s checksum and is a
    /// valid VFS name; written to `out`, returning its length.
    fn take(&mut self, short: &[u8], out: &mut [u8; MAX_NAME]) -> Option<usize> {
        let complete = self.complete && self.checksum == checksum(short);
        self.reset();
        if !complete {
            return None;
        }
        let units = &self.units[..usize::from(self.count) * LFN_UNITS];
        let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        let mut len = 0;
        for decoded in char::decode_utf16(units[..end].iter().copied()) {
            let c = decoded.ok()?;
            let mut buffer = [0u8; 4];
            let bytes = c.encode_utf8(&mut buffer).as_bytes();
            out.get_mut(len..len + bytes.len())?.copy_from_slice(bytes);
            len += bytes.len();
        }
        let name = core::str::from_utf8(&out[..len]).ok()?;
        vfs::path::is_valid_name(name).then_some(len)
    }
}

/// The VFAT checksum of an 11-byte short name.
fn checksum(short: &[u8]) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, &byte| sum.rotate_right(1).wrapping_add(byte))
}

/// The 8.3 name, lowercased per the NT flags, if every byte is printable
/// ASCII allowed in a VFS name.
fn short_name(raw: &[u8], out: &mut [u8; MAX_NAME]) -> Option<usize> {
    let flags = raw[12];
    let mut len = 0;
    let mut push = |byte: u8, lower: bool| {
        out[len] = if lower {
            byte.to_ascii_lowercase()
        } else {
            byte
        };
        len += 1;
    };
    let base = raw[..8]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let ext = raw[8..11]
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    if base == 0
        || raw[..11]
            .iter()
            .any(|&b| !(0x21..0x7f).contains(&b) && b != b' ')
    {
        return None;
    }
    for &byte in &raw[..base] {
        push(byte, flags & 0x08 != 0);
    }
    if ext > 0 {
        push(b'.', false);
        for &byte in &raw[8..8 + ext] {
            push(byte, flags & 0x10 != 0);
        }
    }
    let name = core::str::from_utf8(&out[..len]).ok()?;
    (vfs::path::is_valid_name(name) && !name.contains(['\\', ':', '*', '?', '"', '<', '>', '|']))
        .then_some(len)
}

struct Cache {
    sectors: [u64; CACHE_SECTORS],
    /// Exactly `CACHE_SECTORS` sectors, on the heap.
    data: Vec<[u8; SECTOR_SIZE]>,
    stamps: [u64; CACHE_SECTORS],
    clock: u64,
}

/// A bounded memo of files whose chains were fully checked.
const VALIDATED: usize = 8;

struct Inner<D> {
    disk: D,
    cache: Cache,
    /// Last position found in a chain: (start cluster, index, cluster).
    cursor: Option<(u32, u64, u32)>,
    validated: [u64; VALIDATED],
    next_validated: usize,
    /// Open nodes and their pin counts (at most `MAX_PINNED` nodes).
    pins: Vec<(u64, u32)>,
    requests: u64,
    mode: Mode,
    /// A write failed: refuse further writes until remounted (V13).
    degraded: bool,
    /// The on-disk clean flag is clear: changes are not yet synced.
    dirty: bool,
    /// Where the next free-cluster search starts.
    hint: u32,
    /// The free cluster count once counted, kept exact by every
    /// allocation and free.
    free: Option<u32>,
    /// Device writes that succeeded, and that count when the running
    /// mutation started its own (after `begin`).
    written: u64,
    op_start: u64,
}

/// Most distinct open nodes.
pub const MAX_PINNED: usize = 64;

/// Whether the volume accepts writes, and if not, why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    ReadWrite,
    /// The disk refuses writes (attached read-only, or not the data disk).
    ReadOnlyDevice,
    /// The volume was not cleanly unmounted: its FAT clean flag is clear.
    /// Writes stay refused until a host tool repairs it (ADR 0018).
    ReadOnlyUnclean,
}

/// A mounted FAT32 volume.
pub struct Fat32<D> {
    geometry: Geometry,
    inner: RefCell<Inner<D>>,
}

const ROOT: u64 = 0;
/// FAT entry 1's clean-shutdown bit (clear while changes are unsynced).
const CLEAN_SHUTDOWN: u32 = 1 << 27;

/// The cache slot holding `sector`, reading it if needed.
fn load<D: Disk>(inner: &mut Inner<D>, sector: u64) -> Result<usize, AxiomError> {
    let Inner {
        disk,
        cache,
        requests,
        ..
    } = inner;
    cache.clock += 1;
    let slot = match cache.sectors.iter().position(|&s| s == sector) {
        Some(slot) => slot,
        None => {
            let slot = (0..CACHE_SECTORS)
                .min_by_key(|&i| cache.stamps[i])
                .unwrap_or(0);
            // Forget the slot first, so a failed read leaves no stale data.
            cache.sectors[slot] = u64::MAX;
            *requests += 1;
            let buffer = cache.data.get_mut(slot).ok_or(AxiomError::OutOfMemory)?;
            disk.read(sector, buffer)?;
            cache.sectors[slot] = sector;
            slot
        }
    };
    cache.stamps[slot] = cache.clock;
    Ok(slot)
}

/// Usage counters, for statistics and leak checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub pins: usize,
    /// Disk requests (reads, writes, and flushes) since mount.
    pub requests: u64,
}

impl<D: Disk> Fat32<D> {
    /// Reads and validates the boot sector.
    pub fn mount(mut disk: D) -> Result<Self, MountError> {
        let mut sector = [0u8; SECTOR_SIZE];
        disk.read(0, &mut sector).map_err(|_| MountError::Io)?;
        let geometry = parse_boot_sector(&sector, disk.sectors())?;
        let mut data = Vec::new();
        data.try_reserve_exact(CACHE_SECTORS)
            .map_err(|_| MountError::OutOfMemory)?;
        data.resize(CACHE_SECTORS, [0; SECTOR_SIZE]);
        let mut pins = Vec::new();
        pins.try_reserve_exact(MAX_PINNED)
            .map_err(|_| MountError::OutOfMemory)?;
        let volume = Self {
            geometry,
            inner: RefCell::new(Inner {
                disk,
                cache: Cache {
                    sectors: [u64::MAX; CACHE_SECTORS],
                    data,
                    stamps: [0; CACHE_SECTORS],
                    clock: 0,
                },
                cursor: None,
                validated: [u64::MAX; VALIDATED],
                next_validated: 0,
                pins,
                requests: 1,
                mode: Mode::ReadOnlyDevice,
                degraded: false,
                dirty: false,
                hint: 2,
                free: None,
                written: 0,
                op_start: 0,
            }),
        };
        if volume.inner.borrow().disk.writable() {
            let flags = volume.raw_fat(1).map_err(|_| MountError::Io)?;
            volume.inner.borrow_mut().mode = if flags & CLEAN_SHUTDOWN != 0 {
                Mode::ReadWrite
            } else {
                Mode::ReadOnlyUnclean
            };
        }
        Ok(volume)
    }

    /// Whether the volume accepts writes.
    pub fn mode(&self) -> Mode {
        self.inner.borrow().mode
    }

    /// Whether a write failed since mount (writes are then refused).
    pub fn degraded(&self) -> bool {
        self.inner.borrow().degraded
    }

    /// Whether `node` is open.
    fn pinned(&self, node: u64) -> bool {
        self.inner
            .borrow()
            .pins
            .iter()
            .any(|&(pinned, _)| pinned == node)
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    pub fn usage(&self) -> Usage {
        let inner = self.inner.borrow();
        Usage {
            pins: inner.pins.iter().map(|&(_, count)| count as usize).sum(),
            requests: inner.requests,
        }
    }

    /// Runs `f` on the cached copy of `sector` (a sector of the volume).
    fn with_sector<R>(
        &self,
        sector: u64,
        f: impl FnOnce(&[u8; SECTOR_SIZE]) -> R,
    ) -> Result<R, AxiomError> {
        if sector >= u64::from(self.geometry.total_sectors) {
            return Err(AxiomError::Corrupted);
        }
        let mut inner = self.inner.borrow_mut();
        let slot = load(&mut inner, sector)?;
        inner
            .cache
            .data
            .get(slot)
            .map(f)
            .ok_or(AxiomError::OutOfMemory)
    }

    fn fat_entry(&self, cluster: u32) -> Result<Next, AxiomError> {
        let offset = u64::from(cluster) * 4;
        let sector = u64::from(self.geometry.fat_start) + offset / SECTOR_SIZE as u64;
        let within = (offset % SECTOR_SIZE as u64) as usize;
        let value = self.with_sector(sector, |bytes| u32_at(bytes, within) & 0x0fff_ffff)?;
        match value {
            0x0fff_fff8..=0x0fff_ffff => Ok(Next::End),
            next if self.geometry.is_cluster(next) => Ok(Next::Cluster(next)),
            // Free (0), reserved (1), bad (0x0ffffff7), or out of range.
            _ => Err(AxiomError::Corrupted),
        }
    }

    /// The cluster at `index` in the chain starting at `start`.
    fn cluster_at(&self, start: u32, index: u64) -> Result<u32, AxiomError> {
        let cursor = self.inner.borrow().cursor;
        let (mut at, mut cluster) = match cursor {
            Some((first, at, cluster)) if first == start && at <= index => (at, cluster),
            _ => (0, start),
        };
        // Each step is bounded by the cluster count: no loop runs forever.
        if index >= u64::from(self.geometry.clusters) {
            return Err(AxiomError::Corrupted);
        }
        while at < index {
            cluster = match self.fat_entry(cluster)? {
                Next::Cluster(next) => next,
                Next::End => return Err(AxiomError::Corrupted),
            };
            at += 1;
        }
        self.inner.borrow_mut().cursor = Some((start, at, cluster));
        Ok(cluster)
    }

    /// Checks that a file's chain has exactly the clusters its size needs.
    fn validate_chain(&self, node: u64, entry: &Entry) -> Result<(), AxiomError> {
        if self.inner.borrow().validated.contains(&node) {
            return Ok(());
        }
        let size = u64::from(entry.size);
        let needed = size.div_ceil(self.geometry.cluster_bytes());
        if needed > u64::from(self.geometry.clusters) {
            return Err(AxiomError::Corrupted);
        }
        if needed == 0 {
            // An empty file owns no clusters (its first cluster is ignored).
        } else {
            if !self.geometry.is_cluster(entry.first_cluster) {
                return Err(AxiomError::Corrupted);
            }
            let mut cluster = entry.first_cluster;
            for _ in 1..needed {
                cluster = match self.fat_entry(cluster)? {
                    Next::Cluster(next) => next,
                    Next::End => return Err(AxiomError::Corrupted),
                };
            }
            if self.fat_entry(cluster)? != Next::End {
                return Err(AxiomError::Corrupted);
            }
        }
        let mut inner = self.inner.borrow_mut();
        let slot = inner.next_validated;
        inner.validated[slot] = node;
        inner.next_validated = (slot + 1) % VALIDATED;
        Ok(())
    }

    /// Calls `visit` for each presented entry of the directory starting at
    /// `start`, in disk order, until it returns `true`. Bounded by
    /// `MAX_DIRECTORY_BYTES`.
    fn scan(&self, start: u32, mut visit: impl FnMut(&Entry) -> bool) -> Result<(), AxiomError> {
        if !self.geometry.is_cluster(start) {
            return Err(AxiomError::Corrupted);
        }
        let per_cluster = u64::from(self.geometry.sectors_per_cluster);
        let max_clusters = (MAX_DIRECTORY_BYTES / self.geometry.cluster_bytes()).max(1);
        let mut long = LongName::new();
        let mut lfn = [0u64; LFN_MAX_ENTRIES];
        let mut lfn_count = 0;
        let mut cluster = start;
        for _ in 0..max_clusters {
            let first = self.geometry.cluster_sector(cluster);
            for sector in first..first + per_cluster {
                for slot in 0..SLOTS_PER_SECTOR {
                    let mut raw = [0u8; 32];
                    let at = slot as usize * 32;
                    self.with_sector(sector, |bytes| raw.copy_from_slice(&bytes[at..at + 32]))?;
                    match raw[0] {
                        0x00 => return Ok(()),
                        0xe5 => {
                            long.reset();
                            lfn_count = 0;
                            continue;
                        }
                        _ => {}
                    }
                    let attr = raw[11];
                    let location = (sector << 4) | slot;
                    if attr & 0x3f == ATTR_LONG_NAME {
                        long.feed(&raw);
                        if raw[0] & 0x40 != 0 {
                            lfn_count = 0;
                        }
                        if let Some(entry) = lfn.get_mut(lfn_count) {
                            *entry = location;
                            lfn_count += 1;
                        }
                        continue;
                    }
                    if attr & ATTR_VOLUME_ID != 0 || raw[0] == b'.' {
                        long.reset();
                        lfn_count = 0;
                        continue;
                    }
                    let mut entry = Entry {
                        name: [0; MAX_NAME],
                        name_len: 0,
                        attr,
                        lfn,
                        lfn_count: 0,
                        kind: if attr & ATTR_DIRECTORY != 0 {
                            NodeKind::Directory
                        } else {
                            NodeKind::File
                        },
                        first_cluster: (u32::from(u16_at(&raw, 20)) << 16)
                            | u32::from(u16_at(&raw, 26)),
                        size: u32_at(&raw, 28),
                        location,
                    };
                    let name_len = match long.take(&raw[..11], &mut entry.name) {
                        Some(len) => {
                            entry.lfn_count = lfn_count;
                            Some(len)
                        }
                        None => short_name(&raw, &mut entry.name),
                    };
                    lfn_count = 0;
                    let Some(name_len) = name_len else {
                        continue; // No presentable name: hidden.
                    };
                    entry.name_len = name_len;
                    if visit(&entry) {
                        return Ok(());
                    }
                }
            }
            cluster = match self.fat_entry(cluster)? {
                Next::Cluster(next) => next,
                Next::End => return Ok(()),
            };
        }
        // Still going past the largest legal directory: a loop or garbage.
        Err(AxiomError::Corrupted)
    }

    /// The entry at a node id (not the root).
    fn entry(&self, node: u64) -> Result<Entry, AxiomError> {
        let sector = node >> 4;
        let slot = (node & 0xf) as usize;
        let data_end = u64::from(self.geometry.total_sectors);
        if sector < u64::from(self.geometry.data_start) || sector >= data_end {
            return Err(AxiomError::NotFound);
        }
        let mut raw = [0u8; 32];
        self.with_sector(sector, |bytes| {
            raw.copy_from_slice(&bytes[slot * 32..slot * 32 + 32])
        })?;
        let attr = raw[11];
        if raw[0] == 0
            || raw[0] == 0xe5
            || attr & 0x3f == ATTR_LONG_NAME
            || attr & ATTR_VOLUME_ID != 0
        {
            return Err(AxiomError::NotFound);
        }
        Ok(Entry {
            name: [0; MAX_NAME],
            name_len: 0,
            attr,
            lfn: [0; LFN_MAX_ENTRIES],
            lfn_count: 0,
            kind: if attr & ATTR_DIRECTORY != 0 {
                NodeKind::Directory
            } else {
                NodeKind::File
            },
            first_cluster: (u32::from(u16_at(&raw, 20)) << 16) | u32::from(u16_at(&raw, 26)),
            size: u32_at(&raw, 28),
            location: node,
        })
    }

    /// The first cluster of a directory node.
    fn directory(&self, node: u64) -> Result<u32, AxiomError> {
        if node == ROOT {
            return Ok(self.geometry.root_cluster);
        }
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::Directory {
            return Err(AxiomError::NotDirectory);
        }
        if !self.geometry.is_cluster(entry.first_cluster) {
            return Err(AxiomError::Corrupted);
        }
        Ok(entry.first_cluster)
    }

    fn read_file(&self, node: u64, offset: u64, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        self.validate_chain(node, &entry)?;
        let size = u64::from(entry.size);
        let count = (buffer.len() as u64).min(size.saturating_sub(offset)) as usize;
        let cluster_bytes = self.geometry.cluster_bytes();
        let mut done = 0;
        while done < count {
            let position = offset + done as u64;
            let cluster = self.cluster_at(entry.first_cluster, position / cluster_bytes)?;
            let within = position % cluster_bytes;
            let take = (cluster_bytes - within).min((count - done) as u64) as usize;
            let sector = self.geometry.cluster_sector(cluster) + within / SECTOR_SIZE as u64;
            let skip = (within % SECTOR_SIZE as u64) as usize;
            let out = &mut buffer[done..done + take];
            let mut inner = self.inner.borrow_mut();
            if skip == 0 && take >= SECTOR_SIZE {
                // Whole sectors straight into the caller's buffer.
                let whole = take / SECTOR_SIZE * SECTOR_SIZE;
                inner.requests += 1;
                inner.disk.read(sector, &mut out[..whole])?;
                done += whole;
            } else {
                let mut bounce = [0u8; SECTOR_SIZE];
                inner.requests += 1;
                inner.disk.read(sector, &mut bounce)?;
                let piece = take.min(SECTOR_SIZE - skip);
                out[..piece].copy_from_slice(&bounce[skip..skip + piece]);
                done += piece;
            }
        }
        Ok(count)
    }
}

impl<D: Disk> FileSystem for Fat32<D> {
    fn root(&self) -> NodeId {
        NodeId::from_raw(ROOT)
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        let start = self.directory(dir.to_raw())?;
        let mut found = None;
        self.scan(start, |entry| {
            let hit = entry.name().eq_ignore_ascii_case(name.as_bytes());
            if hit {
                found = Some(entry.location);
            }
            hit
        })?;
        found.map(NodeId::from_raw).ok_or(AxiomError::NotFound)
    }

    fn open(&mut self, node: NodeId) -> Result<(), AxiomError> {
        let raw = node.to_raw();
        if raw != ROOT {
            let entry = self.entry(raw)?;
            match entry.kind {
                NodeKind::File => self.validate_chain(raw, &entry)?,
                NodeKind::Directory => {
                    self.directory(raw)?;
                }
            }
        }
        let mut inner = self.inner.borrow_mut();
        if let Some(pin) = inner.pins.iter_mut().find(|(pinned, _)| *pinned == raw) {
            pin.1 = pin.1.checked_add(1).ok_or(AxiomError::Busy)?;
        } else if inner.pins.len() < MAX_PINNED {
            // Within the capacity reserved at mount: never reallocates.
            inner.pins.push((raw, 1));
        } else {
            return Err(AxiomError::Busy);
        }
        Ok(())
    }

    fn close(&mut self, node: NodeId) {
        let raw = node.to_raw();
        let mut inner = self.inner.borrow_mut();
        if let Some(index) = inner.pins.iter().position(|(pinned, _)| *pinned == raw) {
            let pin = &mut inner.pins[index];
            pin.1 -= 1;
            if pin.1 == 0 {
                inner.pins.swap_remove(index);
            }
        }
    }

    fn stat(&self, node: NodeId) -> Result<Stat, AxiomError> {
        let raw = node.to_raw();
        let (kind, size) = if raw == ROOT {
            (NodeKind::Directory, None)
        } else {
            let entry = self.entry(raw)?;
            (entry.kind, Some(entry.size))
        };
        match kind {
            NodeKind::File => {
                let size = u64::from(size.unwrap_or(0));
                if size.div_ceil(self.geometry.cluster_bytes()) > u64::from(self.geometry.clusters)
                {
                    return Err(AxiomError::Corrupted);
                }
                Ok(Stat { kind, size })
            }
            NodeKind::Directory => {
                let start = self.directory(raw)?;
                let mut entries = 0u64;
                self.scan(start, |_| {
                    entries += 1;
                    false
                })?;
                Ok(Stat {
                    kind,
                    size: entries,
                })
            }
        }
    }

    fn read(&self, node: NodeId, offset: u64, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        if node.to_raw() == ROOT {
            return Err(AxiomError::IsDirectory);
        }
        self.read_file(node.to_raw(), offset, buffer)
    }

    fn create(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.mutate(|fs| fs.create_file(dir.to_raw(), name))
            .map(NodeId::from_raw)
    }

    fn mkdir(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.mutate(|fs| fs.make_directory(dir.to_raw(), name))
            .map(NodeId::from_raw)
    }

    fn write(&mut self, node: NodeId, offset: u64, data: &[u8]) -> Result<usize, AxiomError> {
        self.mutate(|fs| fs.write_file(node.to_raw(), offset, data))
    }

    fn truncate(&mut self, node: NodeId, size: u64) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.truncate_file(node.to_raw(), size))
    }

    fn unlink(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.remove(dir.to_raw(), name, NodeKind::File))
    }

    fn rmdir(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.remove(dir.to_raw(), name, NodeKind::Directory))
    }

    fn rename(
        &mut self,
        from_dir: NodeId,
        from_name: &str,
        to_dir: NodeId,
        to_name: &str,
    ) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.move_entry(from_dir.to_raw(), from_name, to_dir.to_raw(), to_name))
    }

    fn sync(&mut self, _node: NodeId) -> Result<(), AxiomError> {
        Fat32::sync(self)
    }

    fn readdir(
        &self,
        dir: NodeId,
        index: usize,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
        let start = self.directory(dir.to_raw())?;
        let mut seen = 0;
        let mut found = None;
        self.scan(start, |entry| {
            if seen == index {
                found = Some(*entry);
                return true;
            }
            seen += 1;
            false
        })?;
        let Some(entry) = found else {
            return Ok(None);
        };
        name.get_mut(..entry.name_len)
            .ok_or(AxiomError::InvalidArgument)?
            .copy_from_slice(entry.name());
        Ok(Some((entry.kind, entry.name_len)))
    }
}

mod write;

pub use write::{CheckError, Report};

#[cfg(test)]
mod tests;
