//! A bounded, reference-counted object arena.
//!
//! - The caller provisions slabs on the heap before inserting objects.
//!   Installed slabs and their slots stay in place for the life of the arena.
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

use alloc::boxed::Box;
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

/// Storage for one slab, ready to install without allocating.
pub struct Slab<T, const SLOTS: usize>(Box<[Slot<T>; SLOTS]>);

impl<T, const SLOTS: usize> Slab<T, SLOTS> {
    /// Bytes requested from the allocator for this slab.
    pub const BYTES: usize = SLOTS * size_of::<Slot<T>>();

    /// Acquires backing for one slab.
    ///
    /// # Errors
    ///
    /// The heap has no room for the slab.
    ///
    /// # Panics
    ///
    /// If slab initialization did not fill the reserved backing.
    pub fn allocate() -> Result<Self, TryReserveError> {
        let mut slots = Vec::new();
        slots.try_reserve_exact(SLOTS)?;
        slots.resize_with(SLOTS, || Slot::Free {
            generation: FIRST_GENERATION,
        });
        let slots = slots
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| panic!("an arena slab has exactly SLOTS slots"));
        Ok(Self(slots))
    }
}

const WORD_BITS: usize = u64::BITS as usize;
const WORDS: usize = 4;

/// Live objects in stable slabs. Two bitmap levels locate the lowest free slot.
pub struct Arena<T, const SLABS: usize, const SLOTS: usize = 256> {
    slabs: [Option<Box<[Slot<T>; SLOTS]>>; SLABS],
    installed: usize,
    available_slabs: [u64; WORDS],
    available_slots: [[u64; WORDS]; SLABS],
    free_count: usize,
}

impl<T, const SLABS: usize, const SLOTS: usize> Default for Arena<T, SLABS, SLOTS> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<T, const SLABS: usize, const SLOTS: usize> Arena<T, SLABS, SLOTS> {
    /// An arena without slots. It needs no heap allocation.
    pub const fn empty() -> Self {
        const {
            assert!(SLABS > 0 && SLABS <= WORDS * WORD_BITS);
            assert!(SLOTS > 0 && SLOTS <= WORDS * WORD_BITS);
        };

        Self {
            slabs: [const { None }; SLABS],
            installed: 0,
            available_slabs: [0; WORDS],
            available_slots: [[0; WORDS]; SLABS],
            free_count: 0,
        }
    }

    /// Adds a slab without moving installed slots.
    ///
    /// # Panics
    ///
    /// If the arena is at its slab limit.
    pub fn install(&mut self, Slab(slots): Slab<T, SLOTS>) {
        let slab = self
            .slabs
            .get_mut(self.installed)
            .unwrap_or_else(|| panic!("the arena directory has no room"));
        *slab = Some(slots);
        let free = self
            .available_slots
            .get_mut(self.installed)
            .unwrap_or_else(|| panic!("the installed slab has a bitmap"));
        *free = core::array::from_fn(|word| {
            let used = SLOTS.saturating_sub(word * WORD_BITS).min(WORD_BITS);
            if used == 0 {
                0
            } else {
                u64::MAX >> (WORD_BITS - used)
            }
        });
        set_bit(&mut self.available_slabs, self.installed);
        self.free_count += SLOTS;
        self.installed += 1;
    }

    /// Bytes occupied by one slot in the backing allocation.
    pub const SLOT_BYTES: usize = size_of::<Slot<T>>();

    /// The number of installed slots, including retired slots.
    pub const fn capacity(&self) -> usize {
        self.installed * SLOTS
    }

    /// The number of installed slots available for reservations.
    pub const fn free_slots(&self) -> usize {
        self.free_count
    }

    fn slot(&self, index: u16) -> Option<&Slot<T>> {
        let index = usize::from(index);
        self.slabs
            .get(index / SLOTS)?
            .as_deref()?
            .get(index % SLOTS)
    }

    fn slot_mut(&mut self, index: u16) -> Option<&mut Slot<T>> {
        let index = usize::from(index);
        self.slabs
            .get_mut(index / SLOTS)?
            .as_deref_mut()?
            .get_mut(index % SLOTS)
    }

    /// Whether an insertion would find a free slot.
    pub const fn has_free_slot(&self) -> bool {
        self.has_free_slots(1)
    }

    /// Whether `count` insertions would find free slots.
    pub const fn has_free_slots(&self, count: usize) -> bool {
        self.free_count >= count
    }

    /// Stores `value` with one reference, which the caller now owns.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Full`] if every slot is live or retired.
    pub fn insert(&mut self, value: T) -> Result<ObjectId, ArenaError> {
        let reservation = self.reserve()?;
        Ok(self.fill_reserved(reservation, value))
    }

    /// Sets aside a slot without making an object visible.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Full`] if no slot is available.
    ///
    /// # Panics
    ///
    /// If the installed slabs and the free-slot bitmaps disagree.
    pub fn reserve(&mut self) -> Result<Reservation, ArenaError> {
        let slab = first_bit(&self.available_slabs).ok_or(ArenaError::Full)?;
        let free = self
            .available_slots
            .get_mut(slab)
            .unwrap_or_else(|| panic!("the free slab has a bitmap"));
        let offset = first_bit(free).unwrap_or_else(|| panic!("the free slab has a free slot"));
        clear_bit(free, offset);
        if first_bit(free).is_none() {
            clear_bit(&mut self.available_slabs, slab);
        }
        self.free_count -= 1;

        let index = u16::try_from(slab * SLOTS + offset)
            .unwrap_or_else(|_| panic!("the slot index fits the identity"));
        let slot = self
            .slot_mut(index)
            .unwrap_or_else(|| panic!("the bitmap names an installed slot"));
        let Slot::Free { generation } = *slot else {
            panic!("the bitmap names a free slot");
        };
        *slot = Slot::Reserved { generation };
        Ok(Reservation(ObjectId::new(index, generation)))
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
        let id = reservation.0;
        *self.reserved_slot(reservation) = Slot::Free {
            generation: id.generation(),
        };
        self.mark_free(id.index());
    }

    fn mark_free(&mut self, index: u16) {
        let index = usize::from(index);
        let slab = index / SLOTS;
        let free = self
            .available_slots
            .get_mut(slab)
            .unwrap_or_else(|| panic!("the installed slab has a bitmap"));
        set_bit(free, index % SLOTS);
        set_bit(&mut self.available_slabs, slab);
        self.free_count += 1;
    }

    fn reserved_slot(&mut self, Reservation(id): Reservation) -> &mut Slot<T> {
        let Some(slot) = self.slot_mut(id.index()) else {
            panic!("the token must name a slot in this arena");
        };
        assert!(
            matches!(*slot, Slot::Reserved { generation } if generation == id.generation()),
            "the token must name a reserved slot in this arena"
        );
        slot
    }

    /// The object `id` names.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn get(&self, id: ObjectId) -> Result<&T, ArenaError> {
        match self.slot(id.index()) {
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
        match self.slot_mut(id.index()) {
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
        self.release_with(id, |_| {})
    }

    /// Like [`Self::release`], with a callback before the last reference retires the slot.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn release_with(
        &mut self,
        id: ObjectId,
        before_retire: impl FnOnce(&mut T),
    ) -> Result<Option<T>, ArenaError> {
        let slot = self.slot_mut(id.index()).ok_or(ArenaError::Stale)?;
        let Slot::Live {
            generation,
            references,
            value,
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

        before_retire(value);
        let vacant = Slot::after_release(id.generation());
        let free = matches!(vacant, Slot::Free { .. });
        let released = core::mem::replace(slot, vacant);
        if free {
            self.mark_free(id.index());
        }
        Ok(released.into_value())
    }

    /// References held on a live object.
    ///
    /// # Errors
    ///
    /// [`ArenaError::Stale`] if `id` names no live object.
    pub fn references(&self, id: ObjectId) -> Result<u32, ArenaError> {
        match self.slot(id.index()) {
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
        (0..=u16::MAX)
            .zip(self.slabs.iter().flatten().flat_map(|slab| slab.iter()))
            .filter_map(|(index, slot)| match slot {
                Slot::Live {
                    generation, value, ..
                } => Some((ObjectId::new(index, *generation), value)),
                Slot::Free { .. } | Slot::Reserved { .. } | Slot::Retired => None,
            })
    }

    /// Reservations in progress, distinct from live and free slots.
    pub fn reserved_slots(&self) -> usize {
        self.slabs
            .iter()
            .flatten()
            .flat_map(|slab| slab.iter())
            .filter(|slot| matches!(slot, Slot::Reserved { .. }))
            .count()
    }

    /// Number of live objects.
    pub fn live(&self) -> usize {
        self.iter().count()
    }

    fn references_mut(&mut self, id: ObjectId) -> Result<&mut u32, ArenaError> {
        match self.slot_mut(id.index()) {
            Some(Slot::Live {
                generation,
                references,
                ..
            }) if *generation == id.generation() => Ok(references),
            _ => Err(ArenaError::Stale),
        }
    }
}

fn first_bit(bitmap: &[u64; WORDS]) -> Option<usize> {
    bitmap.iter().enumerate().find_map(|(index, word)| {
        (*word != 0).then(|| index * WORD_BITS + word.trailing_zeros() as usize)
    })
}

fn set_bit(bitmap: &mut [u64; WORDS], index: usize) {
    *bitmap_word(bitmap, index) |= 1 << (index % WORD_BITS);
}

fn clear_bit(bitmap: &mut [u64; WORDS], index: usize) {
    *bitmap_word(bitmap, index) &= !(1 << (index % WORD_BITS));
}

fn bitmap_word(bitmap: &mut [u64; WORDS], index: usize) -> &mut u64 {
    bitmap
        .get_mut(index / WORD_BITS)
        .unwrap_or_else(|| panic!("the bitmap covers every slab and slot"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arena<const N: usize>() -> Arena<u32, 1, N> {
        let mut arena = Arena::empty();
        arena.install(Slab::allocate().unwrap());
        arena
    }

    #[test]
    fn an_arena_without_slots_is_full() {
        let mut arena = Arena::<_, 1>::empty();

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

        if let Some(Slot::Live { references, .. }) = arena.slot_mut(0) {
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
    fn installed_slabs_never_move() {
        let mut arena = Arena::<u32, 8>::empty();
        arena.install(Slab::allocate().unwrap());
        let first = arena.insert(17).unwrap();
        let address = core::ptr::from_ref(arena.get(first).unwrap());
        for _ in 1..8 {
            arena.install(Slab::allocate().unwrap());
            assert_eq!(core::ptr::from_ref(arena.get(first).unwrap()), address);
        }
    }

    #[test]
    fn reservations_and_reuse_match_the_slot_model_across_slabs() {
        enum State {
            Free,
            Reserved(Reservation),
            Live(u32),
        }

        let mut arena = Arena::<u32, 8>::empty();
        let mut model = Vec::new();
        for _ in 0..8 {
            arena.install(Slab::allocate().unwrap());
            for _ in 0..256 {
                let value = u32::try_from(model.len()).unwrap();
                assert_eq!(
                    usize::from(arena.insert(value).unwrap().index()),
                    model.len()
                );
                model.push((1u16, State::Live(value)));
            }
        }

        let mut rng = 39u32;
        for step in 0..6000 {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let start = rng as usize % model.len();
            let order = (start..model.len()).chain(0..start);
            match rng >> 24 & 7 {
                0..=2 => {
                    if let Some(index) = model
                        .iter()
                        .position(|(_, state)| matches!(state, State::Free))
                    {
                        let id = ObjectId::new(index.try_into().unwrap(), model[index].0);
                        let reservation = arena.reserve().unwrap();
                        assert_eq!(reservation.0, id);
                        model[index].1 = State::Reserved(reservation);
                    } else {
                        assert!(matches!(arena.reserve(), Err(ArenaError::Full)));
                    }
                }
                3..=5 => {
                    if let Some(index) = order
                        .into_iter()
                        .find(|&index| matches!(model[index].1, State::Reserved(_)))
                    {
                        let State::Reserved(reservation) =
                            core::mem::replace(&mut model[index].1, State::Free)
                        else {
                            panic!("the model chose a reserved place");
                        };
                        assert_eq!(arena.get(reservation.0), Err(ArenaError::Stale));
                        if rng & 1 == 0 {
                            assert_eq!(
                                arena.fill_reserved(reservation, step).generation(),
                                model[index].0
                            );
                            model[index].1 = State::Live(step);
                        } else {
                            arena.cancel_reserved(reservation);
                        }
                    }
                }
                _ => {
                    if let Some(index) = order
                        .into_iter()
                        .find(|&index| matches!(model[index].1, State::Live(_)))
                    {
                        let (generation, state) = &mut model[index];
                        let State::Live(value) = *state else {
                            panic!("the model chose a live place");
                        };
                        let id = ObjectId::new(index.try_into().unwrap(), *generation);
                        assert_eq!(arena.release(id), Ok(Some(value)));
                        assert_eq!(arena.get(id), Err(ArenaError::Stale));
                        *generation += 1;
                        *state = State::Free;
                    }
                }
            }
            let free = model
                .iter()
                .filter(|(_, state)| matches!(state, State::Free))
                .count();
            let reserved = model
                .iter()
                .filter(|(_, state)| matches!(state, State::Reserved(_)))
                .count();
            assert_eq!(arena.free_slots(), free);
            assert_eq!(arena.reserved_slots(), reserved);
            assert!(arena.has_free_slots(free));
            assert!(!arena.has_free_slots(free + 1));
        }
    }

    #[test]
    fn a_slab_of_retired_slots_is_skipped_and_the_highest_slot_retires() {
        let mut arena = Arena::<u8, 256>::empty();
        for _ in 0..256 {
            arena.install(Slab::allocate().unwrap());
        }
        for index in 0..256 {
            *arena.slot_mut(index).unwrap() = Slot::Free {
                generation: u16::MAX,
            };
            let id = arena.insert(9).unwrap();
            assert_eq!(id, ObjectId::new(index, u16::MAX));
            assert_eq!(arena.release(id), Ok(Some(9)));
            assert_eq!(arena.get(id), Err(ArenaError::Stale));
        }

        let slab_zero_retired = arena.free_slots();
        assert_eq!(slab_zero_retired, 65_536 - 256);
        for index in 256..u16::MAX {
            assert_eq!(arena.insert(0).unwrap(), ObjectId::new(index, 1));
        }
        *arena.slot_mut(u16::MAX).unwrap() = Slot::Free {
            generation: u16::MAX,
        };
        let last = arena.insert(9).unwrap();
        assert_eq!(last, ObjectId::new(u16::MAX, u16::MAX));
        assert_eq!(arena.release(last), Ok(Some(9)));
        assert_eq!(arena.get(last), Err(ArenaError::Stale));
        assert_eq!(arena.free_slots(), 0);
        assert!(matches!(arena.reserve(), Err(ArenaError::Full)));
    }

    #[test]
    fn an_id_keeps_its_index_and_generation_through_the_raw_value() {
        let id = ObjectId::new(0xABCD, 0x1234);

        assert_eq!(id.to_raw(), 0x1234_ABCD);
        assert_eq!(ObjectId::from_raw(id.to_raw()), id);
        assert_eq!((id.index(), id.generation()), (0xABCD, 0x1234));
    }

    #[test]
    fn release_with_runs_only_on_the_last_reference_before_retire() {
        use core::cell::Cell;

        let mut arena = Arena::<Cell<u32>, 1, 4>::empty();
        arena.install(Slab::allocate().unwrap());
        let id = arena.insert(Cell::new(7)).unwrap();
        arena.retain(id).unwrap();

        let mut calls = 0u32;
        assert!(
            arena
                .release_with(id, |_| {
                    calls += 1;
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(calls, 0);
        assert_eq!(arena.get(id).unwrap().get(), 7);

        let stale = ObjectId::new(id.index(), id.generation().wrapping_add(1));
        assert!(matches!(
            arena.release_with(stale, |_| {
                calls += 1;
            }),
            Err(ArenaError::Stale)
        ));
        assert_eq!(calls, 0);

        let released = arena
            .release_with(id, |value| {
                calls += 1;
                assert_eq!(value.replace(9), 7);
            })
            .unwrap()
            .expect("the last reference retires the slot");
        assert_eq!(calls, 1);
        assert_eq!(released.get(), 9);
        assert!(matches!(arena.get(id), Err(ArenaError::Stale)));
        assert_eq!(arena.live(), 0);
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
