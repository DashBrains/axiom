//! A bounded, allocation-free handle table.
//!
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

use abi::{AxiomError, Handle, ObjectKind, Rights};

/// Largest capacity whose slot indices fit a handle's 16 index bits.
pub const MAX_CAPACITY: usize = 1 << 16;
const FIRST_GENERATION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry<T> {
    kind: ObjectKind,
    rights: Rights,
    generation: u16,
    object: T,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot<T> {
    Free {
        generation: u16,
    },
    Occupied(Entry<T>),
    /// Generation space exhausted; never reused.
    Retired,
}

/// Table statistics. Contains no slot indices or generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableStats {
    pub capacity: usize,
    pub in_use: usize,
    pub retired: usize,
    per_kind: [usize; ObjectKind::ALL.len()],
}

impl TableStats {
    /// Live handles of `kind`.
    pub fn count(&self, kind: ObjectKind) -> usize {
        self.per_kind[kind.index()]
    }
}

/// Up to `N` live handles to objects referenced by `T`, a kernel-internal
/// reference that the table stores but never interprets.
pub struct HandleTable<T, const N: usize> {
    slots: [Slot<T>; N],
}

impl<T: Copy, const N: usize> Default for HandleTable<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy, const N: usize> HandleTable<T, N> {
    const VALID_CAPACITY: () = assert!(
        N > 0 && N <= MAX_CAPACITY,
        "handle table capacity must be 1..=65536"
    );

    pub const fn new() -> Self {
        let () = Self::VALID_CAPACITY;
        Self {
            slots: [const {
                Slot::Free {
                    generation: FIRST_GENERATION,
                }
            }; N],
        }
    }

    /// Whether [`HandleTable::insert`] would find a slot: one that is neither
    /// occupied nor retired.
    pub fn has_free_slot(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot, Slot::Free { .. }))
    }

    /// Stores a new object and returns its handle.
    pub fn insert(
        &mut self,
        kind: ObjectKind,
        rights: Rights,
        object: T,
    ) -> Result<Handle, AxiomError> {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if let Slot::Free { generation } = *slot {
                // Cannot fail: VALID_CAPACITY keeps every index below 2^16.
                let index = u16::try_from(index).map_err(|_| AxiomError::OutOfMemory)?;
                *slot = Slot::Occupied(Entry {
                    kind,
                    rights,
                    generation,
                    object,
                });
                return Ok(Handle::new(index, generation));
            }
        }
        Err(AxiomError::OutOfMemory)
    }

    /// Resolves `handle`, requiring `kind` and at least `required` rights.
    pub fn get(&self, handle: Handle, kind: ObjectKind, required: Rights) -> Result<T, AxiomError> {
        let entry = self.live_entry(handle)?;
        if entry.kind != kind {
            return Err(AxiomError::WrongKind);
        }
        if !entry.rights.contains(required) {
            return Err(AxiomError::AccessDenied);
        }
        Ok(entry.object)
    }

    /// Resolves `handle` without a kind or rights requirement, returning its
    /// kind, rights, and object.
    pub fn resolve(&self, handle: Handle) -> Result<(ObjectKind, Rights, T), AxiomError> {
        let entry = self.live_entry(handle)?;
        Ok((entry.kind, entry.rights, entry.object))
    }

    /// Invalidates `handle`, frees its slot, and returns the object it
    /// referred to (so the caller can drop its reference).
    pub fn close(&mut self, handle: Handle) -> Result<T, AxiomError> {
        let object = self.live_entry(handle)?.object;
        let next = match handle.generation().checked_add(1) {
            Some(generation) => Slot::Free { generation },
            None => Slot::Retired,
        };
        let slot = self
            .slots
            .get_mut(usize::from(handle.index()))
            .ok_or(AxiomError::InvalidHandle)?;
        *slot = next;
        Ok(object)
    }

    /// Closes every live handle, passing each object to `each`.
    pub fn close_all(&mut self, mut each: impl FnMut(T)) {
        for slot in &mut self.slots {
            if let Slot::Occupied(entry) = *slot {
                *slot = match entry.generation.checked_add(1) {
                    Some(generation) => Slot::Free { generation },
                    None => Slot::Retired,
                };
                each(entry.object);
            }
        }
    }

    /// Creates a second handle to the same object with `rights`, which must
    /// be a subset of the source's; the source must hold `DUPLICATE`.
    pub fn duplicate(&mut self, handle: Handle, rights: Rights) -> Result<Handle, AxiomError> {
        let entry = *self.live_entry(handle)?;
        if !entry.rights.contains(Rights::DUPLICATE) || !entry.rights.contains(rights) {
            return Err(AxiomError::AccessDenied);
        }
        self.insert(entry.kind, rights, entry.object)
    }

    /// Delegates `handle` into another table: the source must hold
    /// `DUPLICATE`, and `rights` must be a subset of the source's rights.
    /// The new handle is valid only in `destination`. Handle values are
    /// per-table identifiers, so it may be numerically equal to an unrelated
    /// handle here.
    pub fn delegate_to<const M: usize>(
        &self,
        handle: Handle,
        rights: Rights,
        destination: &mut HandleTable<T, M>,
    ) -> Result<Handle, AxiomError> {
        let entry = *self.live_entry(handle)?;
        if !entry.rights.contains(Rights::DUPLICATE) || !entry.rights.contains(rights) {
            return Err(AxiomError::AccessDenied);
        }
        destination.insert(entry.kind, rights, entry.object)
    }

    pub fn stats(&self) -> TableStats {
        let mut stats = TableStats {
            capacity: N,
            in_use: 0,
            retired: 0,
            per_kind: [0; ObjectKind::ALL.len()],
        };
        for slot in &self.slots {
            match slot {
                Slot::Occupied(entry) => {
                    stats.in_use += 1;
                    stats.per_kind[entry.kind.index()] += 1;
                }
                Slot::Retired => stats.retired += 1,
                Slot::Free { .. } => {}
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

    const RW: Rights = Rights::READ.union(Rights::WRITE);
    const RWD: Rights = RW.union(Rights::DUPLICATE);

    type Table<const N: usize> = HandleTable<u32, N>;

    #[test]
    fn valid_lookup_returns_the_object() {
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Console, RW, 7).unwrap();
        assert_eq!(table.get(handle, ObjectKind::Console, Rights::READ), Ok(7));
        assert_eq!(table.get(handle, ObjectKind::Console, RW), Ok(7));
        assert_eq!(table.get(handle, ObjectKind::Console, Rights::NONE), Ok(7));
        assert_ne!(handle.generation(), 0);
    }

    #[test]
    fn invalid_slots_are_rejected() {
        let mut table = Table::<4>::new();
        table.insert(ObjectKind::Console, RW, 7).unwrap();
        let out_of_range = Handle::new(4, FIRST_GENERATION);
        let free_slot = Handle::new(1, FIRST_GENERATION);
        for handle in [
            out_of_range,
            free_slot,
            Handle::new(u16::MAX, 1),
            Handle::from_raw(0),
        ] {
            assert_eq!(
                table.get(handle, ObjectKind::Console, Rights::NONE),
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
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Console, RW, 7).unwrap();
        let forged = Handle::new(handle.index(), handle.generation() + 1);
        assert_eq!(
            table.get(forged, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::InvalidHandle)
        );
    }

    #[test]
    fn stale_handle_is_rejected_after_slot_reuse() {
        let mut table = Table::<1>::new();
        let old = table.insert(ObjectKind::Console, RW, 1).unwrap();
        table.close(old).unwrap();
        let new = table.insert(ObjectKind::Console, RW, 2).unwrap();
        assert_eq!(new.index(), old.index(), "the slot is reused");
        assert_ne!(new.generation(), old.generation());
        assert_eq!(
            table.get(old, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(table.get(new, ObjectKind::Console, Rights::NONE), Ok(2));
    }

    #[test]
    fn wrong_kind_is_checked_before_rights() {
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Task, Rights::READ, 3).unwrap();
        assert_eq!(
            table.get(handle, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::WrongKind)
        );
        assert_eq!(
            table.get(handle, ObjectKind::Console, Rights::ADMIN),
            Err(AxiomError::WrongKind)
        );
    }

    #[test]
    fn missing_rights_are_denied() {
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Console, Rights::READ, 7).unwrap();
        assert_eq!(
            table.get(handle, ObjectKind::Console, Rights::WRITE),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(
            table.get(handle, ObjectKind::Console, RW),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn close_invalidates_and_double_close_fails() {
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Console, RW, 7).unwrap();
        assert_eq!(table.close(handle), Ok(7), "close returns the object");
        assert_eq!(
            table.get(handle, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(table.close(handle), Err(AxiomError::InvalidHandle));
        assert_eq!(table.stats().in_use, 0);
    }

    #[test]
    fn duplicate_with_reduced_rights() {
        let mut table = Table::<4>::new();
        let source = table.insert(ObjectKind::Console, RWD, 7).unwrap();
        let copy = table.duplicate(source, Rights::WRITE).unwrap();
        assert_ne!(copy, source);
        assert_eq!(table.get(copy, ObjectKind::Console, Rights::WRITE), Ok(7));
        assert_eq!(
            table.get(copy, ObjectKind::Console, Rights::READ),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(
            table.duplicate(copy, Rights::WRITE),
            Err(AxiomError::AccessDenied),
            "the copy lacks DUPLICATE"
        );
        assert_eq!(
            table.get(source, ObjectKind::Console, RWD),
            Ok(7),
            "the source keeps its rights"
        );
    }

    #[test]
    fn duplicate_cannot_escalate_rights() {
        let mut table = Table::<4>::new();
        let source = table.insert(ObjectKind::Console, RWD, 7).unwrap();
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
        let mut table = Table::<4>::new();
        let source = table.insert(ObjectKind::Console, RW, 7).unwrap();
        assert_eq!(
            table.duplicate(source, Rights::READ),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn closing_a_duplicate_leaves_the_other_handle_valid() {
        let mut table = Table::<4>::new();
        let source = table.insert(ObjectKind::Console, RWD, 7).unwrap();
        let copy = table.duplicate(source, Rights::READ).unwrap();
        table.close(source).unwrap();
        assert_eq!(table.get(copy, ObjectKind::Console, Rights::READ), Ok(7));
    }

    #[test]
    fn full_table_rejects_insert_and_duplicate() {
        let mut table = Table::<2>::new();
        let first = table.insert(ObjectKind::Console, RWD, 1).unwrap();
        table.insert(ObjectKind::Task, Rights::READ, 2).unwrap();
        assert_eq!(
            table.insert(ObjectKind::Console, RW, 3),
            Err(AxiomError::OutOfMemory)
        );
        assert_eq!(
            table.duplicate(first, Rights::READ),
            Err(AxiomError::OutOfMemory)
        );
        table.close(first).unwrap();
        assert!(
            table.insert(ObjectKind::Console, RW, 3).is_ok(),
            "closing frees capacity"
        );
    }

    #[test]
    fn has_free_slot_matches_what_insert_can_do() {
        let mut table = Table::<2>::new();
        assert!(table.has_free_slot());
        let first = table.insert(ObjectKind::Console, RW, 1).unwrap();
        assert!(table.has_free_slot());
        table.insert(ObjectKind::Console, RW, 2).unwrap();
        assert!(!table.has_free_slot());
        table.close(first).unwrap();
        assert!(table.has_free_slot());
    }

    #[test]
    fn a_retired_slot_is_not_free() {
        let mut table = Table::<1>::new();
        while let Ok(handle) = table.insert(ObjectKind::Console, RW, 0) {
            table.close(handle).unwrap();
        }
        assert!(!table.has_free_slot());
    }

    #[test]
    fn slot_retires_when_generations_run_out() {
        let mut table = Table::<1>::new();
        let mut cycles = 0u32;
        let mut last = None;
        while let Ok(handle) = table.insert(ObjectKind::Console, RW, 0) {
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
            table.get(last, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::InvalidHandle)
        );
        let stats = table.stats();
        assert_eq!((stats.in_use, stats.retired), (0, 1));
        assert_eq!(
            table.insert(ObjectKind::Console, RW, 0),
            Err(AxiomError::OutOfMemory)
        );
    }

    #[test]
    fn stats_count_per_kind() {
        let mut table = Table::<8>::new();
        let console = table.insert(ObjectKind::Console, RWD, 1).unwrap();
        table.duplicate(console, Rights::READ).unwrap();
        table.insert(ObjectKind::Task, Rights::READ, 2).unwrap();
        table.insert(ObjectKind::MemoryRegion, RW, 3).unwrap();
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
        let mut kernel = Table::<4>::new();
        let mut user = Table::<4>::new();
        let other = kernel.insert(ObjectKind::Task, Rights::READ, 1).unwrap();
        let console = kernel.insert(ObjectKind::Console, RWD, 7).unwrap();
        let delegated = kernel
            .delegate_to(console, Rights::WRITE, &mut user)
            .unwrap();
        assert_eq!(
            user.get(delegated, ObjectKind::Console, Rights::WRITE),
            Ok(7)
        );
        assert_eq!(
            user.get(delegated, ObjectKind::Console, Rights::READ),
            Err(AxiomError::AccessDenied)
        );
        // Values are per-table: the user's first handle equals the kernel's
        // first handle numerically, yet refers to a different entry.
        assert_eq!(delegated, other);
        assert_eq!(
            kernel.get(delegated, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::WrongKind)
        );
        // A kernel handle with no counterpart in the user table is invalid there.
        assert_eq!(
            user.get(console, ObjectKind::Console, Rights::NONE),
            Err(AxiomError::InvalidHandle)
        );
        assert_eq!(kernel.stats().in_use, 2, "the source table is unchanged");
    }

    #[test]
    fn delegation_cannot_escalate_rights() {
        let kernel = {
            let mut table = Table::<4>::new();
            table.insert(ObjectKind::Console, RWD, 7).unwrap();
            table
        };
        let console = Handle::new(0, FIRST_GENERATION);
        let mut user = Table::<4>::new();
        assert_eq!(
            kernel.delegate_to(console, RWD.union(Rights::ADMIN), &mut user),
            Err(AxiomError::AccessDenied)
        );
        assert_eq!(user.stats().in_use, 0);
    }

    #[test]
    fn delegation_requires_the_duplicate_right() {
        let mut kernel = Table::<4>::new();
        let console = kernel.insert(ObjectKind::Console, RW, 7).unwrap();
        let mut user = Table::<4>::new();
        assert_eq!(
            kernel.delegate_to(console, Rights::WRITE, &mut user),
            Err(AxiomError::AccessDenied)
        );
    }

    #[test]
    fn delegation_into_a_full_table_fails() {
        let mut kernel = Table::<4>::new();
        let console = kernel.insert(ObjectKind::Console, RWD, 7).unwrap();
        let mut user = Table::<1>::new();
        kernel
            .delegate_to(console, Rights::WRITE, &mut user)
            .unwrap();
        assert_eq!(
            kernel.delegate_to(console, Rights::WRITE, &mut user),
            Err(AxiomError::OutOfMemory)
        );
    }

    #[test]
    fn delegation_from_an_invalid_handle_fails() {
        let kernel = Table::<4>::new();
        let mut user = Table::<4>::new();
        assert_eq!(
            kernel.delegate_to(Handle::new(0, FIRST_GENERATION), Rights::NONE, &mut user),
            Err(AxiomError::InvalidHandle)
        );
    }

    #[test]
    fn resolve_returns_kind_rights_and_object() {
        let mut table = Table::<4>::new();
        let handle = table.insert(ObjectKind::Console, RW, 7).unwrap();
        assert_eq!(table.resolve(handle), Ok((ObjectKind::Console, RW, 7)));
        table.close(handle).unwrap();
        assert_eq!(table.resolve(handle), Err(AxiomError::InvalidHandle));
    }

    #[test]
    fn close_all_returns_every_object_and_stales_every_handle() {
        let mut table = Table::<4>::new();
        let a = table.insert(ObjectKind::Console, RW, 1).unwrap();
        let b = table.insert(ObjectKind::Task, Rights::READ, 2).unwrap();
        let mut closed = Vec::new();
        table.close_all(|object| closed.push(object));
        assert_eq!(closed, [1, 2]);
        assert_eq!(table.stats().in_use, 0);
        assert_eq!(table.resolve(a), Err(AxiomError::InvalidHandle));
        assert_eq!(table.resolve(b), Err(AxiomError::InvalidHandle));
        let c = table.insert(ObjectKind::Console, RW, 3).unwrap();
        assert_ne!(c, a, "a reused slot has a new generation");
    }
}
