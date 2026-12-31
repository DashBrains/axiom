//! A FAT32 backend for the VFS: read-only by default, and writable on a
//! writable disk that was cleanly unmounted.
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
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt;

use abi::AxiomError;
use abi::fs::MAX_NAME;
use vfs::{EntryName, FileSystem, NodeId, NodeKind, Position, Stat};

/// A little-endian `u16` at a literal offset of a fixed-size array.
macro_rules! le16 {
    ($bytes:expr, $at:literal) => {
        u16::from_le_bytes([$bytes[$at], $bytes[$at + 1]])
    };
}

/// A little-endian `u32` at a literal offset of a fixed-size array.
macro_rules! le32 {
    ($bytes:expr, $at:literal) => {
        u32::from_le_bytes([
            $bytes[$at],
            $bytes[$at + 1],
            $bytes[$at + 2],
            $bytes[$at + 3],
        ])
    };
}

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
    /// `MAX_READ_SECTORS` long.
    ///
    /// # Errors
    ///
    /// `Io` if the device fails.
    fn read(&mut self, first: u64, buffer: &mut [u8]) -> Result<(), AxiomError>;

    /// The disk's size in sectors.
    fn sectors(&self) -> u64;

    /// Writes whole sectors, under the same limits as `read`. A disk that is
    /// not `writable` never sees a write.
    ///
    /// # Errors
    ///
    /// `Io` if the device fails; `Unsupported` by default.
    fn write(&mut self, _first: u64, _buffer: &[u8]) -> Result<(), AxiomError> {
        Err(AxiomError::Unsupported)
    }

    /// Makes completed writes durable.
    ///
    /// # Errors
    ///
    /// `Io` if the device fails.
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

impl fmt::Display for MountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Io => "the boot sector could not be read",
            Self::NotBootSector => "not a boot sector",
            Self::SectorSize => "sectors are not 512 bytes",
            Self::ClusterSize => "the cluster size is not a power of two up to 64 sectors",
            Self::Layout => "no reserved sectors, or not one or two FATs",
            Self::NotFat32 => "not a FAT32 volume",
            Self::Truncated => "the volume is larger than the disk",
            Self::FatTooSmall => "the FAT cannot hold every cluster",
            Self::RootCluster => "the root directory's cluster is out of range",
            Self::Unsupported => "an unsupported version, or no active FAT",
            Self::OutOfMemory => "no memory for the sector cache",
        };

        f.write_str(message)
    }
}

impl core::error::Error for MountError {}

impl From<MountError> for AxiomError {
    fn from(error: MountError) -> Self {
        match error {
            MountError::Io => Self::Io,
            MountError::SectorSize | MountError::Unsupported => Self::Unsupported,
            MountError::OutOfMemory => Self::OutOfMemory,
            MountError::NotBootSector
            | MountError::ClusterSize
            | MountError::Layout
            | MountError::NotFat32
            | MountError::Truncated
            | MountError::FatTooSmall
            | MountError::RootCluster => Self::Corrupted,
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

/// Validates a boot sector against a disk of `disk_sectors` sectors.
///
/// # Errors
///
/// The [`MountError`] naming the first field that is not a FAT32 volume's.
pub fn parse_boot_sector(
    sector: &[u8; SECTOR_SIZE],
    disk_sectors: u64,
) -> Result<Geometry, MountError> {
    let has_signature = sector[510..] == [0x55, 0xaa];
    let has_jump = (sector[0] == 0xeb && sector[2] == 0x90) || sector[0] == 0xe9;
    if !has_signature || !has_jump {
        return Err(MountError::NotBootSector);
    }
    if usize::from(le16!(sector, 11)) != SECTOR_SIZE {
        return Err(MountError::SectorSize);
    }

    let sectors_per_cluster = u32::from(sector[13]);
    if !sectors_per_cluster.is_power_of_two() || usize::from(sector[13]) > MAX_READ_SECTORS {
        return Err(MountError::ClusterSize);
    }
    let reserved = u32::from(le16!(sector, 14));
    let fats = u32::from(sector[16]);
    if reserved == 0 || !(1..=2).contains(&fats) {
        return Err(MountError::Layout);
    }
    if le16!(sector, 17) != 0 || le16!(sector, 19) != 0 || le16!(sector, 22) != 0 {
        return Err(MountError::NotFat32);
    }

    let total_sectors = le32!(sector, 32);
    let fat_sectors = le32!(sector, 36);
    if total_sectors == 0 || fat_sectors == 0 {
        return Err(MountError::NotFat32);
    }
    if u64::from(total_sectors) > disk_sectors {
        return Err(MountError::Truncated);
    }

    let flags = le16!(sector, 40);
    let active = if flags & 0x80 != 0 {
        u32::from(flags & 0xf)
    } else {
        0
    };
    if le16!(sector, 42) != 0 || active >= fats {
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

    let root_cluster = le32!(sector, 44);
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
        volume_id: le32!(sector, 67),
        label,
        reserved,
        fats,
        mirrored: flags & 0x80 == 0,
        fsinfo: match u32::from(le16!(sector, 48)) {
            fsinfo if fsinfo > 0 && fsinfo < reserved => Some(fsinfo),
            _ => None,
        },
    };
    if !geometry.is_cluster(root_cluster) {
        return Err(MountError::RootCluster);
    }
    Ok(geometry)
}

/// `value` as a `usize`, for sizes bounded by a cluster, a sector, or a
/// buffer.
fn to_usize(value: u64) -> Result<usize, AxiomError> {
    usize::try_from(value).map_err(|_| AxiomError::Corrupted)
}

/// FAT32 entries (4 bytes each) in one sector.
const FAT_ENTRIES_PER_SECTOR: u32 = 128;

/// Where a cluster's FAT entry lives: the sector within a FAT, and the
/// entry's index in that sector.
fn fat_slot(cluster: u32) -> (u64, usize) {
    let sector = u64::from(cluster / FAT_ENTRIES_PER_SECTOR);
    (sector, (cluster % FAT_ENTRIES_PER_SECTOR) as usize)
}

/// The FAT entry `index` of a FAT sector.
fn fat_word(sector: &[u8; SECTOR_SIZE], index: usize) -> Option<u32> {
    let (words, _) = sector.as_chunks::<4>();
    words.get(index).map(|word| u32::from_le_bytes(*word))
}

/// The bytes of FAT entry `index` of a FAT sector.
fn fat_word_mut(sector: &mut [u8; SECTOR_SIZE], index: usize) -> Option<&mut [u8; 4]> {
    sector.as_chunks_mut::<4>().0.get_mut(index)
}

const ENTRY_SIZE: usize = 32;
const SLOTS_PER_SECTOR: usize = SECTOR_SIZE / ENTRY_SIZE;

/// A directory slot's location, which is also its node id: the sector
/// number in the high bits, the slot in the low four.
fn slot_location(sector: u64, slot: usize) -> u64 {
    (sector << 4) | slot as u64
}

/// The sector and slot of a location made by [`slot_location`].
fn split_location(location: u64) -> (u64, usize) {
    let slot = location.to_le_bytes()[0] & 0xf;
    (location >> 4, usize::from(slot))
}

const ATTR_LONG_NAME: u8 = 0x0f;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const LFN_UNITS: usize = 13;
const LFN_MAX_ENTRIES: usize = 20;
/// Set in the ordinal of the long-name entry that holds the name's end.
const LFN_LAST: u8 = 0x40;
const DELETED: u8 = 0xe5;

/// A 32-byte directory slot, as stored.
#[derive(Clone, Copy)]
struct RawEntry([u8; ENTRY_SIZE]);

impl RawEntry {
    /// Slot `slot` of a directory sector.
    fn in_sector(sector: &[u8; SECTOR_SIZE], slot: usize) -> Option<Self> {
        let (slots, _) = sector.as_chunks::<ENTRY_SIZE>();
        slots.get(slot).copied().map(Self)
    }

    /// The first byte: 0 ends the directory, [`DELETED`] marks a free slot,
    /// and in a short entry it starts the name.
    fn first_byte(&self) -> u8 {
        self.0[0]
    }

    fn attr(&self) -> u8 {
        self.0[11]
    }

    /// Byte 12: the NT case flags of a short entry, the type (0) of a
    /// long-name entry.
    fn case_flags(&self) -> u8 {
        self.0[12]
    }

    /// The checksum of the short name that a long-name entry belongs to.
    fn lfn_checksum(&self) -> u8 {
        self.0[13]
    }

    fn short_name(&self) -> [u8; 11] {
        let mut name = [0; 11];
        name.copy_from_slice(&self.0[..11]);
        name
    }

    fn cluster_low(&self) -> u16 {
        le16!(self.0, 26)
    }

    fn first_cluster(&self) -> u32 {
        (u32::from(le16!(self.0, 20)) << 16) | u32::from(self.cluster_low())
    }

    fn size(&self) -> u32 {
        le32!(self.0, 28)
    }

    fn is_long_name(&self) -> bool {
        self.attr() & 0x3f == ATTR_LONG_NAME
    }

    fn is_volume_label(&self) -> bool {
        self.attr() & ATTR_VOLUME_ID != 0
    }

    fn kind(&self) -> NodeKind {
        if self.attr() & ATTR_DIRECTORY != 0 {
            NodeKind::Directory
        } else {
            NodeKind::File
        }
    }

    /// The 13 UTF-16 units a long-name entry holds, in three runs.
    fn name_units(&self) -> [u16; LFN_UNITS] {
        let runs = [&self.0[1..11], &self.0[14..26], &self.0[28..32]];
        let pairs = runs.into_iter().flat_map(|run| run.as_chunks::<2>().0);
        let mut units = [0; LFN_UNITS];
        for (unit, pair) in units.iter_mut().zip(pairs) {
            *unit = u16::from_le_bytes(*pair);
        }
        units
    }

    fn set_name_units(&mut self, units: [u16; LFN_UNITS]) {
        let mut units = units.into_iter();
        store_units(&mut self.0[1..11], &mut units);
        store_units(&mut self.0[14..26], &mut units);
        store_units(&mut self.0[28..32], &mut units);
    }

    fn set_first_cluster(&mut self, cluster: u32) {
        let [low0, low1, high0, high1] = cluster.to_le_bytes();
        self.0[20] = high0;
        self.0[21] = high1;
        self.0[26] = low0;
        self.0[27] = low1;
    }

    fn set_size(&mut self, size: u32) {
        self.0[28..32].copy_from_slice(&size.to_le_bytes());
    }

    fn mark_deleted(&mut self) {
        self.0[0] = DELETED;
    }
}

/// Fills `run` with the next units of `units`, as little-endian pairs.
fn store_units(run: &mut [u8], units: &mut impl Iterator<Item = u16>) {
    for (pair, unit) in run.as_chunks_mut::<2>().0.iter_mut().zip(units) {
        *pair = unit.to_le_bytes();
    }
}

/// Where a file's data starts and how long it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Contents {
    first_cluster: u32,
    size: u32,
}

/// What a FAT entry says about the next cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Cluster(u32),
    End,
}

/// A directory entry's fixed metadata (without its name or long-name slots).
#[derive(Clone, Copy, Debug)]
struct Entry {
    /// The attribute byte.
    attr: u8,
    kind: NodeKind,
    first_cluster: u32,
    size: u32,
    location: u64,
}

impl Entry {
    /// The entry in a short slot.
    fn from_raw(raw: &RawEntry, location: u64) -> Self {
        Self {
            attr: raw.attr(),
            kind: raw.kind(),
            first_cluster: raw.first_cluster(),
            size: raw.size(),
            location,
        }
    }

    fn contents(&self) -> Contents {
        Contents {
            first_cluster: self.first_cluster,
            size: self.size,
        }
    }
}

/// One presented directory entry seen during [`Fat32::scan`].
struct Visited<'a> {
    entry: Entry,
    name: &'a [u8],
    lfn: &'a [u64],
}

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

    fn feed(&mut self, raw: &RawEntry) {
        let ordinal = raw.first_byte();
        let number = ordinal & 0x1f;
        let valid_number = (1..=LFN_MAX_ENTRIES).contains(&usize::from(number));
        let valid_shape = raw.case_flags() == 0 && raw.cluster_low() == 0 && valid_number;
        if !valid_shape {
            self.reset();
            return;
        }

        if ordinal & LFN_LAST != 0 {
            self.count = number;
            self.checksum = raw.lfn_checksum();
            self.complete = false;
        } else if self.expected == 0
            || number != self.expected
            || raw.lfn_checksum() != self.checksum
        {
            self.reset();
            return;
        }

        let base = usize::from(number - 1) * LFN_UNITS;
        let Some(target) = self.units.get_mut(base..base + LFN_UNITS) else {
            self.reset();
            return;
        };
        target.copy_from_slice(&raw.name_units());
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

        let units = self.units.get(..usize::from(self.count) * LFN_UNITS)?;
        let name_units = units.iter().copied().take_while(|&unit| unit != 0);
        let mut len = 0;
        for decoded in char::decode_utf16(name_units) {
            let c = decoded.ok()?;
            let mut buffer = [0u8; 4];
            let bytes = c.encode_utf8(&mut buffer).as_bytes();
            out.get_mut(len..len + bytes.len())?.copy_from_slice(bytes);
            len += bytes.len();
        }
        let name = core::str::from_utf8(out.get(..len)?).ok()?;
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
fn short_name(raw: &RawEntry, out: &mut [u8; MAX_NAME]) -> Option<usize> {
    let flags = raw.case_flags();
    let name = raw.short_name();
    let (base_field, ext_field) = name.split_at(8);
    let base = base_field
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let ext = ext_field
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(0, |i| i + 1);
    let printable = name.iter().all(|&b| (0x21..0x7f).contains(&b) || b == b' ');
    if base == 0 || !printable {
        return None;
    }

    let mut len = 0;
    let mut push = |byte: u8, lower: bool| -> Option<()> {
        *out.get_mut(len)? = if lower {
            byte.to_ascii_lowercase()
        } else {
            byte
        };
        len += 1;
        Some(())
    };
    for &byte in base_field.iter().take(base) {
        push(byte, flags & 0x08 != 0)?;
    }
    if ext > 0 {
        push(b'.', false)?;
        for &byte in ext_field.iter().take(ext) {
            push(byte, flags & 0x10 != 0)?;
        }
    }

    let name = core::str::from_utf8(out.get(..len)?).ok()?;
    (vfs::path::is_valid_name(name) && !name.contains(['\\', ':', '*', '?', '"', '<', '>', '|']))
        .then_some(len)
}

/// One cached sector.
#[derive(Clone)]
struct CacheLine {
    /// The sector held, or `u64::MAX` for none.
    sector: u64,
    /// The cache clock at the last use, for least-recently-used eviction.
    stamp: u64,
    data: [u8; SECTOR_SIZE],
}

struct Cache {
    /// Exactly `CACHE_SECTORS` lines, on the heap (8 KiB is too much for a
    /// kernel stack).
    lines: Vec<CacheLine>,
    clock: u64,
}

/// A bounded memo of files whose chains were fully checked.
const VALIDATED: usize = 8;

struct Inner<D> {
    disk: D,
    cache: Cache,
    /// Last position found in a chain: (start cluster, index, cluster).
    cursor: Option<(u32, u64, u32)>,
    /// The most recent files whose chains were checked, oldest first.
    validated: [u64; VALIDATED],
    /// Open nodes and their pin counts (at most `MAX_PINNED` nodes).
    pins: Vec<Pin>,
    /// Active detached chains keep the volume unclean across syncs.
    growths: usize,
    /// A clean flag to restore when the last staged chain is resolved.
    sync_deferred: bool,
    requests: u64,
    mode: Mode,
    /// A write failed: refuse further writes until remounted (V14).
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

struct Pin {
    node: u64,
    count: u32,
    /// Content changes made through any description of this node.
    version: u64,
}

/// Most distinct open nodes.
pub const MAX_PINNED: usize = 128;

/// Whether the volume accepts writes, and if not, why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    ReadWrite,
    /// The disk refuses writes (attached read-only, or not the data disk).
    ReadOnlyDevice,
    /// The volume was not cleanly unmounted: its FAT clean flag is clear.
    /// Writes stay refused until a host tool repairs it.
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

/// The cache line holding `sector`, reading it if needed.
fn load<D: Disk>(inner: &mut Inner<D>, sector: u64) -> Result<usize, AxiomError> {
    let Inner {
        disk,
        cache,
        requests,
        ..
    } = inner;
    cache.clock += 1;
    let clock = cache.clock;

    let hit = cache.lines.iter().position(|line| line.sector == sector);
    let slot = match hit {
        Some(slot) => slot,
        None => {
            let (slot, _) = cache
                .lines
                .iter()
                .enumerate()
                .min_by_key(|(_, line)| line.stamp)
                .ok_or(AxiomError::OutOfMemory)?;
            let line = cache.lines.get_mut(slot).ok_or(AxiomError::OutOfMemory)?;

            // Forget the line first, so a failed read leaves no stale data.
            line.sector = u64::MAX;
            *requests += 1;
            disk.read(sector, &mut line.data)?;
            line.sector = sector;
            slot
        }
    };

    let line = cache.lines.get_mut(slot).ok_or(AxiomError::OutOfMemory)?;
    line.stamp = clock;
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
    ///
    /// # Errors
    ///
    /// The [`MountError`] for a boot sector that is unreadable or not a
    /// FAT32 volume's, or for memory that cannot be reserved.
    pub fn mount(mut disk: D) -> Result<Self, MountError> {
        let mut sector = [0u8; SECTOR_SIZE];
        disk.read(0, &mut sector).map_err(|_| MountError::Io)?;
        let geometry = parse_boot_sector(&sector, disk.sectors())?;

        let mut lines = Vec::new();
        lines
            .try_reserve_exact(CACHE_SECTORS)
            .map_err(|_| MountError::OutOfMemory)?;
        lines.resize(
            CACHE_SECTORS,
            CacheLine {
                sector: u64::MAX,
                stamp: 0,
                data: [0; SECTOR_SIZE],
            },
        );
        let mut pins = Vec::new();
        pins.try_reserve_exact(MAX_PINNED)
            .map_err(|_| MountError::OutOfMemory)?;

        let volume = Self {
            geometry,
            inner: RefCell::new(Inner {
                disk,
                cache: Cache { lines, clock: 0 },
                cursor: None,
                validated: [u64::MAX; VALIDATED],
                pins,
                growths: 0,
                sync_deferred: false,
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

    /// Whether the volume is marked unclean until the next [`sync`](Self::sync).
    pub fn dirty(&self) -> bool {
        self.inner.borrow().dirty
    }

    /// Whether `node` is open.
    fn pinned(&self, node: u64) -> bool {
        self.inner.borrow().pins.iter().any(|pin| pin.node == node)
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    pub fn usage(&self) -> Usage {
        let inner = self.inner.borrow();
        Usage {
            pins: inner.pins.iter().map(|pin| pin.count as usize).sum(),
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
            .lines
            .get(slot)
            .map(|line| f(&line.data))
            .ok_or(AxiomError::OutOfMemory)
    }

    /// The raw directory slot `slot` of `sector`.
    fn read_slot(&self, sector: u64, slot: usize) -> Result<RawEntry, AxiomError> {
        self.with_sector(sector, |bytes| RawEntry::in_sector(bytes, slot))?
            .ok_or(AxiomError::Corrupted)
    }

    fn fat_entry(&self, cluster: u32) -> Result<Next, AxiomError> {
        let value = self.raw_fat(cluster)? & 0x0fff_ffff;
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

        // An empty file owns no clusters (its first cluster is ignored).
        if needed > 0 {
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
        inner.validated.rotate_left(1);
        let [.., newest] = &mut inner.validated;
        *newest = node;
        Ok(())
    }

    /// Calls `visit` for each presented entry of the directory starting at
    /// `start`, in disk order, until it returns `true`. Bounded by
    /// `MAX_DIRECTORY_BYTES`.
    fn scan(
        &self,
        start: u32,
        mut visit: impl FnMut(&Visited<'_>) -> bool,
    ) -> Result<(), AxiomError> {
        if !self.geometry.is_cluster(start) {
            return Err(AxiomError::Corrupted);
        }
        let per_cluster = u64::from(self.geometry.sectors_per_cluster);
        let max_clusters = (MAX_DIRECTORY_BYTES / self.geometry.cluster_bytes()).max(1);
        let mut long = LongName::new();
        let mut lfn = [0u64; LFN_MAX_ENTRIES];
        let mut lfn_count = 0;
        let mut name = [0u8; MAX_NAME];
        let mut cluster = start;

        for _ in 0..max_clusters {
            let first = self.geometry.cluster_sector(cluster);
            for sector in first..first + per_cluster {
                for slot in 0..SLOTS_PER_SECTOR {
                    let raw = self.read_slot(sector, slot)?;
                    match raw.first_byte() {
                        0x00 => return Ok(()),
                        DELETED => {
                            long.reset();
                            lfn_count = 0;
                            continue;
                        }
                        _ => {}
                    }

                    let location = slot_location(sector, slot);
                    if raw.is_long_name() {
                        long.feed(&raw);
                        if raw.first_byte() & LFN_LAST != 0 {
                            lfn_count = 0;
                        }
                        if let Some(entry) = lfn.get_mut(lfn_count) {
                            *entry = location;
                            lfn_count += 1;
                        }
                        continue;
                    }
                    if raw.is_volume_label() || raw.first_byte() == b'.' {
                        long.reset();
                        lfn_count = 0;
                        continue;
                    }

                    let (name_len, entry_lfn_count) = match long.take(&raw.short_name(), &mut name)
                    {
                        Some(len) => (Some(len), lfn_count),
                        None => (short_name(&raw, &mut name), 0),
                    };
                    lfn_count = 0;
                    let Some(name_len) = name_len else {
                        continue; // No presentable name: hidden.
                    };
                    let visited = Visited {
                        entry: Entry::from_raw(&raw, location),
                        name: name.get(..name_len).unwrap_or(&[]),
                        lfn: lfn.get(..entry_lfn_count).unwrap_or(&[]),
                    };
                    if visit(&visited) {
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
        let (sector, slot) = split_location(node);
        let data_end = u64::from(self.geometry.total_sectors);
        if sector < u64::from(self.geometry.data_start) || sector >= data_end {
            return Err(AxiomError::NotFound);
        }

        let raw = self.read_slot(sector, slot)?;
        let unused = matches!(raw.first_byte(), 0 | DELETED);
        if unused || raw.is_long_name() || raw.is_volume_label() {
            return Err(AxiomError::NotFound);
        }
        Ok(Entry::from_raw(&raw, node))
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

    fn read_file(&self, at: Position, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        let node = at.node.to_raw();
        let entry = self.entry(node)?;
        if entry.kind != NodeKind::File {
            return Err(AxiomError::IsDirectory);
        }
        self.validate_chain(node, &entry)?;

        let size = u64::from(entry.size);
        let available = usize::try_from(size.saturating_sub(at.offset)).unwrap_or(usize::MAX);
        let count = buffer.len().min(available);
        let cluster_bytes = self.geometry.cluster_bytes();
        let mut done = 0;
        while done < count {
            let position = at.offset + done as u64;
            let cluster = self.cluster_at(entry.first_cluster, position / cluster_bytes)?;
            let within = position % cluster_bytes;
            let take = to_usize(cluster_bytes - within)?.min(count - done);
            let sector = self.geometry.cluster_sector(cluster) + within / SECTOR_SIZE as u64;
            let skip = to_usize(within % SECTOR_SIZE as u64)?;
            let out = buffer
                .get_mut(done..done + take)
                .ok_or(AxiomError::InvalidArgument)?;

            let mut inner = self.inner.borrow_mut();
            if skip == 0 && take >= SECTOR_SIZE {
                // Whole sectors straight into the caller's buffer.
                let whole = take / SECTOR_SIZE * SECTOR_SIZE;
                let direct = out.get_mut(..whole).ok_or(AxiomError::InvalidArgument)?;
                inner.requests += 1;
                inner.disk.read(sector, direct)?;
                done += whole;
            } else {
                let mut bounce = [0u8; SECTOR_SIZE];
                inner.requests += 1;
                inner.disk.read(sector, &mut bounce)?;
                let piece = take.min(SECTOR_SIZE - skip);
                let source = bounce
                    .get(skip..skip + piece)
                    .ok_or(AxiomError::InvalidArgument)?;
                out.get_mut(..piece)
                    .ok_or(AxiomError::InvalidArgument)?
                    .copy_from_slice(source);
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
        self.scan(start, |visited| {
            let hit = visited.name.eq_ignore_ascii_case(name.as_bytes());
            if hit {
                found = Some(visited.entry.location);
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
        if let Some(pin) = inner.pins.iter_mut().find(|pin| pin.node == raw) {
            pin.count = pin.count.checked_add(1).ok_or(AxiomError::Busy)?;
        } else if inner.pins.len() < MAX_PINNED {
            // Within the capacity reserved at mount: never reallocates.
            inner.pins.push(Pin {
                node: raw,
                count: 1,
                version: 0,
            });
        } else {
            return Err(AxiomError::Busy);
        }
        Ok(())
    }

    fn close(&mut self, node: NodeId) {
        let raw = node.to_raw();
        let mut inner = self.inner.borrow_mut();
        let Some(index) = inner.pins.iter().position(|pin| pin.node == raw) else {
            return;
        };
        let Some(pin) = inner.pins.get_mut(index) else {
            return;
        };

        pin.count -= 1;
        if pin.count == 0 {
            inner.pins.swap_remove(index);
        }
    }

    fn open_count(&self) -> usize {
        self.usage().pins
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

    fn read(&self, at: Position, buffer: &mut [u8]) -> Result<usize, AxiomError> {
        if at.node.to_raw() == ROOT {
            return Err(AxiomError::IsDirectory);
        }
        self.read_file(at, buffer)
    }

    fn create(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.mutate(|fs| fs.create_file(dir.to_raw(), name))
            .map(NodeId::from_raw)
    }

    fn mkdir(&mut self, dir: NodeId, name: &str) -> Result<NodeId, AxiomError> {
        self.mutate(|fs| fs.make_directory(dir.to_raw(), name))
            .map(NodeId::from_raw)
    }

    fn write(&mut self, at: Position, data: &[u8]) -> Result<usize, AxiomError> {
        self.mutate(|fs| fs.write_file(at, data))
    }

    fn truncate(&mut self, node: NodeId, size: u64) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.truncate_file(node.to_raw(), size))
    }

    fn unlink(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.remove(EntryName::new(dir, name), NodeKind::File))
    }

    fn rmdir(&mut self, dir: NodeId, name: &str) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.remove(EntryName::new(dir, name), NodeKind::Directory))
    }

    fn rename(&mut self, from: EntryName<'_>, to: EntryName<'_>) -> Result<(), AxiomError> {
        self.mutate(|fs| fs.move_entry(from, to))
    }

    fn sync(&mut self, _node: NodeId) -> Result<(), AxiomError> {
        Fat32::sync(self)
    }

    fn readdir(
        &self,
        at: Position,
        name: &mut [u8],
    ) -> Result<Option<(NodeKind, usize)>, AxiomError> {
        let start = self.directory(at.node.to_raw())?;
        let mut seen = 0;
        let mut found = None;
        self.scan(start, |visited| {
            if seen == at.offset {
                let result = match name.get_mut(..visited.name.len()) {
                    Some(target) => {
                        target.copy_from_slice(visited.name);
                        Ok((visited.entry.kind, visited.name.len()))
                    }
                    None => Err(AxiomError::InvalidArgument),
                };
                found = Some(result);
                return true;
            }
            seen += 1;
            false
        })?;

        found.transpose()
    }
}

mod write;
pub use write::{Growth, GrowthStep, Resize};

pub use write::{CheckError, Report};

#[cfg(test)]
mod tests;
