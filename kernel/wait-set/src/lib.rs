//! The entries of wait sets and the lists that they are in (ADR 0061, W2 to W4).
//!
//! - **Slots:** a [`Set`] reserves the memory for all its entries when it is made,
//!   so an add never allocates. An entry stays in its slot.
//! - **Numbers:** the number of an entry has its slot in the low bits and a count
//!   of the adds above them. So it is found without a search, and a set never
//!   gives out a number twice.
//! - **Watchers:** each object has a list of the entries that watch it, which can
//!   be in many sets ([`Watchers`]). [`signal`] walks it when the object changes.
//! - **Ready list:** the entries for which something has happened since they were
//!   last found without a condition. A [`Scan`] takes them from the front.
//! - **Polled entries:** an object without signals is looked at in every scan. Its
//!   armed entries wait in a list of their own.
//!
//! The sets and the objects belong to the kernel, which lends them through
//! [`Store`]. Every function here runs in one hold of the kernel lock. Each says
//! how many entries it visits.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

mod scan;
mod set;
mod watchers;

pub use scan::{Found, SCAN_LOOKS, Scan};
pub use set::{MAX_CAPACITY, Set, Watch};
pub use watchers::{Watchers, add, change, count, forget, remove, signal, take_apart};

use object_arena::ObjectId;

/// The sets and the watched objects.
pub trait Store {
    /// The set `id`, which an entry or the caller names, so it exists.
    fn set(&mut self, id: ObjectId) -> &mut Set;

    /// The list of the object `id`, which an entry or the caller names, so it
    /// exists.
    fn watchers(&mut self, id: ObjectId) -> &mut Watchers;

    /// The threads that wait on the set `id` have to look at it again.
    fn wake(&mut self, id: ObjectId);
}

#[cfg(test)]
mod tests;
