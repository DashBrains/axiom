//! A bounded, allocation-free, reference-counted object arena.
//!
//! - An [`ObjectId`] is a copyable token: a 16-bit slot index and a 16-bit
//!   generation. Generations start at 1, so the raw value 0 is never valid.
//! - Every id held anywhere (a handle-table entry, a process's reference to
//!   its address space) owns one reference. [`Arena::insert`] creates the
//!   object with one reference, and [`Arena::retain`] adds one.
//! - [`Arena::release`] drops one reference. The last one removes the object
//!   and hands it back, so the caller can destroy it outside any lock. The
//!   slot's generation is bumped, so every outstanding id to it goes stale.
//!   A slot whose generation would wrap is retired forever.
//!
//! No `unsafe`, no allocation.

#![cfg_attr(not(test), no_std)]

/// A reference to an arena object. Copyable, never a pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId(u32);

impl ObjectId {
    pub const fn new(index: u16, generation: u16) -> Self {
        Self(((generation as u32) << 16) | index as u32)
    }

    pub const fn index(self) -> u16 {
        self.0 as u16
    }

    pub const fn generation(self) -> u16 {
        (self.0 >> 16) as u16
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}

/// Arena failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArenaError {
    /// The id names no live object (bad slot or stale generation).
    Stale,
    /// Every slot is in use or retired.
    Full,
    /// The reference count would overflow.
    TooManyReferences,
}

const FIRST_GENERATION: u16 = 1;

enum Slot<T> {
    Free {
        generation: u16,
    },
    Live {
        generation: u16,
        references: u32,
        value: T,
    },
    Retired,
}

/// Up to `N` live objects.
pub struct Arena<T, const N: usize> {
    slots: [Slot<T>; N],
}

impl<T, const N: usize> Default for Arena<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Arena<T, N> {
    const VALID_CAPACITY: () = assert!(N > 0 && N <= 1 << 16, "arena capacity must be 1..=65536");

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

    /// Whether [`Arena::insert`] would find a slot: one that is neither live
    /// nor retired.
    pub fn has_free_slot(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot, Slot::Free { .. }))
    }

    /// Stores `value` with one reference, which the caller now owns.
    pub fn insert(&mut self, value: T) -> Result<ObjectId, ArenaError> {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if let Slot::Free { generation } = *slot {
                let index = u16::try_from(index).map_err(|_| ArenaError::Full)?;
                *slot = Slot::Live {
                    generation,
                    references: 1,
                    value,
                };
                return Ok(ObjectId::new(index, generation));
            }
        }
        Err(ArenaError::Full)
    }

    pub fn get(&self, id: ObjectId) -> Result<&T, ArenaError> {
        match self.slots.get(usize::from(id.index())) {
            Some(Slot::Live {
                generation, value, ..
            }) if *generation == id.generation() => Ok(value),
            _ => Err(ArenaError::Stale),
        }
    }

    pub fn get_mut(&mut self, id: ObjectId) -> Result<&mut T, ArenaError> {
        match self.slots.get_mut(usize::from(id.index())) {
            Some(Slot::Live {
                generation, value, ..
            }) if *generation == id.generation() => Ok(value),
            _ => Err(ArenaError::Stale),
        }
    }

    /// Adds a reference to a live object.
    pub fn retain(&mut self, id: ObjectId) -> Result<(), ArenaError> {
        let references = self.references_mut(id)?;
        *references = references
            .checked_add(1)
            .ok_or(ArenaError::TooManyReferences)?;
        Ok(())
    }

    /// Drops a reference. Returns the object if that was the last one; it has
    /// then left the arena, and every id to it is stale.
    pub fn release(&mut self, id: ObjectId) -> Result<Option<T>, ArenaError> {
        let references = self.references_mut(id)?;
        if *references > 1 {
            *references -= 1;
            return Ok(None);
        }
        let slot = self
            .slots
            .get_mut(usize::from(id.index()))
            .ok_or(ArenaError::Stale)?;
        let next = match id.generation().checked_add(1) {
            Some(generation) => Slot::Free { generation },
            None => Slot::Retired,
        };
        match core::mem::replace(slot, next) {
            Slot::Live { value, .. } => Ok(Some(value)),
            other => {
                // Unreachable: `references_mut` just found this slot live.
                *slot = other;
                Err(ArenaError::Stale)
            }
        }
    }

    /// References held on a live object.
    pub fn references(&self, id: ObjectId) -> Result<u32, ArenaError> {
        match self.slots.get(usize::from(id.index())) {
            Some(Slot::Live {
                generation,
                references,
                ..
            }) if *generation == id.generation() => Ok(*references),
            _ => Err(ArenaError::Stale),
        }
    }

    /// Live objects, with their ids.
    pub fn iter(&self) -> impl Iterator<Item = (ObjectId, &T)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| match slot {
                Slot::Live {
                    generation, value, ..
                } => Some((ObjectId::new(index as u16, *generation), value)),
                _ => None,
            })
    }

    /// Number of live objects.
    pub fn live(&self) -> usize {
        self.iter().count()
    }

    fn references_mut(&mut self, id: ObjectId) -> Result<&mut u32, ArenaError> {
        match self.slots.get_mut(usize::from(id.index())) {
            Some(Slot::Live {
                generation,
                references,
                ..
            }) if *generation == id.generation() => Ok(references),
            _ => Err(ArenaError::Stale),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_and_mutate() {
        let mut arena = Arena::<u32, 4>::new();
        let id = arena.insert(7).unwrap();
        assert_ne!(id.generation(), 0);
        assert_eq!(arena.get(id), Ok(&7));
        *arena.get_mut(id).unwrap() = 8;
        assert_eq!(arena.get(id), Ok(&8));
        assert_eq!(arena.references(id), Ok(1));
        assert_eq!(arena.live(), 1);
    }

    #[test]
    fn last_release_returns_the_object_and_stales_the_id() {
        let mut arena = Arena::<u32, 4>::new();
        let id = arena.insert(7).unwrap();
        arena.retain(id).unwrap();
        assert_eq!(arena.references(id), Ok(2));
        assert_eq!(arena.release(id), Ok(None), "one reference remains");
        assert_eq!(arena.get(id), Ok(&7));
        assert_eq!(
            arena.release(id),
            Ok(Some(7)),
            "the last reference returns it"
        );
        assert_eq!(arena.get(id), Err(ArenaError::Stale));
        assert_eq!(arena.retain(id), Err(ArenaError::Stale));
        assert_eq!(
            arena.release(id),
            Err(ArenaError::Stale),
            "no double release"
        );
        assert_eq!(arena.live(), 0);
    }

    #[test]
    fn a_reused_slot_does_not_revive_old_ids() {
        let mut arena = Arena::<u32, 1>::new();
        let old = arena.insert(1).unwrap();
        arena.release(old).unwrap();
        let new = arena.insert(2).unwrap();
        assert_eq!(new.index(), old.index());
        assert_ne!(new.generation(), old.generation());
        assert_eq!(arena.get(old), Err(ArenaError::Stale));
        assert_eq!(arena.get(new), Ok(&2));
    }

    #[test]
    fn invalid_ids_are_stale() {
        let mut arena = Arena::<u32, 2>::new();
        arena.insert(1).unwrap();
        for id in [
            ObjectId::new(5, 1),
            ObjectId::new(1, 1),
            ObjectId::new(0, 2),
            ObjectId::new(0, 0),
        ] {
            assert_eq!(arena.get(id), Err(ArenaError::Stale));
            assert_eq!(arena.retain(id), Err(ArenaError::Stale));
            assert_eq!(arena.release(id), Err(ArenaError::Stale));
        }
    }

    #[test]
    fn full_arena_rejects_inserts() {
        let mut arena = Arena::<u32, 2>::new();
        let first = arena.insert(1).unwrap();
        arena.insert(2).unwrap();
        assert_eq!(arena.insert(3), Err(ArenaError::Full));
        arena.release(first).unwrap();
        assert!(arena.insert(3).is_ok(), "releasing frees capacity");
    }

    #[test]
    fn has_free_slot_matches_what_insert_can_do() {
        let mut arena = Arena::<u32, 2>::new();
        assert!(arena.has_free_slot());
        let first = arena.insert(1).unwrap();
        assert!(arena.has_free_slot());
        arena.insert(2).unwrap();
        assert!(!arena.has_free_slot());
        arena.release(first).unwrap();
        assert!(arena.has_free_slot());
    }

    #[test]
    fn a_retired_slot_is_not_free() {
        let mut arena = Arena::<u32, 1>::new();
        while let Ok(id) = arena.insert(0) {
            arena.release(id).unwrap();
        }
        assert!(!arena.has_free_slot());
    }

    #[test]
    fn reference_count_cannot_overflow() {
        let mut arena = Arena::<u32, 1>::new();
        let id = arena.insert(1).unwrap();
        if let Some(Slot::Live { references, .. }) = arena.slots.get_mut(0) {
            *references = u32::MAX;
        }
        assert_eq!(arena.retain(id), Err(ArenaError::TooManyReferences));
    }

    #[test]
    fn slot_retires_when_generations_run_out() {
        let mut arena = Arena::<u32, 1>::new();
        let mut cycles = 0u32;
        while let Ok(id) = arena.insert(0) {
            arena.release(id).unwrap();
            cycles += 1;
        }
        assert_eq!(cycles, u32::from(u16::MAX));
        assert_eq!(arena.live(), 0);
        assert_eq!(arena.insert(0), Err(ArenaError::Full));
    }

    #[test]
    fn iter_lists_live_objects_with_their_ids() {
        let mut arena = Arena::<u32, 4>::new();
        let a = arena.insert(10).unwrap();
        let b = arena.insert(20).unwrap();
        let c = arena.insert(30).unwrap();
        arena.release(b).unwrap();
        let live: Vec<_> = arena.iter().map(|(id, value)| (id, *value)).collect();
        assert_eq!(live, [(a, 10), (c, 30)]);
    }
}
