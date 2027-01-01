//! Immutable identity published with a runnable user slot (S4, S5).

use core::cell::UnsafeCell;

use abi::version::{self, Version};
use object_arena::ObjectId;

use super::{USER_THREADS, cpu};

/// The native caller's links and image metadata. Its live thread keeps the
/// process and space alive. The claim keeps the slot alive.
#[derive(Clone, Copy)]
pub(crate) struct CallerIdentity {
    pub(crate) process: ObjectId,
    pub(crate) thread: ObjectId,
    pub(crate) space: ObjectId,
    pub(crate) root: u64,
    pub(crate) label: u64,
    pub(crate) version: Version,
}

const EMPTY: CallerIdentity = CallerIdentity {
    process: ObjectId::from_raw(0),
    thread: ObjectId::from_raw(0),
    space: ObjectId::from_raw(0),
    root: 0,
    label: 0,
    version: version::LEGACY,
};

struct Published(UnsafeCell<CallerIdentity>);

// SAFETY: The scheduler lock serializes writes. A write needs an unclaimed
// slot. A reader outside that lock must have the CPU's claim on the slot.
unsafe impl Sync for Published {}

static CALLERS: [Published; USER_THREADS] =
    [const { Published(UnsafeCell::new(EMPTY)) }; USER_THREADS];

/// # Safety
///
/// Hold the scheduler lock or the CPU's claim on this slot throughout the read.
#[inline]
pub(super) unsafe fn at(slot: usize) -> Option<CallerIdentity> {
    let entry = CALLERS.get(slot)?;
    // SAFETY: the caller excludes writes to this entry.
    Some(unsafe { *entry.0.get() })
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
    unsafe { *entry.0.get() = identity.unwrap_or(EMPTY) };
}

/// The identity of the running user thread, or none on a kernel or idle stack.
#[inline]
pub(crate) fn running() -> Option<CallerIdentity> {
    // SAFETY: this CPU owns its current slot. Kernel code cannot be preempted
    // or give up its claim between taking the slot number and copying it.
    unsafe { at(cpu::this().current()) }
}
