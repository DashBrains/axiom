//! A bounded handle table.
//!
//! - **Memory:** the slots lie on the heap. [`HandleTable::with_slots`] makes all
//!   of them, in place, and nothing later allocates. So a table is moved without
//!   its slots, however many it has.
//! - **Lookup** checks, in order: the slot exists and is occupied, the
//!   generation matches (both [`AxiomError::InvalidHandle`]), the object kind
//!   matches ([`AxiomError::WrongKind`]), and the required rights are held
//!   ([`AxiomError::AccessDenied`]).
//! - **Close** frees the slot and bumps its generation, so every earlier
//!   handle to that slot goes stale. Generations start at 1; a slot whose
//!   generation would wrap is retired forever instead, so a stale handle can
//!   never become valid again.
//! - **Duplicate** requires [`Rights::DUPLICATE`] on the source, and the copy's
//!   rights must be a subset of the source's; rights never increase.
//! - **Full table:** insertion fails with [`AxiomError::OutOfMemory`].
//!
//! Not implemented: object liveness and revocation. Closing one handle does
//! not affect duplicates of it or the object itself.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::vec::Vec;

use abi::{AxiomError, Handle, ObjectKind, Rights};

/// Largest capacity whose slot indices fit a handle's 16 index bits.
pub const MAX_CAPACITY: usize = 1 << 16;
const FIRST_GENERATION: u16 = 1;

/// An object kind with a set of rights: what a new handle is created with,
/// or what a lookup requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub kind: ObjectKind,
    pub rights: Rights,
}

impl Access {
    pub const fn new(kind: ObjectKind, rights: Rights) -> Self {
        Self { kind, rights }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry<T> {
    access: Access,
    generation: u16,
    object: T,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot<T> {
    Free {
        generation: u16,
    },
    Occupied(Entry<T>),
    Reserved {
        generation: u16,
    },
    /// Generation space exhausted; never reused.
    Retired,
}

impl<T> Slot<T> {
    /// What a slot holding generation `closed` becomes once its handle is
    /// closed: free for the next generation, or retired if none is left.
    fn after_close(closed: u16) -> Self {
        match closed.checked_add(1) {
            Some(generation) => Self::Free { generation },
            None => Self::Retired,
        }
    }
}

/// Table statistics. Contains no slot indices or generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableStats {
    pub capacity: usize,
    pub in_use: usize,
    pub retired: usize,
    per_kind: [(ObjectKind, usize); ObjectKind::ALL.len()],
}

impl TableStats {
    /// Live handles of `kind`.
    pub fn count(&self, kind: ObjectKind) -> usize {
        for (counted, count) in self.per_kind {
            if counted == kind {
                return count;
            }
        }

        0
    }
}

/// Live handles to objects referenced by `T`, a kernel-internal reference that
/// the table stores but never interprets.
pub struct HandleTable<T> {
    /// As many as [`HandleTable::with_slots`] made. None is added or removed.
    slots: Vec<Slot<T>>,
    /// Number of slots currently in [`Slot::Free`].
    free: usize,
}

impl<T: Copy> Default for HandleTable<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T: Copy> HandleTable<T> {
    /// A table without slots, which refuses every handle. It needs no memory.
    pub const fn empty() -> Self {
        Self {
            slots: Vec::new(),
            free: 0,
        }
    }

    /// A table with `N` free slots.
    ///
    /// # Errors
    ///
    /// [`AxiomError::OutOfMemory`] if the heap has no room for them.
    pub fn with_slots<const N: usize>() -> Result<Self, AxiomError> {
        const {
            assert!(
                N > 0 && N <= MAX_CAPACITY,
                "handle table capacity must be 1..=65536"
            );
        }

        let mut slots = Vec::new();
        slots
            .try_reserve_exact(N)
            .map_err(|_| AxiomError::OutOfMemory)?;
        slots.resize_with(N, || Slot::Free {
            generation: FIRST_GENERATION,
        });
        Ok(Self { slots, free: N })
    }

    /// Counts the slots that can be filled by a new handle.
    pub fn free_slots(&self) -> usize {
        self.free
    }

    /// Reserves all slots, or leaves the table unchanged if they do not fit.
    /// The output slice must hold no outstanding reservation tokens.
    ///
    /// # Errors
    ///
    /// `OutOfMemory` if the table has fewer free slots than requested.
    pub fn reserve(&mut self, reservations: &mut [Option<Handle>]) -> Result<(), AxiomError> {
        if self.free_slots() < reservations.len() {
            return Err(AxiomError::OutOfMemory);
        }

        let mut filled = 0;
        for index in 0..self.slots.len() {
            let Some(reserved) = reservations.get_mut(filled) else {
                break;
            };
            let Some(Slot::Free { generation }) = self.slots.get(index).copied() else {
                continue;
            };
            let Ok(slot_index) = u16::try_from(index) else {
                break;
            };

            self.set_slot(index, Slot::Reserved { generation });
            *reserved = Some(Handle::new(slot_index, generation));
            filled += 1;
        }

        Ok(())
    }

    /// Fills a previously reserved slot, returning its now-valid handle.
    ///
    /// # Panics
    ///
    /// Panics if the token does not identify a reservation in this table.
    pub fn fill_reserved(&mut self, handle: Handle, (access, object): (Access, T)) -> Handle {
        let index = self.reserved_index(handle);

        self.set_slot(
            index,
            Slot::Occupied(Entry {
                access,
                generation: handle.generation(),
                object,
            }),
        );

        handle
    }

    /// Releases a previously reserved slot without consuming its generation.
    ///
    /// # Panics
    ///
    /// Panics if the token does not identify a reservation in this table.
    pub fn cancel_reserved(&mut self, handle: Handle) {
        let index = self.reserved_index(handle);

        self.set_slot(
            index,
            Slot::Free {
                generation: handle.generation(),
            },
        );
    }

    fn reserved_index(&self, handle: Handle) -> usize {
        let index = usize::from(handle.index());
        let Some(slot) = self.slots.get(index) else {
            panic!("reserved slot is outside this table");
        };
        assert!(
            matches!(slot, Slot::Reserved { generation } if *generation == handle.generation()),
            "handle does not name a reserved slot"
        );

        index
    }

    /// Replaces the slot at `index` with `next` and updates `self.free` for
    /// transitions into and out of [`Slot::Free`].
    fn set_slot(&mut self, index: usize, next: Slot<T>) {
        let Some(slot) = self.slots.get_mut(index) else {
            panic!("handle table slot index is outside this table");
        };
        let was_free = matches!(*slot, Slot::Free { .. });
        let is_free = matches!(next, Slot::Free { .. });

        *slot = next;
        match (was_free, is_free) {
            (true, false) => {
                let Some(remaining) = self.free.checked_sub(1) else {
                    panic!("free handle slot count underflowed");
                };
                self.free = remaining;
            }
            (false, true) => {
                let Some(remaining) = self.free.checked_add(1) else {
                    panic!("free handle slot count overflowed");
                };
                self.free = remaining;
            }
            (true, true) | (false, false) => {}
        }
    }

    /// Whether [`HandleTable::insert`] would find a free slot.
    pub fn has_free_slot(&self) -> bool {
        self.free > 0
    }

    /// Stores a new object and returns its handle.
    ///
    /// # Errors
    ///
    /// [`AxiomError::OutOfMemory`] if every slot is occupied or retired.
    pub fn insert(&mut self, access: Access, object: T) -> Result<Handle, AxiomError> {
        // `with_slots` keeps the slots within the 16 index bits, so every slot
        // index fits in `u16`.
        for index in 0..self.slots.len() {
            let Some(Slot::Free { generation }) = self.slots.get(index).copied() else {
                continue;
            };
            let Ok(slot_index) = u16::try_from(index) else {
                break;
            };

            self.set_slot(
                index,
                Slot::Occupied(Entry {
                    access,
                    generation,
                    object,
                }),
            );

            return Ok(Handle::new(slot_index, generation));
        }

        Err(AxiomError::OutOfMemory)
    }

    /// Resolves `handle`, requiring `required.kind` and at least
    /// `required.rights`.
    ///
    /// # Errors
    ///
    /// [`AxiomError::InvalidHandle`] if `handle` names no occupied slot of
    /// that generation, [`AxiomError::WrongKind`] if the kind differs, and
    /// [`AxiomError::AccessDenied`] if a required right is missing.
    pub fn get(&self, handle: Handle, required: Access) -> Result<T, AxiomError> {
        let entry = self.live_entry(handle)?;
        if entry.access.kind != required.kind {
            return Err(AxiomError::WrongKind);
        }
        if !entry.access.rights.contains(required.rights) {
            return Err(AxiomError::AccessDenied);
        }

        Ok(entry.object)
    }

    /// Resolves `handle` without a kind or rights requirement, returning its
    /// kind, rights, and object.
    ///
    /// # Errors
    ///
    /// [`AxiomError::InvalidHandle`] if `handle` names no occupied slot of
    /// that generation.
    pub fn resolve(&self, handle: Handle) -> Result<(ObjectKind, Rights, T), AxiomError> {
        let entry = self.live_entry(handle)?;

        Ok((entry.access.kind, entry.access.rights, entry.object))
    }

    /// Invalidates `handle`, frees its slot, and returns the object it
    /// referred to (so the caller can drop its reference).
    ///
    /// # Errors
    ///
    /// [`AxiomError::InvalidHandle`] if `handle` names no occupied slot of
    /// that generation.
    pub fn close(&mut self, handle: Handle) -> Result<T, AxiomError> {
        let index = usize::from(handle.index());
        let slot = self.slots.get(index).ok_or(AxiomError::InvalidHandle)?;
        let Slot::Occupied(entry) = *slot else {
            return Err(AxiomError::InvalidHandle);
        };
        if entry.generation != handle.generation() {
            return Err(AxiomError::InvalidHandle);
        }

        self.set_slot(index, Slot::after_close(entry.generation));

        Ok(entry.object)
    }

    /// The access and the object of every live handle.
    pub fn iter(&self) -> impl Iterator<Item = (Access, T)> {
        self.slots.iter().filter_map(|slot| match slot {
            Slot::Occupied(entry) => Some((entry.access, entry.object)),
            Slot::Free { .. } | Slot::Reserved { .. } | Slot::Retired => None,
        })
    }

    /// Closes every live handle, passing each object to `each`.
    pub fn close_all(&mut self, mut each: impl FnMut(T)) {
        for index in 0..self.slots.len() {
            if let Some(Slot::Occupied(entry)) = self.slots.get(index).copied() {
                self.set_slot(index, Slot::after_close(entry.generation));
                each(entry.object);
            }
        }
    }

    /// The live handle in the lowest slot from `start` on, with its access and its
    /// object. A walk goes on behind the slot of the last one, so the table can
    /// change between two steps.
    pub fn next_from(&self, start: usize) -> Option<(Handle, Access, T)> {
        (u16::try_from(start).ok()?..=u16::MAX)
            .zip(self.slots.get(start..)?)
            .find_map(|(index, slot)| {
                let Slot::Occupied(entry) = slot else {
                    return None;
                };
                Some((
                    Handle::new(index, entry.generation),
                    entry.access,
                    entry.object,
                ))
            })
    }

    /// Creates a second handle to the same object with `rights`, which must
    /// be a subset of the source's; the source must hold `DUPLICATE`.
    ///
    /// # Errors
    ///
    /// [`AxiomError::InvalidHandle`] if `handle` names no occupied slot of
    /// that generation, [`AxiomError::AccessDenied`] if the source lacks
    /// `DUPLICATE` or `rights` is not a subset of its rights, and
    /// [`AxiomError::OutOfMemory`] if the table is full.
    pub fn duplicate(&mut self, handle: Handle, rights: Rights) -> Result<Handle, AxiomError> {
        let (access, object) = self.attenuate(handle, rights)?;

        self.insert(access, object)
    }

    /// The kind, rights, and object a copy of `handle` with `rights` holds:
    /// the source must hold `DUPLICATE`, and `rights` must be a subset of
    /// the source's. Inserting the result into another table delegates the
    /// handle; the new handle is valid only there, and its value may equal
    /// an unrelated handle in this table.
    ///
    /// # Errors
    ///
    /// [`AxiomError::InvalidHandle`] if `handle` names no occupied slot of
    /// that generation, and [`AxiomError::AccessDenied`] if the source lacks
    /// `DUPLICATE` or `rights` is not a subset of its rights.
    pub fn attenuate(&self, handle: Handle, rights: Rights) -> Result<(Access, T), AxiomError> {
        let entry = self.live_entry(handle)?;
        if !entry.access.rights.contains(Rights::DUPLICATE) || !entry.access.rights.contains(rights)
        {
            return Err(AxiomError::AccessDenied);
        }

        Ok((Access::new(entry.access.kind, rights), entry.object))
    }

    /// Counts the table's slots.
    pub fn stats(&self) -> TableStats {
        let mut stats = TableStats {
            capacity: self.slots.len(),
            in_use: 0,
            retired: 0,
            per_kind: ObjectKind::ALL.map(|kind| (kind, 0)),
        };

        for slot in &self.slots {
            match slot {
                Slot::Occupied(entry) => {
                    stats.in_use += 1;
                    for (kind, count) in &mut stats.per_kind {
                        if *kind == entry.access.kind {
                            *count += 1;
                        }
                    }
                }
                Slot::Retired => stats.retired += 1,
                Slot::Free { .. } | Slot::Reserved { .. } => {}
            }
        }

        stats
    }

    fn live_entry(&self, handle: Handle) -> Result<&Entry<T>, AxiomError> {
        match self.slots.get(usize::from(handle.index())) {
            Some(Slot::Occupied(entry)) if entry.generation == handle.generation() => Ok(entry),
            _ => Err(AxiomError::InvalidHandle),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservations_are_invisible_and_keep_their_generation() {
        let mut table = table::<2>();
        let mut slots = [None; 2];
        table.reserve(&mut slots).unwrap();
        let [Some(first), Some(second)] = slots else {
            panic!("two reservations")
        };
        assert_eq!(table.resolve(first), Err(AxiomError::InvalidHandle));
        assert_eq!(table.insert(console(RW), 12), Err(AxiomError::OutOfMemory));
        table.cancel_reserved(second);
        assert_eq!(table.insert(console(RW), 13), Ok(second));
        assert_eq!(table.fill_reserved(first, (console(RW), 14)), first);
        assert_eq!(table.resolve(first), Ok((ObjectKind::Console, RW, 14)));
    }

    const RW: Rights = Rights::READ.union(Rights::WRITE);
    const RWD: Rights = RW.union(Rights::DUPLICATE);

    type Table = HandleTable<u32>;

    fn table<const N: usize>() -> Table {
        HandleTable::with_slots::<N>().unwrap()
    }

    fn console(rights: Rights) -> Access {
        Access::new(ObjectKind::Console, rights)
    }

    fn task(rights: Rights) -> Access {
        Access::new(ObjectKind::Task, rights)
    }

    /// Delegates `handle` from `source` into `destination` with `rights`.
    fn delegate(
        source: &Table,
        (handle, rights): (Handle, Rights),
        destination: &mut Table,
    ) -> Result<Handle, AxiomError> {
        let (access, object) = source.attenuate(handle, rights)?;

        destination.insert(access, object)
    }

    #[test]
    fn valid_lookup_returns_the_object() {
        let mut table = table::<4>();
        let handle = table.insert(console(RW), 7).unwrap();

        assert_eq!(table.get(handle, console(Rights::READ)), Ok(7));
        assert_eq!(table.get(handle, console(RW)), Ok(7));
        assert_eq!(table.get(handle, console(Rights::NONE)), Ok(7));
        assert_ne!(handle.generation(), 0);
    }

    #[test]
    fn invalid_slots_are_rejected() {
        let mut table = table::<4>();
        table.insert(console(RW), 7).unwrap();
        let out_of_range = Handle::new(4, FIRST_GENERATION);
        let free_slot = Handle::new(1, FIRST_GENERATION);

        for handle in [
            out_of_range,
            free_slot,
            Handle::new(u16::MAX, 1),
            Handle::from_raw(0),
        ] {
            assert_eq!(
                table.get(handle, console(Rights::NONE)),
                Err(AxiomError::InvalidHandle)
            );
            assert_eq!(table.close(handle), Err(AxiomError::InvalidHandle));
            assert_eq!(
                table.duplicate(handle, Rights::NONE),
                Err(AxiomError::InvalidHandle)
            );
        }
    }

    #[test]
    fn wrong_generation_is_rejected_even_when_slot_is_live() {
        let mut table = table::<4>();
        let handle = table.insert(console(RW), 7).unwrap();

        let forged = Handle::new(handle.index(), handle.generation() + 1);

        assert_eq!(
            table.get(forged, console(Rights::NONE)),
            Err(AxiomError::InvalidHandle)
        );
    }

    #[test]
    fn stale_handle_is_rejected_after_slot_reuse() {
        let mut table = table::<1>();
        let old = table.insert(console(RW), 1).unwrap();
        table.close(old).unwrap();

        let new = table.insert(console(RW), 2).unwrap();

        assert_eq!(new.index(), old.index(), "the slot is reused");
        assert_ne!(new.generation(), old.generation());
        assert_eq!(
            table.get(old, console(Rights::NONE)),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(table.get(new, console(Rights::NONE)), Ok(2));
    }

    #[test]
    fn wrong_kind_is_checked_before_rights() {
        let mut table = table::<4>();
        let handle = table.insert(task(Rights::READ), 3).unwrap();

        assert_eq!(
            table.get(handle, console(Rights::NONE)),
            Err(AxiomError::WrongKind)
        );
        assert_eq!(
            table.get(handle, console(Rights::ADMIN)),
            Err(AxiomError::WrongKind)
        );
    }

    #[test]
    fn missing_rights_are_denied() {
        let mut table = table::<4>();
        let handle = table.insert(console(Rights::READ), 7).unwrap();

        assert_eq!(
            table.get(handle, console(Rights::WRITE)),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(
            table.get(handle, console(RW)),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn close_invalidates_and_double_close_fails() {
        let mut table = table::<4>();
        let handle = table.insert(console(RW), 7).unwrap();

        assert_eq!(table.close(handle), Ok(7), "close returns the object");

        assert_eq!(
            table.get(handle, console(Rights::NONE)),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(table.close(handle), Err(AxiomError::InvalidHandle));
        assert_eq!(table.stats().in_use, 0);
    }

    #[test]
    fn duplicate_with_reduced_rights() {
        let mut table = table::<4>();
        let source = table.insert(console(RWD), 7).unwrap();

        let copy = table.duplicate(source, Rights::WRITE).unwrap();

        assert_ne!(copy, source);
        assert_eq!(table.get(copy, console(Rights::WRITE)), Ok(7));
        assert_eq!(
            table.get(copy, console(Rights::READ)),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(
            table.duplicate(copy, Rights::WRITE),
            Err(AxiomError::AccessDenied),
            "the copy lacks DUPLICATE"
        );
        assert_eq!(
            table.get(source, console(RWD)),
            Ok(7),
            "the source keeps its rights"
        );
    }

    #[test]
    fn duplicate_cannot_escalate_rights() {
        let mut table = table::<4>();
        let source = table.insert(console(RWD), 7).unwrap();

        assert_eq!(
            table.duplicate(source, RWD.union(Rights::ADMIN)),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(
            table.stats().in_use,
            1,
            "a failed duplicate allocates nothing"
        );
    }

    #[test]
    fn duplicate_requires_the_duplicate_right() {
        let mut table = table::<4>();
        let source = table.insert(console(RW), 7).unwrap();

        assert_eq!(
            table.duplicate(source, Rights::READ),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn closing_a_duplicate_leaves_the_other_handle_valid() {
        let mut table = table::<4>();
        let source = table.insert(console(RWD), 7).unwrap();
        let copy = table.duplicate(source, Rights::READ).unwrap();

        table.close(source).unwrap();

        assert_eq!(table.get(copy, console(Rights::READ)), Ok(7));
    }

    #[test]
    fn full_table_rejects_insert_and_duplicate() {
        let mut table = table::<2>();
        let first = table.insert(console(RWD), 1).unwrap();
        table.insert(task(Rights::READ), 2).unwrap();

        assert_eq!(table.insert(console(RW), 3), Err(AxiomError::OutOfMemory));
        assert_eq!(
            table.duplicate(first, Rights::READ),
            Err(AxiomError::OutOfMemory)
        );

        table.close(first).unwrap();

        assert!(
            table.insert(console(RW), 3).is_ok(),
            "closing frees capacity"
        );
    }

    #[test]
    fn has_free_slot_matches_what_insert_can_do() {
        let mut table = table::<2>();
        assert!(table.has_free_slot());

        let first = table.insert(console(RW), 1).unwrap();
        assert!(table.has_free_slot());

        table.insert(console(RW), 2).unwrap();
        assert!(!table.has_free_slot());

        table.close(first).unwrap();
        assert!(table.has_free_slot());
    }

    #[test]
    fn a_retired_slot_is_not_free() {
        let mut table = table::<1>();

        while let Ok(handle) = table.insert(console(RW), 0) {
            table.close(handle).unwrap();
        }

        assert!(!table.has_free_slot());
    }

    #[test]
    fn slot_retires_when_generations_run_out() {
        let mut table = table::<1>();
        let mut cycles = 0u32;
        let mut last = None;

        while let Ok(handle) = table.insert(console(RW), 0) {
            table.close(handle).unwrap();
            cycles += 1;
            last = Some(handle);
        }

        assert_eq!(
            cycles,
            u32::from(u16::MAX),
            "generations 1..=65535 are each used once"
        );
        let last = last.unwrap();
        assert_eq!(last.generation(), u16::MAX);
        assert_eq!(
            table.get(last, console(Rights::NONE)),
            Err(AxiomError::InvalidHandle)
        );
        let stats = table.stats();
        assert_eq!((stats.in_use, stats.retired), (0, 1));
        assert_eq!(table.insert(console(RW), 0), Err(AxiomError::OutOfMemory));
    }

    #[test]
    fn stats_count_per_kind() {
        let mut table = table::<8>();
        let source = table.insert(console(RWD), 1).unwrap();
        table.duplicate(source, Rights::READ).unwrap();
        table.insert(task(Rights::READ), 2).unwrap();
        table
            .insert(Access::new(ObjectKind::MemoryRegion, RW), 3)
            .unwrap();

        let stats = table.stats();

        assert_eq!(stats.capacity, 8);
        assert_eq!(stats.in_use, 4);
        assert_eq!(stats.count(ObjectKind::Console), 2);
        assert_eq!(stats.count(ObjectKind::Task), 1);
        assert_eq!(stats.count(ObjectKind::MemoryRegion), 1);
        assert_eq!(stats.count(ObjectKind::Channel), 0);
    }

    #[test]
    fn delegation_grants_a_subset_in_the_destination_only() {
        let mut kernel = table::<4>();
        let mut user = table::<4>();
        let other = kernel.insert(task(Rights::READ), 1).unwrap();
        let source = kernel.insert(console(RWD), 7).unwrap();

        let delegated = delegate(&kernel, (source, Rights::WRITE), &mut user).unwrap();

        assert_eq!(user.get(delegated, console(Rights::WRITE)), Ok(7));
        assert_eq!(
            user.get(delegated, console(Rights::READ)),
            Err(AxiomError::AccessDenied)
        );
        // Values are per-table: the user's first handle equals the kernel's
        // first handle numerically, yet refers to a different entry.
        assert_eq!(delegated, other);
        assert_eq!(
            kernel.get(delegated, console(Rights::NONE)),
            Err(AxiomError::WrongKind)
        );
        // A kernel handle with no counterpart in the user table is invalid there.
        assert_eq!(
            user.get(source, console(Rights::NONE)),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(kernel.stats().in_use, 2, "the source table is unchanged");
    }

    #[test]
    fn delegation_cannot_escalate_rights() {
        let mut kernel = table::<4>();
        let source = kernel.insert(console(RWD), 7).unwrap();
        let mut user = table::<4>();

        assert_eq!(
            delegate(&kernel, (source, RWD.union(Rights::ADMIN)), &mut user),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(user.stats().in_use, 0);
    }

    #[test]
    fn delegation_requires_the_duplicate_right() {
        let mut kernel = table::<4>();
        let source = kernel.insert(console(RW), 7).unwrap();
        let mut user = table::<4>();

        assert_eq!(
            delegate(&kernel, (source, Rights::WRITE), &mut user),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn delegation_into_a_full_table_fails() {
        let mut kernel = table::<4>();
        let source = kernel.insert(console(RWD), 7).unwrap();
        let mut user = table::<1>();
        delegate(&kernel, (source, Rights::WRITE), &mut user).unwrap();

        assert_eq!(
            delegate(&kernel, (source, Rights::WRITE), &mut user),
            Err(AxiomError::OutOfMemory)
        );
    }

    #[test]
    fn delegation_from_an_invalid_handle_fails() {
        let kernel = table::<4>();
        let mut user = table::<4>();
        let unissued = Handle::new(0, FIRST_GENERATION);

        assert_eq!(
            delegate(&kernel, (unissued, Rights::NONE), &mut user),
            Err(AxiomError::InvalidHandle)
        );
    }

    #[test]
    fn resolve_returns_kind_rights_and_object() {
        let mut table = table::<4>();
        let handle = table.insert(console(RW), 7).unwrap();

        assert_eq!(table.resolve(handle), Ok((ObjectKind::Console, RW, 7)));

        table.close(handle).unwrap();

        assert_eq!(table.resolve(handle), Err(AxiomError::InvalidHandle));
    }

    #[test]
    fn iter_yields_the_live_handles() {
        let mut table = table::<4>();
        let closed = table.insert(console(RW), 1).unwrap();
        table.insert(task(Rights::READ), 2).unwrap();
        table.insert(console(Rights::WRITE), 3).unwrap();
        table.close(closed).unwrap();

        let live: Vec<_> = table.iter().collect();

        assert_eq!(live, [(task(Rights::READ), 2), (console(Rights::WRITE), 3)]);
    }

    #[test]
    fn a_walk_finds_each_live_handle_once() {
        let mut table = table::<5>();
        let [first, gap, second, last] = [1, 2, 3, 4].map(|object| {
            let access = console(RW);
            table.insert(access, object).unwrap()
        });
        table.close(gap).unwrap();

        assert_eq!(table.next_from(0), Some((first, console(RW), 1)));
        assert_eq!(table.next_from(1), Some((second, console(RW), 3)));
        table.close(second).unwrap();
        assert_eq!(table.next_from(1), Some((last, console(RW), 4)));
        assert_eq!(table.next_from(4), None);
        assert_eq!(table.next_from(9), None, "behind the last slot");
    }

    #[test]
    fn a_table_without_slots_refuses_every_handle() {
        let mut table = Table::empty();

        assert!(!table.has_free_slot());
        assert_eq!(table.insert(console(RW), 1), Err(AxiomError::OutOfMemory));
        assert_eq!(
            table.resolve(Handle::new(0, FIRST_GENERATION)),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(table.stats().capacity, 0);
    }

    #[test]
    fn a_large_table_uses_every_slot() {
        let mut table = table::<256>();
        let handles: Vec<_> = (0..256)
            .map(|object| table.insert(console(RW), object).unwrap())
            .collect();

        assert_eq!(table.insert(console(RW), 0), Err(AxiomError::OutOfMemory));
        assert!(handles.iter().zip(0..256).all(|(handle, index)| {
            handle.index() == index && table.get(*handle, console(RW)) == Ok(u32::from(index))
        }));
    }

    #[test]
    fn close_all_returns_every_object_and_stales_every_handle() {
        let mut table = table::<4>();
        let a = table.insert(console(RW), 1).unwrap();
        let b = table.insert(task(Rights::READ), 2).unwrap();

        let mut closed = Vec::new();
        table.close_all(|object| closed.push(object));

        assert_eq!(closed, [1, 2]);
        assert_eq!(table.stats().in_use, 0);
        assert_eq!(table.resolve(a), Err(AxiomError::InvalidHandle));
        assert_eq!(table.resolve(b), Err(AxiomError::InvalidHandle));

        let c = table.insert(console(RW), 3).unwrap();

        assert_ne!(c, a, "a reused slot has a new generation");
    }

    struct Prng(u64);

    impl Prng {
        fn next_u64(&mut self) -> u64 {
            let mut state = self.0;
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            self.0 = state;
            state
        }

        fn next_usize(&mut self, bound: usize) -> usize {
            usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
        }
    }

    struct TrackedTable {
        table: Table,
        live: Vec<Handle>,
        reserved: Vec<Handle>,
        stale: Vec<Handle>,
    }

    impl TrackedTable {
        fn new<const N: usize>() -> Self {
            Self {
                table: table::<N>(),
                live: Vec::new(),
                reserved: Vec::new(),
                stale: Vec::new(),
            }
        }
    }

    fn scan_free<T>(table: &HandleTable<T>) -> usize {
        table
            .slots
            .iter()
            .filter(|slot| matches!(slot, Slot::Free { .. }))
            .count()
    }

    fn assert_free_count<T: Copy>(table: &HandleTable<T>) {
        let scanned = scan_free(table);
        assert_eq!(table.free_slots(), scanned);
        assert_eq!(table.has_free_slot(), scanned > 0);
    }

    fn advance_slot_to_last_generation(table: &mut Table) -> Handle {
        loop {
            let handle = table.insert(console(RWD), 0).unwrap();
            assert_free_count(table);
            if handle.generation() == u16::MAX {
                return handle;
            }
            table.close(handle).unwrap();
            assert_free_count(table);
        }
    }

    #[test]
    fn free_slots_matches_scan_across_pseudo_random_operations() {
        let empty = Table::empty();
        assert_free_count(&empty);

        let mut rng = Prng(0x9e37_79b9_7f4a_7c15);
        let mut tables = [TrackedTable::new::<8>(), TrackedTable::new::<6>()];
        assert_free_count(&tables[0].table);
        assert_free_count(&tables[1].table);

        let mut next_object = 1u32;
        let mut inserted = 0usize;
        let mut reserved_ok = 0usize;
        let mut reserved_oom = 0usize;
        let mut filled = 0usize;
        let mut cancelled = 0usize;
        let mut closed = 0usize;
        let mut duplicated = 0usize;
        let mut transferred = 0usize;
        let mut drained = 0usize;

        for _ in 0..1500 {
            let which = rng.next_usize(2);
            let op = rng.next_usize(9);

            match op {
                0 => {
                    let target = &mut tables[which];
                    next_object += 1;
                    if let Ok(handle) = target.table.insert(console(RWD), next_object) {
                        target.live.push(handle);
                        inserted += 1;
                    }
                }
                1 => {
                    let target = &mut tables[which];
                    let count = rng.next_usize(5);
                    let mut tokens = [None; 4];
                    let slice = &mut tokens[..count];
                    match target.table.reserve(slice) {
                        Ok(()) => {
                            if count > 0 {
                                reserved_ok += 1;
                            }
                            for token in slice.iter().flatten() {
                                target.reserved.push(*token);
                            }
                        }
                        Err(AxiomError::OutOfMemory) => reserved_oom += 1,
                        Err(error) => panic!("unexpected reserve error: {error:?}"),
                    }
                }
                2 => {
                    let target = &mut tables[which];
                    if !target.reserved.is_empty() {
                        let pick = rng.next_usize(target.reserved.len());
                        let token = target.reserved.swap_remove(pick);
                        next_object += 1;
                        let handle = target
                            .table
                            .fill_reserved(token, (console(RWD), next_object));
                        target.live.push(handle);
                        filled += 1;
                    }
                }
                3 => {
                    let target = &mut tables[which];
                    if !target.reserved.is_empty() {
                        let pick = rng.next_usize(target.reserved.len());
                        let token = target.reserved.swap_remove(pick);
                        target.table.cancel_reserved(token);
                        cancelled += 1;
                    }
                }
                4 => {
                    let target = &mut tables[which];
                    if !target.live.is_empty() {
                        let pick = rng.next_usize(target.live.len());
                        let handle = target.live.swap_remove(pick);
                        target.table.close(handle).unwrap();
                        target.stale.push(handle);
                        closed += 1;
                    }
                }
                5 => {
                    let target = &mut tables[which];
                    if !target.stale.is_empty() {
                        let pick = rng.next_usize(target.stale.len());
                        let stale = target.stale[pick];
                        assert_eq!(target.table.close(stale), Err(AxiomError::InvalidHandle));
                    }
                }
                6 => {
                    let target = &mut tables[which];
                    if !target.live.is_empty() {
                        let pick = rng.next_usize(target.live.len());
                        let source = target.live[pick];
                        if let Ok(copy) = target.table.duplicate(source, RWD) {
                            target.live.push(copy);
                            duplicated += 1;
                        }
                    }
                }
                7 => {
                    let (source, destination) = if which == 0 {
                        let [first, second] = &mut tables;
                        (first, second)
                    } else {
                        let [first, second] = &mut tables;
                        (second, first)
                    };
                    if !source.live.is_empty() {
                        let pick = rng.next_usize(source.live.len());
                        let handle = source.live[pick];
                        if let Ok(moved) =
                            delegate(&source.table, (handle, RWD), &mut destination.table)
                        {
                            destination.live.push(moved);
                            transferred += 1;
                        }
                    }
                }
                _ => {
                    let target = &mut tables[which];
                    let mut count = 0usize;
                    target.table.close_all(|_| count += 1);
                    assert_eq!(count, target.live.len());
                    target.stale.append(&mut target.live);
                    if count > 0 {
                        drained += 1;
                    }
                }
            }

            assert_free_count(&tables[0].table);
            assert_free_count(&tables[1].table);
        }

        assert!(inserted > 0);
        assert!(reserved_ok > 0);
        assert!(reserved_oom > 0);
        assert!(filled > 0);
        assert!(cancelled > 0);
        assert!(closed > 0);
        assert!(duplicated > 0);
        assert!(transferred > 0);
        assert!(drained > 0);

        // Retire one slot through `close` and another through `close_all`, then
        // continue pseudo-random operations with retired slots present.
        let mut tracked = TrackedTable::new::<4>();
        assert_free_count(&tracked.table);

        let retire_by_close = advance_slot_to_last_generation(&mut tracked.table);
        let keep_occupied = tracked.table.insert(console(RWD), 10).unwrap();
        let mut reserved = [None; 1];
        tracked.table.reserve(&mut reserved).unwrap();
        let reserved_token = reserved[0].unwrap();
        assert_free_count(&tracked.table);

        tracked.table.close(retire_by_close).unwrap();
        assert_eq!(tracked.table.stats().retired, 1);
        assert_free_count(&tracked.table);

        tracked.table.close(keep_occupied).unwrap();
        assert_free_count(&tracked.table);

        let retire_by_close_all = advance_slot_to_last_generation(&mut tracked.table);
        assert_eq!(retire_by_close_all.generation(), u16::MAX);
        let normal = tracked.table.insert(console(RWD), 11).unwrap();
        assert_free_count(&tracked.table);

        let mut drained_objects = Vec::new();
        tracked
            .table
            .close_all(|object| drained_objects.push(object));
        assert_eq!(drained_objects.len(), 2);
        assert_eq!(tracked.table.stats().retired, 2);
        assert_eq!(
            tracked.table.resolve(normal),
            Err(AxiomError::InvalidHandle)
        );
        assert_free_count(&tracked.table);

        tracked.reserved.push(reserved_token);
        for _ in 0..300 {
            match rng.next_usize(7) {
                0 => {
                    next_object += 1;
                    if let Ok(handle) = tracked.table.insert(console(RWD), next_object) {
                        tracked.live.push(handle);
                    }
                }
                1 => {
                    let count = rng.next_usize(4);
                    let mut tokens = [None; 3];
                    if tracked.table.reserve(&mut tokens[..count]).is_ok() {
                        for token in tokens[..count].iter().flatten() {
                            tracked.reserved.push(*token);
                        }
                    }
                }
                2 => {
                    if !tracked.reserved.is_empty() {
                        let pick = rng.next_usize(tracked.reserved.len());
                        let token = tracked.reserved.swap_remove(pick);
                        next_object += 1;
                        let handle = tracked
                            .table
                            .fill_reserved(token, (console(RWD), next_object));
                        tracked.live.push(handle);
                    }
                }
                3 => {
                    if !tracked.reserved.is_empty() {
                        let pick = rng.next_usize(tracked.reserved.len());
                        let token = tracked.reserved.swap_remove(pick);
                        tracked.table.cancel_reserved(token);
                    }
                }
                4 => {
                    if !tracked.live.is_empty() {
                        let pick = rng.next_usize(tracked.live.len());
                        let handle = tracked.live.swap_remove(pick);
                        tracked.table.close(handle).unwrap();
                    }
                }
                5 => {
                    if !tracked.live.is_empty() {
                        let pick = rng.next_usize(tracked.live.len());
                        let source = tracked.live[pick];
                        if let Ok(copy) = tracked.table.duplicate(source, RWD) {
                            tracked.live.push(copy);
                        }
                    }
                }
                _ => {
                    tracked.table.close_all(|_| {});
                    tracked.live.clear();
                }
            }

            assert_free_count(&tracked.table);
        }
        assert_eq!(tracked.table.stats().retired, 2);
    }
}
