//! The interrupts of one assigned device: which entries of its MSI-X table its drivers
//! have used, and the vector of each (ADR 0060).
//!
//! An entry gets its vector with its first interrupt and keeps it until the device is
//! reset, so a driver cannot use up vectors. If the reset is not confirmed, the vectors
//! stay with the device until a later one succeeds.

use abi::AxiomError;
use abi::device::MAX_INTERRUPTS;
use object_arena::ObjectId;

use super::message_interrupts::MessageTable;
#[cfg(feature = "device-hooks")]
use super::reset::hooks;
use crate::arch::{self, InterruptSource, MessageInterrupt};

/// The interrupt objects of one device.
pub(crate) type InterruptObjects = [Option<ObjectId>; MAX_INTERRUPTS];

/// One entry of the table that has had an interrupt.
struct Binding {
    entry: u16,
    vector: MessageInterrupt,
    /// The interrupt object, while its handle is open. This is no reference.
    object: Option<ObjectId>,
}

#[derive(Default)]
pub(super) struct Interrupts {
    bindings: [Option<Binding>; MAX_INTERRUPTS],
}

/// Why a driver does not get an interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InterruptError {
    NoEntry,
    /// The entry has an interrupt object.
    Exists,
    /// The device has [`MAX_INTERRUPTS`], or no vector is free.
    NoRoom,
    /// The object or its handle could not be made.
    NoObject(AxiomError),
    /// The device does not keep its message. The object has to go again.
    Refused,
}

impl Interrupts {
    /// Makes an interrupt of entry `index` of `table`, and lets it deliver. `make` makes
    /// the object after every other check. The device is running.
    pub(super) fn create(
        &mut self,
        (table, index): (&mut MessageTable, u32),
        make: impl FnOnce(InterruptSource) -> Result<ObjectId, AxiomError>,
    ) -> Result<(), InterruptError> {
        // A device is one function until the kernel can assign several, so an index above
        // 65,535 names no entry of it.
        let entry = u16::try_from(index)
            .ok()
            .filter(|&entry| table.has_entry(entry))
            .ok_or(InterruptError::NoEntry)?;
        let has_entry =
            |place: &Option<Binding>| place.as_ref().is_some_and(|found| found.entry == entry);
        let place = self
            .bindings
            .iter()
            .position(has_entry)
            .or_else(|| self.bindings.iter().position(Option::is_none));
        let place = place
            .and_then(|place| self.bindings.get_mut(place))
            .ok_or(InterruptError::NoRoom)?;

        let is_new = place.is_none();
        let binding = match place {
            Some(Binding {
                object: Some(_), ..
            }) => return Err(InterruptError::Exists),
            Some(binding) => binding,
            None => place.insert(Binding {
                entry,
                vector: arch::message_interrupt().map_err(|_| InterruptError::NoRoom)?,
                object: None,
            }),
        };
        let result = binding.open(table, make);

        if result.is_err()
            && is_new
            && let Some(binding) = place.take()
        {
            binding.vector.undo();
        }
        result
    }

    /// Masks the entry of an interrupt object that goes. The device is running.
    pub(super) fn close(&mut self, object: ObjectId) {
        for binding in self.bindings.iter_mut().flatten() {
            if binding.object == Some(object) {
                binding.object = None;
                binding.vector.source().close();
            }
        }
    }

    /// Masks every entry for the last time, before the table stops answering. Returns the
    /// interrupt objects, whose waits are over.
    pub(super) fn silence(&mut self) -> InterruptObjects {
        self.bindings.each_mut().map(|place| {
            let binding = place.as_mut()?;
            binding.vector.source().silence();
            binding.object.take()
        })
    }

    /// Gives the vectors back after a confirmed reset and its fence. Returns whether all of
    /// them are free now. A message of the others is still to be taken, and the caller comes
    /// again.
    pub(super) fn release(&mut self) -> bool {
        #[cfg(feature = "device-hooks")]
        let had_vectors = self.bindings.iter().any(Option::is_some);

        for place in &mut self.bindings {
            let Some(Binding {
                entry,
                vector,
                object,
            }) = place.take()
            else {
                continue;
            };
            #[cfg(feature = "device-hooks")]
            let _late = hooks::LateMessage::before_release(vector.source());

            if let Err(vector) = vector.give_back() {
                *place = Some(Binding {
                    entry,
                    vector,
                    object,
                });
            }
        }

        let is_free = self.bindings.iter().all(Option::is_none);
        #[cfg(feature = "device-hooks")]
        if had_vectors {
            hooks::note(if is_free {
                hooks::Event::Returned
            } else {
                hooks::Event::Kept
            });
        }
        is_free
    }

    /// The source of an entry that has a vector (test kernels).
    #[cfg(any(
        feature = "test-udev-blk",
        feature = "test-udev-driver",
        feature = "test-udev-negative",
        feature = "test-udev-set"
    ))]
    pub(super) fn source(&self, entry: u16) -> Option<InterruptSource> {
        self.bindings
            .iter()
            .flatten()
            .find(|binding| binding.entry == entry)
            .map(|binding| binding.vector.source())
    }
}

impl Binding {
    /// Makes the object, writes the message, and lets the entry deliver with a new count.
    fn open(
        &mut self,
        table: &mut MessageTable,
        make: impl FnOnce(InterruptSource) -> Result<ObjectId, AxiomError>,
    ) -> Result<(), InterruptError> {
        let source = self.vector.source();
        let object = make(source).map_err(InterruptError::NoObject)?;
        let mask = table
            .program(self.entry, self.vector.message())
            .ok_or(InterruptError::Refused)?;

        source.open(mask);
        self.object = Some(object);
        Ok(())
    }
}
