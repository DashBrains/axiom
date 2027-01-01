//! The ranges of one address space: which are free, reserved, or mapped, and
//! what a mapping shows (ADR 0045).
//!
//! The table holds no page-table entry and no frame. The kernel changes both
//! beside it, and the table says what it may change.
//!
//! - **Ranges** are sorted, never overlap, and are never merged. There are at
//!   most [`MAX_RANGES`].
//! - **Limits:** a new range lies inside the limits of the table.
//! - **All or nothing:** a refused change leaves the table as it was.
//! - **Changes** have a beginning and an end. In between, the range is marked,
//!   and every other operation on it answers [`Refusal::Changing`]: the caller
//!   waits and asks again. [`MappingTable::find_free`] never picks a marked
//!   range. The mark says which permissions the range has after the change, so
//!   that a page fault can tell whether it has to wait
//!   ([`MappingTable::change_at`]).
//! - **Objects** (`T`) are the caller's references. Each mapped range owns
//!   one. Splitting a mapping needs another, which
//!   [`MappingTable::check_unmap`] and [`MappingTable::check_protect`] name,
//!   and [`MappingTable::take_object`] and [`MappingTable::into_objects`] give
//!   them back.
//!
//! No `unsafe`. Growing the table can fail and is then refused. The table grows
//! before a change begins, and only by the ranges that the change adds, so a
//! change that adds none needs no heap memory.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;
use core::fmt;

use abi::memory::Permissions;
use abi::user::PAGE_SIZE;

/// Temporary cap on ranges in one address space until job quotas replace it.
/// Bounds the longest linear scan and shift inside one kernel lock hold.
pub const MAX_RANGES: usize = 1024;

/// A non-empty range of whole pages. It does not wrap around.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Span {
    start: u64,
    end: u64,
}

impl Span {
    /// The range `[start, start + length)`. `None` if it is empty, wraps
    /// around, or does not consist of whole pages.
    pub const fn new(start: u64, length: u64) -> Option<Self> {
        let Some(end) = start.checked_add(length) else {
            return None;
        };
        if length == 0 || !start.is_multiple_of(PAGE_SIZE) || !length.is_multiple_of(PAGE_SIZE) {
            return None;
        }

        Some(Self { start, end })
    }

    pub const fn start(self) -> u64 {
        self.start
    }

    /// The first address after the range.
    pub const fn end(self) -> u64 {
        self.end
    }

    pub const fn length(self) -> u64 {
        self.end - self.start
    }

    pub const fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }

    pub const fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// The pages in both ranges. `None` if there are none.
    fn common(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (start < end).then_some(Self { start, end })
    }
}

/// What a mapped range shows, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mapping<T> {
    pub object: T,
    /// Where the range starts in the object.
    pub offset: u64,
    pub permissions: Permissions,
    /// The highest permissions this mapping can ever have.
    pub maximum: Permissions,
}

/// What the addresses of a range are used for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Usage<T> {
    Free,
    Reserved,
    Mapped(Mapping<T>),
}

/// The whole range around an address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region<T> {
    pub span: Span,
    pub usage: Usage<T>,
}

/// Where a mapping may go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Placement {
    /// Every page of the range must be free.
    InFree,
    /// Every page of the range must be reserved.
    InReserved,
}

/// What an unmapped range becomes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Afterward {
    Free,
    /// One reservation, whatever the range was before.
    Reserved,
}

/// Why the table refused an operation. The table is unchanged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// The range leaves the limits of the table.
    OutsideLimits,
    /// The range touches a mapping or a reservation.
    AlreadyExists,
    /// A page of the range is not used as the operation needs.
    NotFound,
    /// A mapping in the range can never have the permissions.
    AboveMaximum,
    /// The table holds [`MAX_RANGES`], or the heap is exhausted.
    OutOfMemory,
    /// Part of the range is in an unfinished change.
    Changing,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::OutsideLimits => "the range leaves the limits of the table",
            Self::AlreadyExists => "the range touches a mapping or a reservation",
            Self::NotFound => "a page of the range is not used as the operation needs",
            Self::AboveMaximum => "a mapping in the range can never have the permissions",
            Self::OutOfMemory => "no room for another range",
            Self::Changing => "part of the range is in an unfinished change",
        };

        f.write_str(message)
    }
}

impl core::error::Error for Refusal {}

/// The mark on a range in an unfinished change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Change {
    /// A number that no other change of the table has.
    pub id: u64,
    /// What the range allows after the change: nothing if it is unmapped.
    pub permissions: Permissions,
}

/// A range in use.
#[derive(Clone, Copy, Debug)]
struct Entry<T> {
    span: Span,
    /// `None` for a reservation.
    mapping: Option<Mapping<T>>,
    change: Option<Change>,
}

impl<T: Copy> Entry<T> {
    const fn reserved(span: Span) -> Self {
        Self {
            span,
            mapping: None,
            change: None,
        }
    }

    /// The parts before and after `address`, which lies inside the range.
    fn split(self, address: u64) -> (Self, Self) {
        let front = Self {
            span: Span {
                start: self.span.start,
                end: address,
            },
            ..self
        };
        let back = Self {
            span: Span {
                start: address,
                end: self.span.end,
            },
            mapping: self.mapping.map(|mapping| Mapping {
                offset: mapping.offset + (address - self.span.start),
                ..mapping
            }),
            ..self
        };
        (front, back)
    }
}

/// The ranges of one address space.
#[derive(Debug)]
pub struct MappingTable<T> {
    limits: Span,
    /// The ranges in use, by address.
    entries: Vec<Entry<T>>,
    /// How many changes have begun.
    changes: u64,
}

/// A prepared capacity increase. Its owner can reserve the cost before allocation.
pub struct Growth<'a, T> {
    entries: &'a mut Vec<Entry<T>>,
    capacity: usize,
}

/// Proof that backing for this range-table growth was allocated.
pub struct Grown<'a>(core::marker::PhantomData<&'a mut &'a ()>);

impl<'a, T> Growth<'a, T> {
    /// Net increase in backing bytes once growth commits.
    pub fn bytes(&self) -> usize {
        (self.capacity - self.entries.capacity()) * size_of::<Entry<T>>()
    }

    /// Bytes of the replacement backing allocated before the previous backing is freed.
    pub fn allocation_bytes(&self) -> usize {
        self.capacity * size_of::<Entry<T>>()
    }

    /// Bytes of the previous backing that return to the heap once growth commits.
    pub fn replaced_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<Entry<T>>()
    }

    /// # Errors
    ///
    /// Returns `OutOfMemory` if the allocation fails.
    ///
    /// # Panics
    ///
    /// If the backing capacity differs from the reserved capacity.
    pub fn allocate(self) -> Result<Grown<'a>, Refusal> {
        self.allocate_with(|_, reserve| reserve())
    }

    /// Retries a refused allocation after its owner provides backing.
    ///
    /// # Errors
    ///
    /// Returns `OutOfMemory` if the allocation fails and the owner stops retrying.
    ///
    /// # Panics
    ///
    /// If the backing capacity differs from the reserved capacity.
    pub fn allocate_with(
        self,
        provision: impl FnOnce(usize, &mut dyn FnMut() -> bool) -> bool,
    ) -> Result<Grown<'a>, Refusal> {
        let additional = self.capacity - self.entries.len();
        if !provision(self.capacity * size_of::<Entry<T>>(), &mut || {
            self.entries.try_reserve_exact(additional).is_ok()
        }) {
            return Err(Refusal::OutOfMemory);
        }
        assert_eq!(
            self.entries.capacity(),
            self.capacity,
            "range backing must match its price"
        );
        Ok(Grown(core::marker::PhantomData))
    }
}

impl<T: Copy> MappingTable<T> {
    /// A table without ranges, for the addresses in `limits`.
    pub const fn new(limits: Span) -> Self {
        Self {
            limits,
            entries: Vec::new(),
            changes: 0,
        }
    }

    pub const fn limits(&self) -> Span {
        self.limits
    }

    /// How many ranges are in use.
    pub fn ranges(&self) -> usize {
        self.entries.len()
    }

    /// Bytes of allocated range records, including unused capacity.
    pub fn backing_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<Entry<T>>()
    }

    /// Bytes in mapped ranges.
    pub fn mapped_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| entry.mapping.is_some())
            .map(|entry| entry.span.length())
            .sum()
    }

    /// Whether a page of `span` is in an unfinished change.
    pub fn is_changing(&self, span: Span) -> bool {
        self.touched(span)
            .iter()
            .any(|entry| entry.change.is_some())
    }

    /// The unfinished change of the range around `address`.
    pub fn change_at(&self, address: u64) -> Option<Change> {
        self.entry_at(address)?.change
    }

    fn entry_at(&self, address: u64) -> Option<&Entry<T>> {
        let next = self
            .entries
            .partition_point(|entry| entry.span.end <= address);
        self.entries
            .get(next)
            .filter(|entry| entry.span.start <= address)
    }

    /// The lowest free range of `length` bytes.
    pub fn find_free(&self, length: u64) -> Option<Span> {
        let mut start = self.limits.start;
        for entry in &self.entries {
            let gap = Span::new(start, length)?;
            if gap.end <= entry.span.start {
                return Some(gap);
            }
            start = entry.span.end;
        }

        Span::new(start, length).filter(|gap| self.limits.contains(*gap))
    }

    /// The whole range around `address`, which the caller checked against
    /// [`limits`](Self::limits).
    ///
    /// # Errors
    ///
    /// [`Refusal::OutsideLimits`] and [`Refusal::Changing`].
    pub fn region(&self, address: u64) -> Result<Region<T>, Refusal> {
        if address < self.limits.start || address >= self.limits.end {
            return Err(Refusal::OutsideLimits);
        }

        let next = self
            .entries
            .partition_point(|entry| entry.span.end <= address);
        let entry = self.entries.get(next);
        if let Some(entry) = entry
            && entry.span.start <= address
        {
            if entry.change.is_some() {
                return Err(Refusal::Changing);
            }
            return Ok(Region {
                span: entry.span,
                usage: entry.mapping.map_or(Usage::Reserved, Usage::Mapped),
            });
        }

        let before = next.checked_sub(1).and_then(|last| self.entries.get(last));
        Ok(Region {
            span: Span {
                start: before.map_or(self.limits.start, |entry| entry.span.end),
                end: entry.map_or(self.limits.end, |entry| entry.span.start),
            },
            usage: Usage::Free,
        })
    }

    /// Reserves `span`.
    ///
    /// # Errors
    ///
    /// [`Refusal::OutsideLimits`], [`Refusal::Changing`],
    /// [`Refusal::AlreadyExists`], or [`Refusal::OutOfMemory`].
    pub fn reserve(&mut self, span: Span) -> Result<(), Refusal> {
        self.reserve_with(span, |growth| growth.allocate())
    }

    /// Reserves the range, asking its owner to provision any new backing.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as the default allocation path.
    pub fn reserve_with(
        &mut self,
        span: Span,
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<(), Refusal> {
        let added = self.map_records_needed(span, Placement::InFree)?;
        self.make_room(added, grow)?;

        self.replace(span, Some(Entry::reserved(span)));
        Ok(())
    }

    /// Checks that a mapping can begin at `span`, and makes room for it.
    ///
    /// # Errors
    ///
    /// As for [`validate_map`](Self::validate_map), or `OutOfMemory` if the
    /// table cannot allocate the records it needs.
    pub fn check_map(&mut self, span: Span, placement: Placement) -> Result<(), Refusal> {
        let added = self.map_records_needed(span, placement)?;
        self.make_room(added, |growth| growth.allocate())
    }

    /// Checks that a mapping can begin at `span` without allocating records.
    ///
    /// # Errors
    ///
    /// In this order: [`Refusal::OutsideLimits`]; [`Refusal::Changing`];
    /// [`Refusal::AlreadyExists`] if the range touches a mapping, or a
    /// reservation that `placement` does not ask for; [`Refusal::NotFound`] if
    /// a page is not reserved and has to be; [`Refusal::OutOfMemory`].
    pub fn validate_map(&self, span: Span, placement: Placement) -> Result<(), Refusal> {
        self.map_records_needed(span, placement).map(|_| ())
    }

    fn map_records_needed(&self, span: Span, placement: Placement) -> Result<usize, Refusal> {
        if !self.limits.contains(span) {
            return Err(Refusal::OutsideLimits);
        }
        if self.is_changing(span) {
            return Err(Refusal::Changing);
        }
        let touched = self.touched(span);
        if touched.iter().any(|entry| entry.mapping.is_some()) {
            return Err(Refusal::AlreadyExists);
        }
        match placement {
            Placement::InFree if !touched.is_empty() => return Err(Refusal::AlreadyExists),
            Placement::InReserved if !covers(touched, span) => return Err(Refusal::NotFound),
            Placement::InFree | Placement::InReserved => {}
        }

        let split = cut_ends(touched, span).iter().flatten().count();
        // The new range takes the place of every range it touches, or adds
        // itself if there is none.
        let count = self.entries.len() + split + 1 - touched.len();
        let added = match placement {
            Placement::InFree => 1,
            Placement::InReserved => split,
        };
        if count > MAX_RANGES {
            return Err(Refusal::OutOfMemory);
        }
        Ok(added)
    }

    /// Maps `span` and marks it as changing until
    /// [`finish_map`](Self::finish_map). The table now owns the caller's
    /// reference to the object.
    ///
    /// # Errors
    ///
    /// As for [`check_map`](Self::check_map). The reference stays with the
    /// caller.
    pub fn begin_map(&mut self, region: Region<T>, placement: Placement) -> Result<(), Refusal> {
        self.begin_map_with((region, placement), |growth| growth.allocate())
    }

    /// Begins a map, asking its owner to provision any new backing.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as the default allocation path.
    pub fn begin_map_with(
        &mut self,
        (region, placement): (Region<T>, Placement),
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<(), Refusal> {
        let Region { span, usage } = region;
        let Usage::Mapped(mapping) = usage else {
            return Err(Refusal::NotFound);
        };
        let added = self.map_records_needed(span, placement)?;
        self.make_room(added, grow)?;

        let change = Some(self.next_change(mapping.permissions));
        self.replace(
            span,
            Some(Entry {
                span,
                mapping: Some(mapping),
                change,
            }),
        );
        Ok(())
    }

    /// Ends the change that [`begin_map`](Self::begin_map) began for `span`.
    pub fn finish_map(&mut self, span: Span) {
        for entry in self.touched_mut(span) {
            entry.change = None;
        }
    }

    /// Checks that `span` can be unmapped, and makes room for the ends that
    /// remain. Returns the object of each mapping that will be split, once
    /// for each new part. The caller takes a reference for each before
    /// [`begin_unmap`](Self::begin_unmap).
    ///
    /// # Errors
    ///
    /// [`Refusal::Changing`]; [`Refusal::NotFound`] if a page of `span` is
    /// free; [`Refusal::OutOfMemory`].
    pub fn check_unmap(&mut self, span: Span) -> Result<[Option<T>; 2], Refusal> {
        self.check_unmap_with(span, |growth| growth.allocate())
    }

    /// Checks an unmap, asking its owner to provision any new backing.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as the default allocation path.
    pub fn check_unmap_with(
        &mut self,
        span: Span,
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<[Option<T>; 2], Refusal> {
        if self.is_changing(span) {
            return Err(Refusal::Changing);
        }
        let touched = self.touched(span);
        if !covers(touched, span) {
            return Err(Refusal::NotFound);
        }

        let (objects, added) = self.check_ends(span)?;
        self.make_room(added, grow)?;
        Ok(objects)
    }

    /// Splits the ranges at both ends of `span` and marks all of it as
    /// changing until [`finish_unmap`](Self::finish_unmap).
    ///
    /// # Errors
    ///
    /// As for [`check_unmap`](Self::check_unmap).
    pub fn begin_unmap(&mut self, span: Span) -> Result<(), Refusal> {
        self.begin_unmap_with(span, |growth| growth.allocate())
            .map(drop)
    }

    /// Checks, provisions and marks an unmap, returning objects whose mappings split.
    ///
    /// # Errors
    ///
    /// As for [`Self::check_unmap_with`].
    pub fn begin_unmap_with(
        &mut self,
        span: Span,
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<[Option<T>; 2], Refusal> {
        let objects = self.check_unmap_with(span, grow)?;
        self.split_and_mark(span, Permissions::NONE);
        Ok(objects)
    }

    /// Takes the object of one mapping in `span`, which is being unmapped and
    /// whose translations are gone. The caller owns the reference. `None` once
    /// no mapping is left in `span`.
    pub fn take_object(&mut self, span: Span) -> Option<T> {
        self.touched_mut(span)
            .iter_mut()
            .filter(|entry| entry.change.is_some())
            .find_map(|entry| entry.mapping.take())
            .map(|mapping| mapping.object)
    }

    /// Ends the change that [`begin_unmap`](Self::begin_unmap) began for
    /// `span`, once [`take_object`](Self::take_object) has returned `None`.
    pub fn finish_unmap(&mut self, span: Span, afterward: Afterward) {
        let entry = match afterward {
            Afterward::Free => None,
            Afterward::Reserved => Some(Entry::reserved(span)),
        };
        self.replace(span, entry);
    }

    /// Checks that `span` can get `permissions`, which are mappable, and makes
    /// room for the ends that keep theirs. Returns the object of each mapping
    /// that will be split, as [`check_unmap`](Self::check_unmap) does. The
    /// caller takes a reference for each before
    /// [`begin_protect`](Self::begin_protect).
    ///
    /// # Errors
    ///
    /// In this order: [`Refusal::Changing`]; [`Refusal::NotFound`] if a page
    /// of `span` is not mapped; [`Refusal::AboveMaximum`];
    /// [`Refusal::OutOfMemory`].
    pub fn check_protect(
        &mut self,
        span: Span,
        permissions: Permissions,
    ) -> Result<[Option<T>; 2], Refusal> {
        let (ends, added) = self.protect_ends(span, permissions)?;
        self.make_room(added, |growth| growth.allocate())?;
        Ok(ends)
    }

    /// Checks a protect and returns the mappings it would split, without
    /// allocating records.
    ///
    /// # Errors
    ///
    /// As for [`check_protect`](Self::check_protect), except that only the
    /// record limit can cause `OutOfMemory`.
    pub fn validate_protect(
        &self,
        span: Span,
        permissions: Permissions,
    ) -> Result<[Option<T>; 2], Refusal> {
        self.protect_ends(span, permissions).map(|(ends, _)| ends)
    }

    fn protect_ends(
        &self,
        span: Span,
        permissions: Permissions,
    ) -> Result<([Option<T>; 2], usize), Refusal> {
        if self.is_changing(span) {
            return Err(Refusal::Changing);
        }
        let touched = self.touched(span);
        if !covers(touched, span) || touched.iter().any(|entry| entry.mapping.is_none()) {
            return Err(Refusal::NotFound);
        }
        let mut mappings = touched.iter().filter_map(|entry| entry.mapping);
        if mappings.any(|mapping| !mapping.maximum.contains(permissions)) {
            return Err(Refusal::AboveMaximum);
        }

        self.check_ends(span)
    }

    /// Splits the mappings at both ends of `span` and marks all of it as
    /// changing until [`finish_protect`](Self::finish_protect). Until then
    /// each mapping keeps its old permissions here.
    ///
    /// # Errors
    ///
    /// As for [`check_protect`](Self::check_protect).
    pub fn begin_protect(&mut self, span: Span, permissions: Permissions) -> Result<(), Refusal> {
        self.begin_protect_with((span, permissions), |growth| growth.allocate())
    }

    /// Begins a protect, asking its owner to provision any new backing.
    ///
    /// # Errors
    ///
    /// Returns the same refusals as the default allocation path.
    pub fn begin_protect_with(
        &mut self,
        (span, permissions): (Span, Permissions),
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<(), Refusal> {
        let (_, added) = self.protect_ends(span, permissions)?;
        self.make_room(added, grow)?;

        self.split_and_mark(span, permissions);
        Ok(())
    }

    /// Every mapping, in order, and whether a page of it is in an unfinished
    /// change.
    pub fn mappings(&self) -> impl Iterator<Item = (Span, Mapping<T>, bool)> {
        self.entries
            .iter()
            .filter_map(|entry| Some((entry.span, entry.mapping?, entry.change.is_some())))
    }

    /// Every mapping that shares a page with `span`, in order, also one in an
    /// unfinished change.
    pub fn mappings_in(&self, span: Span) -> impl Iterator<Item = Mapping<T>> {
        self.touched(span).iter().filter_map(|entry| entry.mapping)
    }

    /// The part of each mapping in `span` that is in a change, in order, with
    /// what that part shows.
    pub fn changing_mappings(&self, span: Span) -> impl Iterator<Item = (Span, Mapping<T>)> {
        self.touched(span)
            .iter()
            .filter(|entry| entry.change.is_some())
            .filter_map(move |entry| {
                let part = entry.span.common(span)?;
                let mapping = entry.mapping?;
                let offset = mapping.offset + (part.start - entry.span.start);
                Some((part, Mapping { offset, ..mapping }))
            })
    }

    /// Ends the change that [`begin_protect`](Self::begin_protect) began for
    /// `span` with the same `permissions`.
    pub fn finish_protect(&mut self, span: Span, permissions: Permissions) {
        for entry in self.touched_mut(span) {
            entry.change = None;
            if let Some(mapping) = &mut entry.mapping {
                mapping.permissions = permissions;
            }
        }
    }

    /// The object of every mapping, for an address space that is gone. The
    /// caller owns the references.
    pub fn into_objects(self) -> impl Iterator<Item = T> {
        self.entries
            .into_iter()
            .filter_map(|entry| entry.mapping)
            .map(|mapping| mapping.object)
    }

    /// The entries that share a page with `span`.
    fn touched(&self, span: Span) -> &[Entry<T>] {
        let (first, end) = self.touched_indexes(span);
        self.entries.get(first..end).unwrap_or_default()
    }

    fn touched_mut(&mut self, span: Span) -> &mut [Entry<T>] {
        let (first, end) = self.touched_indexes(span);
        self.entries.get_mut(first..end).unwrap_or_default()
    }

    fn touched_indexes(&self, span: Span) -> (usize, usize) {
        let first = self
            .entries
            .partition_point(|entry| entry.span.end <= span.start);
        let end = self
            .entries
            .partition_point(|entry| entry.span.start < span.end);
        (first, end)
    }

    fn make_room(
        &mut self,
        added: usize,
        grow: impl for<'a> FnOnce(Growth<'a, T>) -> Result<Grown<'a>, Refusal>,
    ) -> Result<(), Refusal> {
        let needed = self.entries.len() + added;
        let capacity = self.entries.capacity();
        if needed <= capacity {
            return Ok(());
        }

        grow(Growth {
            entries: &mut self.entries,
            // A change can hold two records above the cap before it ends.
            capacity: needed.max((capacity * 2).clamp(4, MAX_RANGES)),
        })
        .map(|_| ())
    }

    /// Checks room for the parts of the ranges that `span` cuts, and returns
    /// the object of each cut mapping.
    fn check_ends(&self, span: Span) -> Result<([Option<T>; 2], usize), Refusal> {
        let ends = cut_ends(self.touched(span), span);
        let added = ends.iter().flatten().count();
        if self.entries.len() + added > MAX_RANGES {
            return Err(Refusal::OutOfMemory);
        }
        let objects = ends.map(|end| end.and_then(|entry| entry.mapping).map(|m| m.object));
        Ok((objects, added))
    }

    fn next_change(&mut self, permissions: Permissions) -> Change {
        self.changes += 1;
        Change {
            id: self.changes,
            permissions,
        }
    }

    /// Marks exactly the pages of `span` as changing to `permissions`.
    fn split_and_mark(&mut self, span: Span, permissions: Permissions) {
        let change = self.next_change(permissions);
        self.split_at(span.start);
        self.split_at(span.end);
        for entry in self.touched_mut(span) {
            entry.change = Some(change);
        }
    }

    /// Splits the range that `address` lies inside, if there is one.
    fn split_at(&mut self, address: u64) {
        let index = self
            .entries
            .partition_point(|entry| entry.span.end <= address);
        let Some(entry) = self.entries.get_mut(index) else {
            return;
        };
        if entry.span.start >= address {
            return;
        }

        let (front, back) = entry.split(address);
        *entry = front;
        self.entries.insert(index + 1, back);
    }

    /// Puts `entry` in the place of everything in `span`.
    fn replace(&mut self, span: Span, entry: Option<Entry<T>>) {
        self.split_at(span.start);
        self.split_at(span.end);
        let (first, end) = self.touched_indexes(span);
        match entry {
            Some(entry) if first < end => {
                if let Some(slot) = self.entries.get_mut(first) {
                    *slot = entry;
                }
                self.entries.drain(first + 1..end);
            }
            Some(entry) => self.entries.insert(first, entry),
            None => {
                self.entries.drain(first..end);
            }
        }
    }
}

/// The entries among `touched` that the start and the end of `span` lie
/// inside. Taking `span` out of them leaves one more part for each.
fn cut_ends<T>(touched: &[Entry<T>], span: Span) -> [Option<&Entry<T>>; 2] {
    [
        touched
            .first()
            .filter(|entry| entry.span.start < span.start && span.start < entry.span.end),
        touched
            .last()
            .filter(|entry| entry.span.start < span.end && span.end < entry.span.end),
    ]
}

/// Whether `entries`, which are sorted, leave no page of `span` free.
fn covers<T>(entries: &[Entry<T>], span: Span) -> bool {
    let mut covered = span.start;
    for entry in entries {
        if entry.span.start > covered {
            return false;
        }
        covered = entry.span.end;
    }
    covered >= span.end
}

#[cfg(test)]
mod tests;
