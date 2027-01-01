//! A bounded, reference-counted object arena.
//!
//! - The slots lie on the heap. [`Arena::with_slots`] makes all of them, in
//!   place, and nothing later allocates or moves them.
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
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::collections::TryReserveError;
use alloc::vec::Vec;
use core::fmt;

/// A reference to an arena object. Copyable, never a pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId(u32);

impl ObjectId {
    pub const fn new(index: u16, generation: u16) -> Self {
        let [index_low, index_high] = index.to_le_bytes();
        let [generation_low, generation_high] = generation.to_le_bytes();

        Self(u32::from_le_bytes([
            index_low,
            index_high,
            generation_low,
            generation_high,
        ]))
    }

    pub const fn index(self) -> u16 {
        let [low, high, ..] = self.0.to_le_bytes();

        u16::from_le_bytes([low, high])
    }

    pub const fn generation(self) -> u16 {
        let [_, _, low, high] = self.0.to_le_bytes();

        u16::from_le_bytes([low, high])
    }

    pub const fn to_raw(self) -> u32 {
        self.0
    }

    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}

/// A vacant slot set aside for one insertion. Only the reserving arena can
/// fill or cancel it.
#[must_use = "fill or cancel the arena reservation"]
pub struct Reservation(ObjectId);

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

impl fmt::Display for ArenaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Stale => "the id names no live object",
            Self::Full => "every arena slot is in use or retired",
            Self::TooManyReferences => "the object's reference count would overflow",
        };

        f.write_str(message)
    }
}

impl core::error::Error for ArenaError {}

const FIRST_GENERATION: u16 = 1;

enum Slot<T> {
    Free {
        generation: u16,
    },
    Reserved {
        generation: u16,
    },
    Live {
        generation: u16,
        references: u32,
        value: T,
    },
    Retired,
}

impl<T> Slot<T> {
    /// What a slot holding generation `released` becomes once its object
    /// is gone: free for the next generation, or retired if none is left.
    fn after_release(released: u16) -> Self {
        match released.checked_add(1) {
            Some(generation) => Self::Free { generation },
            None => Self::Retired,
        }
    }

    fn into_value(self) -> Option<T> {
        match self {
            Self::Live { value, .. } => Some(value),
            Self::Free { .. } | Self::Reserved { .. } | Self::Retired => None,
        }
    }
}

/// Live objects in a fixed number of slots.
pub struct Arena<T> {
    /// As many as [`Arena::with_slots`] made. None is added or removed.
    slots: Vec<Slot<T>>,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T> Arena<T> {
    /// An arena without slots, which is full. It needs no memory.
    pub const fn empty() -> Self {
        Self { slots: Vec::new() }
    }

    /// An arena with `N` free slots.
    ///
    /// # Errors
    ///
    /// Without room for them on the heap.
    pub fn with_slots<const N: usize>() -> Result<Self, TryReserveError> {
        const {
            assert!(N > 0 && N <= 1 << 16, "arena capacity must be 1..=65536");
        }

        let mut slots = Vec::new();
        slots.try_reserve_exact(N)?;
        slots.resize_with(N, || Slot::Free {
            generation: FIRST_GENERATION,
        });
        Ok(Self { slots })
    }

    /// Bytes occupied by one slot in the backing allocation.
    pub const SLOT_BYTES: usize = size_of::<Slot<T>>();

    /// Whether [`Arena::insert`] would find a slot: one that is neither live
    /// nor retired.
    pub fn has_free_slot(&self) -> bool {
        self.has_free_slots(1)
    }

    /// Whether [`Arena::insert`] would find a slot `count` times in a row.
    pub fn has_free_slots(&self, count: usize) -> bool {
        let free = self
            .slots
            .iter()
            .filter(|slot| matches!(slot, Slot::Free { .. }));
        free.take(count).count() == count
    }

    /// Stores `value` with one reference, which the caller now owns.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Full`] if every slot is live or retired.
    pub fn insert(&mut self, value: T) -> Result<ObjectId, ArenaError> {
        let (id, slot) = self.free_slot()?;
        *slot = Slot::Live {
            generation: id.generation(),
            references: 1,
            value,
        };
        Ok(id)
    }

    /// Sets aside a slot without making an object visible.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Full`] if no slot is available.
    pub fn reserve(&mut self) -> Result<Reservation, ArenaError> {
        let (id, slot) = self.free_slot()?;
        *slot = Slot::Reserved {
            generation: id.generation(),
        };
        Ok(Reservation(id))
    }

    /// Makes the object live with one reference.
    ///
    /// # Panics
    ///
    /// If the token does not name a reservation in this arena.
    pub fn fill_reserved(&mut self, reservation: Reservation, value: T) -> ObjectId {
        let id = reservation.0;
        *self.reserved_slot(reservation) = Slot::Live {
            generation: id.generation(),
            references: 1,
            value,
        };
        id
    }

    /// Returns a reservation to the free slots without consuming its generation.
    ///
    /// # Panics
    ///
    /// If the token does not name a reservation in this arena.
    pub fn cancel_reserved(&mut self, reservation: Reservation) {
        let generation = reservation.0.generation();
        *self.reserved_slot(reservation) = Slot::Free { generation };
    }

    fn reserved_slot(&mut self, Reservation(id): Reservation) -> &mut Slot<T> {
        let Some(slot) = self.slots.get_mut(usize::from(id.index())) else {
            panic!("the token must name a slot in this arena");
        };
        assert!(
            matches!(*slot, Slot::Reserved { generation } if generation == id.generation()),
            "the token must name a reserved slot in this arena"
        );
        slot
    }

    fn free_slot(&mut self) -> Result<(ObjectId, &mut Slot<T>), ArenaError> {
        // `with_slots` keeps the slots within the 16 index bits, so the zip never
        // cuts them short.
        for (index, slot) in (0..=u16::MAX).zip(self.slots.iter_mut()) {
            if let Slot::Free { generation } = *slot {
                return Ok((ObjectId::new(index, generation), slot));
            }
        }

        Err(ArenaError::Full)
    }

    /// The object `id` names.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn get(&self, id: ObjectId) -> Result<&T, ArenaError> {
        match self.slots.get(usize::from(id.index())) {
            Some(Slot::Live {
                generation, value, ..
            }) if *generation == id.generation() => Ok(value),
            _ => Err(ArenaError::Stale),
        }
    }

    /// The object `id` names, mutably.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn get_mut(&mut self, id: ObjectId) -> Result<&mut T, ArenaError> {
        match self.slots.get_mut(usize::from(id.index())) {
            Some(Slot::Live {
                generation, value, ..
            }) if *generation == id.generation() => Ok(value),
            _ => Err(ArenaError::Stale),
        }
    }

    /// Adds a reference to a live object.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object, and
    /// [`ArenaError::TooManyReferences`] if the count would overflow.
    pub fn retain(&mut self, id: ObjectId) -> Result<(), ArenaError> {
        let references = self.references_mut(id)?;
        *references = references
            .checked_add(1)
            .ok_or(ArenaError::TooManyReferences)?;

        Ok(())
    }

    /// Drops a reference. Returns the object if that was the last one; it has
    /// then left the arena, and every id to it is stale.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn release(&mut self, id: ObjectId) -> Result<Option<T>, ArenaError> {
        let slot = self
            .slots
            .get_mut(usize::from(id.index()))
            .ok_or(ArenaError::Stale)?;
        let Slot::Live {
            generation,
            references,
            ..
        } = slot
        else {
            return Err(ArenaError::Stale);
        };
        if *generation != id.generation() {
            return Err(ArenaError::Stale);
        }

        if *references > 1 {
            *references -= 1;
            return Ok(None);
        }

        let released = core::mem::replace(slot, Slot::after_release(id.generation()));
        Ok(released.into_value())
    }

    /// References held on a live object.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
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

    /// The current id at `index`, if that slot holds a live object.
    pub fn id_at(&self, index: u16) -> Option<ObjectId> {
        let Slot::Live { generation, .. } = self.slots.get(usize::from(index))? else {
            return None;
        };

        Some(ObjectId::new(index, *generation))
    }

    /// Live objects, with their ids.
    pub fn iter(&self) -> impl Iterator<Item = (ObjectId, &T)> {
        (0..=u16::MAX)
            .zip(self.slots.iter())
            .filter_map(|(index, slot)| match slot {
                Slot::Live {
                    generation, value, ..
                } => Some((ObjectId::new(index, *generation), value)),
                Slot::Free { .. } | Slot::Reserved { .. } | Slot::Retired => None,
            })
    }

    /// Reservations in progress, distinct from live and free slots.
    pub fn reserved_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| matches!(slot, Slot::Reserved { .. }))
            .count()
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

    fn arena<const N: usize>() -> Arena<u32> {
        Arena::with_slots::<N>().unwrap()
    }

    #[test]
    fn an_arena_without_slots_is_full() {
        let mut arena = Arena::empty();

        assert!(!arena.has_free_slot());
        assert_eq!(arena.insert(7), Err(ArenaError::Full));
        assert_eq!(arena.get(ObjectId::new(0, 1)), Err(ArenaError::Stale));
        assert_eq!(arena.live(), 0);
    }

    #[test]
    fn reservation_is_invisible_and_cancellation_keeps_its_generation() {
        let mut arena = arena::<1>();
        let reserved = arena.reserve().unwrap();
        let id = reserved.0;

        assert!(!arena.has_free_slot());
        assert!(matches!(arena.reserve(), Err(ArenaError::Full)));
        assert_eq!(arena.insert(1), Err(ArenaError::Full));
        assert_eq!(arena.get(id), Err(ArenaError::Stale));
        assert_eq!(arena.live(), 0);

        arena.cancel_reserved(reserved);
        let reserved_again = arena.reserve().unwrap();
        assert_eq!(arena.fill_reserved(reserved_again, 2), id);
        assert_eq!(arena.references(id), Ok(1));
        assert_eq!(arena.release(id), Ok(Some(2)));
    }

    #[test]
    fn insert_get_and_mutate() {
        let mut arena = arena::<4>();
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
        let mut arena = arena::<4>();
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
        let mut arena = arena::<1>();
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
        let mut arena = arena::<2>();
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
        let mut arena = arena::<2>();
        let first = arena.insert(1).unwrap();
        arena.insert(2).unwrap();
        assert_eq!(arena.insert(3), Err(ArenaError::Full));

        arena.release(first).unwrap();

        assert!(arena.insert(3).is_ok(), "releasing frees capacity");
    }

    #[test]
    fn has_free_slot_matches_what_insert_can_do() {
        let mut arena = arena::<2>();
        assert!(arena.has_free_slot());
        let first = arena.insert(1).unwrap();
        assert!(arena.has_free_slot());
        arena.insert(2).unwrap();
        assert!(!arena.has_free_slot());
        arena.release(first).unwrap();
        assert!(arena.has_free_slot());
    }

    #[test]
    fn has_free_slots_counts_no_live_slot() {
        let mut arena = arena::<3>();
        assert!(arena.has_free_slots(3) && !arena.has_free_slots(4));
        let first = arena.insert(1).unwrap();
        arena.insert(2).unwrap();
        assert!(arena.has_free_slots(1) && !arena.has_free_slots(2));
        arena.release(first).unwrap();
        assert!(arena.has_free_slots(2), "the free slots need no order");
        assert!(arena.has_free_slots(0));
    }

    #[test]
    fn a_retired_slot_is_not_free() {
        let mut arena = arena::<1>();
        while let Ok(id) = arena.insert(0) {
            arena.release(id).unwrap();
        }
        assert!(!arena.has_free_slot());
    }

    #[test]
    fn reference_count_cannot_overflow() {
        let mut arena = arena::<1>();
        let id = arena.insert(1).unwrap();

        if let Some(Slot::Live { references, .. }) = arena.slots.get_mut(0) {
            *references = u32::MAX;
        }

        assert_eq!(arena.retain(id), Err(ArenaError::TooManyReferences));
    }

    #[test]
    fn slot_retires_when_generations_run_out() {
        let mut arena = arena::<1>();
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
        let mut arena = arena::<4>();
        let a = arena.insert(10).unwrap();
        let b = arena.insert(20).unwrap();
        let c = arena.insert(30).unwrap();
        arena.release(b).unwrap();

        let live: Vec<_> = arena.iter().map(|(id, value)| (id, *value)).collect();
        assert_eq!(live, [(a, 10), (c, 30)]);
    }

    #[test]
    fn id_at_reports_only_live_slots_and_uses_the_current_generation() {
        let mut arena = Arena::with_slots::<1>().expect("arena");
        assert_eq!(arena.id_at(0), None);
        assert_eq!(arena.id_at(1), None);
        let reserved = arena.reserve().expect("slot");
        assert_eq!(arena.id_at(0), None);
        let first = arena.fill_reserved(reserved, 17);
        assert_eq!(arena.id_at(0), Some(first));
        assert_eq!(arena.release(first), Ok(Some(17)));
        assert_eq!(arena.id_at(0), None);
        let second = arena.insert(19).expect("reused slot");
        assert_ne!(first, second);
        assert_eq!(arena.id_at(0), Some(second));
    }

    #[test]
    fn an_id_keeps_its_index_and_generation_through_the_raw_value() {
        let id = ObjectId::new(0xABCD, 0x1234);

        assert_eq!(id.to_raw(), 0x1234_ABCD);
        assert_eq!(ObjectId::from_raw(id.to_raw()), id);
        assert_eq!((id.index(), id.generation()), (0xABCD, 0x1234));
    }

    #[test]
    fn every_error_has_a_distinct_message() {
        let messages = [
            ArenaError::Stale.to_string(),
            ArenaError::Full.to_string(),
            ArenaError::TooManyReferences.to_string(),
        ];

        assert_ne!(messages[0], messages[1]);
        assert_ne!(messages[1], messages[2]);
        assert_ne!(messages[0], messages[2]);
    }
}
