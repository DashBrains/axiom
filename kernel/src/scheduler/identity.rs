//! Immutable identity published with a runnable user slot (S4, S5).

use core::cell::UnsafeCell;

use abi::version::Version;
use object_arena::ObjectId;

use crate::memory::RegisteredRoot;

use super::{USER_THREADS, cpu};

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

struct Published(UnsafeCell<Option<CallerIdentity>>);

// SAFETY: The scheduler lock serializes writes. A write needs an unclaimed
// slot. A reader outside that lock must have the CPU's claim on the slot.
unsafe impl Sync for Published {}

static CALLERS: [Published; USER_THREADS] =
    [const { Published(UnsafeCell::new(None)) }; USER_THREADS];

/// The identity in a user slot. `None` for a free slot, and for the slots of the
/// kernel and idle contexts.
///
/// # Safety
///
/// Hold the scheduler lock or the CPU's claim on this slot throughout the read.
#[inline]
pub(super) unsafe fn at(slot: usize) -> Option<CallerIdentity> {
    let entry = CALLERS.get(slot)?;
    // SAFETY: the caller excludes writes to this entry.
    unsafe { *entry.0.get() }
}

/// # Safety
///
/// Hold the scheduler lock. The slot is unclaimed and cannot run until
/// publication is finished.
pub(super) unsafe fn publish(slot: usize, identity: Option<CallerIdentity>) {
    let entry = CALLERS
        .get(slot)
        .unwrap_or_else(|| panic!("caller identity needs a user slot"));
    // SAFETY: the scheduler lock excludes other writers and the unclaimed
    // slot has no reader outside the lock.
    unsafe { *entry.0.get() = identity };
}

/// The identity of the running user thread, or none on a kernel or idle stack.
#[inline]
pub(crate) fn running() -> Option<CallerIdentity> {
    // SAFETY: this CPU owns its current slot. Kernel code cannot be preempted
    // or give up its claim between taking the slot number and copying it.
    unsafe { at(cpu::this().current()) }
}
