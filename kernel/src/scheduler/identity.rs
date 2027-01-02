//! Immutable identity published with a runnable user slot (S4, S5).

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ptr::NonNull;

use abi::version::Version;
use object_arena::ObjectId;

use crate::memory::RegisteredRoot;
use crate::objects::{HandleState, MemberIndex, address_space::SpaceState};
use crate::synchronization::Lock;

use super::{ThreadSlot, cpu};

/// The native caller's links and image metadata. Its live thread keeps the
/// process and space alive. The claim keeps the slot alive.
#[derive(Clone, Copy)]
pub(crate) struct CallerIdentity {
    pub(crate) process: ObjectId,
    pub(crate) thread: ObjectId,
    pub(crate) member_index: MemberIndex,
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
    _stays_here: PhantomData<*const ()>,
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

/// A CPU-local guard over the running thread's published caller anchors.
///
/// The live thread retains the process, which retains its space. Reaping drops
/// those references after the scheduler clears publication on the unclaimed
/// slot. Neither this guard nor [`Running`] can leave the CPU, and debug builds
/// panic if any guard stays live across a park, switch, slot change, or return
/// to user mode.
#[must_use = "the running claim borrow ends when this guard is dropped"]
pub(crate) struct RunningClaim {
    slot: Option<&'static ThreadSlot>,
    #[cfg(debug_assertions)]
    _held: ClaimBorrow,
    _stays_here: PhantomData<*const ()>,
}

#[cfg(debug_assertions)]
struct ClaimBorrow(());

#[cfg(debug_assertions)]
impl Drop for ClaimBorrow {
    fn drop(&mut self) {
        cpu::this().end_claim_borrow();
    }
}

impl RunningClaim {
    /// Captures the current CPU's running thread slot for one bounded round.
    #[inline(always)]
    pub(crate) fn current() -> Self {
        let slot = cpu::this().current_slot();
        #[cfg(debug_assertions)]
        let _held = {
            cpu::this().begin_claim_borrow();
            ClaimBorrow(())
        };
        Self {
            slot,
            #[cfg(debug_assertions)]
            _held,
            _stays_here: PhantomData,
        }
    }

    /// Borrows the running caller's identity and controls when its process
    /// matches `process`.
    #[inline(always)]
    pub(crate) fn matching(&self, process: ObjectId) -> Option<Running<'_>> {
        let slot = self.slot?;
        // SAFETY: this CPU holds the claim on `slot` while `self` lives and
        // cannot be preempted or give up its claim before `self` drops.
        let published = unsafe { &*slot.caller.0.get() };
        let (identity, anchors) = published
            .as_ref()
            .filter(|(identity, _)| identity.process == process)?;
        Some(Running {
            identity,
            // SAFETY: the current claim retains both published controls.
            process: unsafe { anchors.process.as_ref() },
            // SAFETY: the current claim retains both published controls.
            space: unsafe { anchors.space.as_ref() },
            _stays_here: PhantomData,
        })
    }
}
