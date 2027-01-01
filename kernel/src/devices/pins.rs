//! The memory that the driver of one assigned device has pinned (ADR 0060).
//!
//! A pin has one reference to its memory object, so the pages stay with the object while
//! the device can reach them, whatever happens to the mappings, the handles, and the
//! driver. The references leave one by one after a confirmed reset and its fence. If the
//! reset is not confirmed, the pins stay with the device until a later one succeeds (D14).

use object_arena::ObjectId;

use crate::objects::jobs::Charge;

/// Pins that one device has at once.
pub(crate) const MAX_PINS: usize = 32;
/// Pages in all pins of one device. A page in two of them counts twice.
pub(crate) const MAX_PINNED_PAGES: u64 = 4096;

/// Some pages of one memory object. Which ones matters to the device alone, because the
/// reference keeps the whole object.
pub(crate) struct Pin {
    /// The memory object, with one reference to it.
    pub(crate) memory: ObjectId,
    pub(crate) pages: u64,
    pub(crate) charge: Charge,
}

#[derive(Default)]
pub(super) struct Pins([Option<Pin>; MAX_PINS]);

impl Pins {
    /// Whether another pin of `pages` pages is within the limits of the device.
    pub(super) fn has_room(&self, pages: u64) -> bool {
        self.0.iter().any(Option::is_none)
            && self
                .pages()
                .checked_add(pages)
                .is_some_and(|sum| sum <= MAX_PINNED_PAGES)
    }

    /// Keeps the reference of `pin`.
    ///
    /// # Panics
    ///
    /// If there is no free place. The caller has asked for one with
    /// [`has_room`](Self::has_room) in the same hold.
    pub(super) fn add(&mut self, pin: Pin) {
        let Some(place) = self.0.iter_mut().find(|place| place.is_none()) else {
            panic!("a pin was not checked against the limits of its device (D14)");
        };
        *place = Some(pin);
    }

    /// Gives one pin to the caller, who drops its reference.
    pub(super) fn take(&mut self) -> Option<Pin> {
        self.0.iter_mut().find_map(Option::take)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.iter().all(Option::is_none)
    }

    pub(super) fn pages(&self) -> u64 {
        self.0.iter().flatten().map(|pin| pin.pages).sum()
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn iter(&self) -> impl Iterator<Item = &Pin> {
        self.0.iter().flatten()
    }
}
