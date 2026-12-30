//! Memory objects and address spaces: the records, permissions, and flags of
//! the calls from [`crate::syscall::MEMORY_CREATE`] on (ADR 0045). All of
//! them are provisional.
//!
//! Sizes, lengths, offsets, and addresses are in bytes and are multiples of
//! the page size, except the address of a query. A range holds its start and
//! not its end. Records are little-endian.

use crate::Rights;

/// The rights `memory_create` accepts.
pub const OBJECT_RIGHTS: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::EXECUTE)
    .union(Rights::DUPLICATE)
    .union(Rights::TRANSFER);
/// Rights on the handle that `address_space_self` returns. It can be neither
/// copied nor sent, so it stays in the process.
pub const SPACE_RIGHTS: Rights = Rights::READ.union(Rights::WRITE);

/// [`MapRequest::flags`]: map inside reserved ranges, at a fixed address.
pub const MAP_IN_RESERVED: u32 = 1;
/// The flag of `address_space_unmap`: the whole range is one reservation
/// afterward.
pub const UNMAP_TO_RESERVED: u32 = 1;

/// The kind of an ordinary memory object, whose pages are all committed when
/// it is created. Other values are reserved.
pub const KIND_ANONYMOUS: u32 = 1;
/// The cache mode of ordinary memory, which every object has. The mode belongs
/// to the object, so all mappings of a page agree on it.
pub const CACHE_NORMAL: u32 = 0;
/// Reserved for device memory. No call accepts or returns it.
pub const CACHE_UNCACHED: u32 = 1;
/// Reserved for device memory. No call accepts or returns it.
pub const CACHE_WRITE_COMBINING: u32 = 2;

/// [`RegionInfo::state`]: nothing uses the range.
pub const STATE_FREE: u32 = 1;
/// [`RegionInfo::state`]: the range has no memory, and the kernel never
/// chooses an address in it.
pub const STATE_RESERVED: u32 = 2;
/// [`RegionInfo::state`]: the range shows part of an object.
pub const STATE_MAPPED: u32 = 3;

/// What a program can do with the pages of a mapping. The kernel accepts the
/// sets in [`is_mappable`](Self::is_mappable) as permissions, and
/// [`is_maximum`](Self::is_maximum) says what the maximum can be.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Permissions(u32);

impl Permissions {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1);
    pub const WRITE: Self = Self(2);
    pub const EXECUTE: Self = Self(4);
    pub const READ_WRITE: Self = Self(1 | 2);
    pub const READ_EXECUTE: Self = Self(1 | 4);
    const ALL: Self = Self(1 | 2 | 4);

    /// Permissions from raw bits, or `None` if any unknown bit is set.
    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL.0 != 0 {
            return None;
        }

        Some(Self(bits))
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether every permission in `other` is present.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether this can be the maximum of a mapping: write and execute both
    /// need read.
    pub const fn is_maximum(self) -> bool {
        self.0 == 0 || self.contains(Self::READ)
    }

    /// Whether pages can have these permissions: a possible maximum without
    /// both write and execute.
    pub const fn is_mappable(self) -> bool {
        self.is_maximum() && !(self.contains(Self::WRITE) && self.contains(Self::EXECUTE))
    }

    /// The rights that a handle to the object needs for a mapping with this
    /// maximum.
    pub const fn rights(self) -> Rights {
        let mut rights = Rights::NONE;
        if self.contains(Self::READ) {
            rights = rights.union(Rights::READ);
        }
        if self.contains(Self::WRITE) {
            rights = rights.union(Rights::WRITE);
        }
        if self.contains(Self::EXECUTE) {
            rights = rights.union(Rights::EXECUTE);
        }
        rights
    }
}

/// What `address_space_map` does.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MapRequest {
    /// The memory object's handle, widened.
    pub object: u64,
    /// Where the mapping starts in the object.
    pub offset: u64,
    pub length: u64,
    /// A fixed address, or 0 for the kernel to choose.
    pub address: u64,
    /// [`Permissions`] bits.
    pub permissions: u32,
    /// The highest [`Permissions`] the mapping can ever have. Write and
    /// execute can both be present here.
    pub maximum: u32,
    /// [`MAP_IN_RESERVED`] or 0.
    pub flags: u32,
    /// 0.
    pub reserved: u32,
}

impl MapRequest {
    pub const SIZE: usize = 48;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.object);
        record.long(self.offset);
        record.long(self.length);
        record.long(self.address);
        record.word(self.permissions);
        record.word(self.maximum);
        record.word(self.flags);
        record.word(self.reserved);
        record.bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            object: record.long(),
            offset: record.long(),
            length: record.long(),
            address: record.long(),
            permissions: record.word(),
            maximum: record.word(),
            flags: record.word(),
            reserved: record.word(),
        }
    }
}

/// The whole range around an address. For a free or reserved range, the
/// offset and every field after `state` are 0. A program ignores `reserved`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RegionInfo {
    pub start: u64,
    pub length: u64,
    /// Where the range starts in the object.
    pub offset: u64,
    /// [`STATE_FREE`], [`STATE_RESERVED`], or [`STATE_MAPPED`].
    pub state: u32,
    /// [`Permissions`] bits.
    pub permissions: u32,
    /// [`Permissions`] bits.
    pub maximum: u32,
    pub kind: u32,
    pub cache_mode: u32,
    pub reserved: u32,
}

impl RegionInfo {
    pub const SIZE: usize = 48;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.start);
        record.long(self.length);
        record.long(self.offset);
        record.word(self.state);
        record.word(self.permissions);
        record.word(self.maximum);
        record.word(self.kind);
        record.word(self.cache_mode);
        record.word(self.reserved);
        record.bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            start: record.long(),
            length: record.long(),
            offset: record.long(),
            state: record.word(),
            permissions: record.word(),
            maximum: record.word(),
            kind: record.word(),
            cache_mode: record.word(),
            reserved: record.word(),
        }
    }
}

/// The limits of an address space, and how much of it is mapped. A program
/// ignores `reserved`.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct AddressSpaceInfo {
    pub lowest: u64,
    pub end: u64,
    pub mapped: u64,
    pub page_size: u32,
    pub reserved: u32,
}

impl AddressSpaceInfo {
    pub const SIZE: usize = 32;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.lowest);
        record.long(self.end);
        record.long(self.mapped);
        record.word(self.page_size);
        record.word(self.reserved);
        record.bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            lowest: record.long(),
            end: record.long(),
            mapped: record.long(),
            page_size: record.word(),
            reserved: record.word(),
        }
    }
}

/// A memory object. A program ignores `reserved` and unknown flags.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MemoryInfo {
    pub size: u64,
    /// Bytes that the kernel has promised and accounted for.
    pub committed: u64,
    pub kind: u32,
    pub cache_mode: u32,
    /// 1 if a page may depend on a pager. No such object exists yet.
    pub flags: u32,
    pub reserved: u32,
}

impl MemoryInfo {
    pub const SIZE: usize = 32;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut record = Writer::new();
        record.long(self.size);
        record.long(self.committed);
        record.word(self.kind);
        record.word(self.cache_mode);
        record.word(self.flags);
        record.word(self.reserved);
        record.bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let mut record = Reader::new(bytes);
        Self {
            size: record.long(),
            committed: record.long(),
            kind: record.word(),
            cache_mode: record.word(),
            flags: record.word(),
            reserved: record.word(),
        }
    }
}

/// Fills a record of `N` bytes field by field.
struct Writer<const N: usize> {
    bytes: [u8; N],
    at: usize,
}

impl<const N: usize> Writer<N> {
    const fn new() -> Self {
        Self {
            bytes: [0; N],
            at: 0,
        }
    }

    fn long(&mut self, value: u64) {
        self.put(value.to_le_bytes());
    }

    fn word(&mut self, value: u32) {
        self.put(value.to_le_bytes());
    }

    /// A field past the end would be a layout mistake. The layout tests
    /// compare every field, so they would catch it.
    fn put<const M: usize>(&mut self, field: [u8; M]) {
        if let Some(slot) = self.bytes.get_mut(self.at..self.at + M) {
            slot.copy_from_slice(&field);
        }
        self.at += M;
    }
}

/// Reads a record of `N` bytes field by field.
struct Reader<'a, const N: usize> {
    bytes: &'a [u8; N],
    at: usize,
}

impl<'a, const N: usize> Reader<'a, N> {
    const fn new(bytes: &'a [u8; N]) -> Self {
        Self { bytes, at: 0 }
    }

    fn long(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }

    fn word(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }

    /// See [`Writer::put`] for a field past the end.
    fn take<const M: usize>(&mut self) -> [u8; M] {
        let field = self
            .bytes
            .get(self.at..)
            .and_then(<[u8]>::first_chunk)
            .copied();
        self.at += M;
        field.unwrap_or([0; M])
    }
}

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    /// Every byte of the record's image, counted up from 1.
    fn counted<const N: usize>() -> [u8; N] {
        core::array::from_fn(|index| u8::try_from(index + 1).expect("a small record"))
    }

    #[test]
    fn a_memory_object_can_have_these_rights_and_no_other() {
        let all =
            Rights::READ | Rights::WRITE | Rights::EXECUTE | Rights::DUPLICATE | Rights::TRANSFER;

        assert_eq!(OBJECT_RIGHTS, all);
        assert_eq!(SPACE_RIGHTS, Rights::READ | Rights::WRITE);
    }

    #[test]
    fn the_published_values_are_fixed() {
        assert_eq!((MAP_IN_RESERVED, UNMAP_TO_RESERVED), (1, 1));
        assert_eq!((STATE_FREE, STATE_RESERVED, STATE_MAPPED), (1, 2, 3));
        assert_eq!(KIND_ANONYMOUS, 1);
        assert_eq!(
            [CACHE_NORMAL, CACHE_UNCACHED, CACHE_WRITE_COMBINING],
            [0, 1, 2]
        );
    }

    #[test]
    fn the_map_request_layout_is_fixed() {
        assert_eq!(size_of::<MapRequest>(), MapRequest::SIZE);
        assert_eq!(
            [
                offset_of!(MapRequest, object),
                offset_of!(MapRequest, offset),
                offset_of!(MapRequest, length),
                offset_of!(MapRequest, address),
                offset_of!(MapRequest, permissions),
                offset_of!(MapRequest, maximum),
                offset_of!(MapRequest, flags),
                offset_of!(MapRequest, reserved),
            ],
            [0, 8, 16, 24, 32, 36, 40, 44]
        );

        let request = MapRequest::decode(&counted());
        assert_eq!(request.object, 0x0807_0605_0403_0201);
        assert_eq!(request.address, 0x201f_1e1d_1c1b_1a19);
        assert_eq!(request.permissions, 0x2423_2221);
        assert_eq!(request.maximum, 0x2827_2625);
        assert_eq!(request.flags, 0x2c2b_2a29);
        assert_eq!(request.reserved, 0x302f_2e2d);
        assert_eq!(request.encode(), counted());
    }

    #[test]
    fn the_region_info_layout_is_fixed() {
        assert_eq!(size_of::<RegionInfo>(), RegionInfo::SIZE);
        assert_eq!(
            [
                offset_of!(RegionInfo, start),
                offset_of!(RegionInfo, length),
                offset_of!(RegionInfo, offset),
                offset_of!(RegionInfo, state),
                offset_of!(RegionInfo, permissions),
                offset_of!(RegionInfo, maximum),
                offset_of!(RegionInfo, kind),
                offset_of!(RegionInfo, cache_mode),
                offset_of!(RegionInfo, reserved),
            ],
            [0, 8, 16, 24, 28, 32, 36, 40, 44]
        );

        let region = RegionInfo::decode(&counted());
        assert_eq!(region.offset, 0x1817_1615_1413_1211);
        assert_eq!(region.state, 0x1c1b_1a19);
        assert_eq!(region.cache_mode, 0x2c2b_2a29);
        assert_eq!(region.encode(), counted());
    }

    #[test]
    fn the_info_layouts_are_fixed() {
        assert_eq!(size_of::<AddressSpaceInfo>(), AddressSpaceInfo::SIZE);
        assert_eq!(
            [
                offset_of!(AddressSpaceInfo, lowest),
                offset_of!(AddressSpaceInfo, end),
                offset_of!(AddressSpaceInfo, mapped),
                offset_of!(AddressSpaceInfo, page_size),
                offset_of!(AddressSpaceInfo, reserved),
            ],
            [0, 8, 16, 24, 28]
        );
        assert_eq!(AddressSpaceInfo::decode(&counted()).page_size, 0x1c1b_1a19);
        assert_eq!(AddressSpaceInfo::decode(&counted()).encode(), counted());

        assert_eq!(size_of::<MemoryInfo>(), MemoryInfo::SIZE);
        assert_eq!(
            [
                offset_of!(MemoryInfo, size),
                offset_of!(MemoryInfo, committed),
                offset_of!(MemoryInfo, kind),
                offset_of!(MemoryInfo, cache_mode),
                offset_of!(MemoryInfo, flags),
                offset_of!(MemoryInfo, reserved),
            ],
            [0, 8, 16, 20, 24, 28]
        );
        assert_eq!(MemoryInfo::decode(&counted()).kind, 0x1413_1211);
        assert_eq!(MemoryInfo::decode(&counted()).encode(), counted());
    }

    #[test]
    fn only_the_four_sets_are_mappable() {
        let mappable: Vec<u32> = (0..8)
            .filter(|&bits| Permissions::from_bits(bits).is_some_and(Permissions::is_mappable))
            .collect();
        assert_eq!(mappable, [0, 1, 3, 5]);

        let maximum: Vec<u32> = (0..8)
            .filter(|&bits| Permissions::from_bits(bits).is_some_and(Permissions::is_maximum))
            .collect();
        assert_eq!(maximum, [0, 1, 3, 5, 7]);
        assert_eq!(Permissions::from_bits(8), None);
    }

    #[test]
    fn a_maximum_needs_the_matching_rights() {
        assert_eq!(Permissions::NONE.rights(), Rights::NONE);
        assert_eq!(
            Permissions::READ_WRITE.rights(),
            Rights::READ | Rights::WRITE
        );
        assert_eq!(
            Permissions::ALL.rights(),
            Rights::READ | Rights::WRITE | Rights::EXECUTE
        );
        assert!(!OBJECT_RIGHTS.contains(Rights::ADMIN));
        assert_eq!(SPACE_RIGHTS, Rights::READ | Rights::WRITE);
    }
}
