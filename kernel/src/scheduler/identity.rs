//! Immutable identity published with a runnable user slot (S4, S5).

use core::cell::UnsafeCell;

use abi::version::Version;
use object_arena::ObjectId;

use crate::memory::RegisteredRoot;

use super::cpu;

/// The native caller's links and image metadata. Its live thread keeps the
/// process and space alive. The claim keeps the slot alive.
#[derive(Clone, Copy)]
pub(crate) struct CallerIdentity {
    pub(crate) process: ObjectId,
    pub(crate) thread: ObjectId,
    pub(crate) space: ObjectId,
    pub(crate) root: RegisteredRoot,
    pub(crate) label: u64,
    pub(crate) version: Version,
}

/// Per-slot published caller identity stored inside each nonmoving [`super::ThreadSlot`].
pub(super) struct Published(UnsafeCell<Option<CallerIdentity>>);

// SAFETY: The scheduler lock serializes writes. A write needs an unclaimed
// slot. A reader outside that lock must have the CPU's claim on the slot.
unsafe impl Sync for Published {}

impl Published {
    pub(super) const fn new() -> Self {
        Self(UnsafeCell::new(None))
    }

    /// # Safety
    ///
    /// Hold the scheduler lock or the CPU's claim on this slot throughout the read.
    #[inline]
    pub(super) unsafe fn get(&self) -> Option<CallerIdentity> {
        // SAFETY: the caller excludes writes to this entry.
        unsafe { *self.0.get() }
    }

    /// # Safety
    ///
    /// Hold the scheduler lock. The slot is unclaimed and cannot run until
    /// publication is finished.
    pub(super) unsafe fn set(&self, identity: Option<CallerIdentity>) {
        // SAFETY: the scheduler lock excludes other writers and the unclaimed
        // slot has no reader outside the lock.
        unsafe { *self.0.get() = identity };
    }
}

/// The identity of the running user thread, or none on a kernel or idle stack.
#[inline(always)]
pub(crate) fn running() -> Option<CallerIdentity> {
    let slot = cpu::this().current_slot()?;
    // SAFETY: this CPU owns its current place and slot. Kernel code cannot be preempted
    // or give up its claim between taking the slot pointer and copying its identity.
    unsafe { slot.caller.get() }
}
