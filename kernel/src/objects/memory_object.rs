//! Memory objects: what a range of an address space can show (ADR 0045, ADR 0060).
//!
//! An object has either pages of its own or registers of a device. Registers
//! belong to one use of the device and to one address space. The object names both
//! and has a reference to neither, so a handle or a mapping keeps no device.

use abi::AxiomError;
use abi::device::DeviceState;
use abi::memory::{CACHE_NORMAL, CACHE_UNCACHED, KIND_ANONYMOUS, KIND_DEVICE};
use object_arena::ObjectId;

use crate::arch::paging::UserSource;
use crate::devices::registry::States;
use crate::memory::Pages;
use crate::scheduler::ThreadSet;

/// The state of a memory object.
pub(crate) struct MemoryObject {
    backing: Backing,
    /// Threads of any process that wait for a word of the object. Those that
    /// wait for their own process alone are not here.
    pub word_waiters: ThreadSet,
}

pub(super) enum Backing {
    /// Cleared pages, all committed.
    Pages(Pages),
    Registers(Registers),
}

/// Whole pages of a memory BAR.
pub(crate) struct Registers {
    /// The device object, whose identity never comes back. A device that is not
    /// running any more shows its registers to nobody.
    pub(super) device: ObjectId,
    pub(super) address: pci::Address,
    /// The address space of the driver, the only one that can map them.
    pub(super) space: ObjectId,
    /// Physical address of the first page.
    pub(super) start: u64,
    pub(super) length: u64,
}

impl Registers {
    /// Whether the address space `space` can map the registers now, in the hold
    /// that marks the range.
    ///
    /// # Errors
    ///
    /// `AccessDenied` if it is not that of the driver, and `NotFound` if the device
    /// is not running any more.
    pub(super) fn check_space(&self, space: ObjectId) -> Result<(), AxiomError> {
        if space != self.space {
            return Err(AxiomError::AccessDenied);
        }
        self.check_running(&mut States::lock())
    }

    /// # Errors
    ///
    /// `NotFound` if the device is not running any more.
    pub(super) fn check_running(&self, states: &mut States) -> Result<(), AxiomError> {
        if states.of(self.address, self.device) != DeviceState::Running {
            return Err(AxiomError::NotFound);
        }
        Ok(())
    }
}

impl MemoryObject {
    pub(super) const fn new(backing: Backing) -> Self {
        Self {
            backing,
            word_waiters: ThreadSet::EMPTY,
        }
    }

    /// A register object for testing rejection in a different space. There is
    /// no running device behind it, so it can never supply a page.
    #[cfg(feature = "test-delegate-negative")]
    pub(crate) fn test_registers(space: ObjectId) -> Self {
        Self::new(Backing::Registers(Registers {
            device: ObjectId::from_raw(0),
            address: pci::Address::default(),
            space,
            start: 0,
            length: abi::user::PAGE_SIZE,
        }))
    }

    /// Bytes that a mapping can show.
    pub(crate) const fn size(&self) -> u64 {
        match &self.backing {
            Backing::Pages(pages) => pages.size(),
            Backing::Registers(registers) => registers.length,
        }
    }

    /// Bytes of RAM that the object holds.
    pub(crate) const fn committed(&self) -> u64 {
        match &self.backing {
            Backing::Pages(pages) => pages.size(),
            Backing::Registers(_) => 0,
        }
    }

    /// One of the `KIND_*` values of [`abi::memory`].
    pub(crate) const fn kind(&self) -> u32 {
        match self.backing {
            Backing::Pages(_) => KIND_ANONYMOUS,
            Backing::Registers(_) => KIND_DEVICE,
        }
    }

    /// How the CPU caches the pages, in every mapping of them: one of the
    /// `CACHE_*` values of [`abi::memory`].
    pub(crate) const fn cache_mode(&self) -> u32 {
        match self.backing {
            Backing::Pages(_) => CACHE_NORMAL,
            Backing::Registers(_) => CACHE_UNCACHED,
        }
    }

    /// The pages of the object itself. `None` if it shows registers.
    pub(super) const fn pages(&self) -> Option<&Pages> {
        match &self.backing {
            Backing::Pages(pages) => Some(pages),
            Backing::Registers(_) => None,
        }
    }

    pub(crate) const fn registers(&self) -> Option<&Registers> {
        match &self.backing {
            Backing::Pages(_) => None,
            Backing::Registers(registers) => Some(registers),
        }
    }

    /// What `length` bytes from `offset` show, both whole pages. `None` if the
    /// range leaves the object.
    pub(super) fn source(&self, offset: u64, length: u64) -> Option<UserSource<'_>> {
        match &self.backing {
            Backing::Pages(pages) => pages.frames(offset, length).map(UserSource::Frames),
            Backing::Registers(registers) => {
                let end = offset.checked_add(length)?;
                (end <= registers.length).then_some(UserSource::Registers(registers.start + offset))
            }
        }
    }
}
