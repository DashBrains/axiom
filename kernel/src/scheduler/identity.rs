//! Immutable identity published with a runnable user slot (S4, S5).

use core::cell::UnsafeCell;
use core::ptr::NonNull;

use abi::version::Version;
use object_arena::ObjectId;

use crate::memory::RegisteredRoot;
use crate::objects::{HandleState, address_space::SpaceState};
use crate::synchronization::Lock;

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

#[derive(Clone, Copy)]
pub(crate) struct Anchors {
    process: NonNull<Lock<HandleState>>,
    space: NonNull<Lock<SpaceState>>,
}

impl Anchors {
    /// # Safety
    ///
    /// Both controls must remain live through the published thread's last claim.
    pub(crate) unsafe fn new(process: &Lock<HandleState>, space: &Lock<SpaceState>) -> Self {
        Self {
            process: NonNull::from(process),
            space: NonNull::from(space),
        }
    }
}

pub(crate) struct Running<'a> {
    pub(crate) identity: &'a CallerIdentity,
    pub(crate) process: &'a Lock<HandleState>,
    pub(crate) space: &'a Lock<SpaceState>,
}

/// Per-slot published caller identity stored inside each nonmoving [`super::ThreadSlot`].
pub(super) struct Published(UnsafeCell<Option<(CallerIdentity, Anchors)>>);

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
        unsafe { (*self.0.get()).as_ref().map(|(identity, _)| *identity) }
    }

    /// # Safety
    ///
    /// Hold the scheduler lock. The slot is unclaimed and cannot run until
    /// publication is finished.
    pub(super) unsafe fn set(&self, identity: Option<(CallerIdentity, Anchors)>) {
        // SAFETY: the scheduler lock excludes writers and the slot has no claim.
        let published = unsafe { &mut *self.0.get() };
        debug_assert!(
            identity.is_none() || published.is_none(),
            "slot kept its caller anchors"
        );
        *published = identity;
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

/// Runs one kernel round while this CPU keeps its running claim.
///
/// The live thread retains the process, which retains its space. Reaping drops
/// those references after the scheduler clears publication on the unclaimed
/// slot. The callback cannot return either borrow or park with one.
#[inline]
pub(crate) fn with_running<R>(
    process: ObjectId,
    round: impl FnOnce(Option<Running<'_>>) -> R,
) -> R {
    let Some(slot) = cpu::this().current_slot() else {
        return round(None);
    };
    // SAFETY: this CPU holds the claim and cannot be preempted during the round.
    let published = unsafe { &*slot.caller.0.get() };
    let running = published
        .as_ref()
        .filter(|(identity, _)| identity.process == process)
        .map(|(identity, anchors)| Running {
            identity,
            // SAFETY: the current claim retains both published controls.
            process: unsafe { anchors.process.as_ref() },
            // SAFETY: the current claim retains both published controls.
            space: unsafe { anchors.space.as_ref() },
        });
    round(running)
}
