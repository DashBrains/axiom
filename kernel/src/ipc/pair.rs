//! The shared backing of the two independently retired native ends.

use abi::{AxiomError, Rights};
use alloc::alloc::{AllocError, Allocator, AllocatorClone, Global};
use alloc::sync::Arc;
use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{EMPTY_WAITERS, Interest, NativeQueue, Waiters, calls::Entries, waiter_list};
use crate::memory::heap;
use crate::objects::ObjectArena;
use crate::objects::jobs::{Charge, Charged, IpcPayer, IpcRecord, JobId};
use crate::scheduler::WaitList;
use crate::synchronization::{Lock, LockGuard, LockName};

pub(super) type Control = Arc<Shared, PairAllocator>;

pub(super) struct Shared {
    value: Lock<Pair>,
    // The frozen table and OBJECTS own this mark across the three walks.
    withdrawing: AtomicBool,
    pub(super) payer: IpcPayer,
}

impl Shared {
    pub(super) fn lock(&self) -> LockGuard<'_, Pair> {
        #[cfg(feature = "test-smp-ipc")]
        {
            let mut pair = self.value.lock();
            pair.ticket += 1;
            pair
        }
        #[cfg(not(feature = "test-smp-ipc"))]
        self.value.lock()
    }

    pub(super) fn withdraw(&self, side: Side, (readers, writers): (u32, u32)) {
        let apply = |pair: &mut Pair| pair.end_mut(side).withdraw(readers, writers);
        if self.withdrawing.swap(true, Ordering::Relaxed) {
            // SAFETY: the first appearance in this walk kept this ticket.
            unsafe { self.value.with_kept(apply) };
        } else {
            // SAFETY: the frozen table retains this pair. Walk three releases it.
            unsafe { self.value.keep_locked(apply) };
        }
    }

    pub(super) fn finish_withdrawal(&self) {
        if self.withdrawing.swap(false, Ordering::Relaxed) {
            // SAFETY: walk one kept this ticket and made no lasting borrow.
            unsafe { self.value.release_kept() };
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn is_held_here(&self) -> bool {
        self.value.is_held_here()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    First,
    Second,
}

impl Side {
    pub(super) const fn other(self) -> Self {
        match self {
            Self::First => Self::Second,
            Self::Second => Self::First,
        }
    }
}

pub(crate) struct End {
    pub(crate) reader: bool,
    pub(crate) writers: u32,
    pub(crate) closed: bool,
    pub(crate) queue: NativeQueue,
    pub(crate) holds: u16,
    pub(crate) queued_in: u32,
    pub(crate) calls: Option<IpcRecord<Entries>>,
    waiters: Waiters,
    pub(crate) watched: bool,
}

impl End {
    pub(crate) fn waiters(&mut self, interest: Interest) -> &mut WaitList {
        waiter_list(&mut self.waiters, interest)
    }

    pub(crate) fn wake(&mut self, interest: Interest) {
        let waiters = self.waiters(interest);
        if !waiters.is_empty() {
            waiters.wake_all();
        }
    }

    #[cfg(feature = "thread-hooks")]
    pub(crate) fn waiting(&self) -> u32 {
        self.waiters.iter().map(WaitList::len).sum()
    }

    pub(super) fn wake_loss(&mut self, (reader, last_writer): (bool, bool)) {
        if reader || last_writer {
            self.wake(Interest::CallPeer);
        }
        if reader {
            self.wake(Interest::Room);
            self.wake(Interest::ReaderLoss);
        }
    }

    pub(super) fn wake_all(&mut self) {
        let [a, b, c, d] = &mut self.waiters;
        WaitList::wake_all_many(&mut [a, b, c, d]);
    }

    pub(crate) const fn is_open(&self) -> bool {
        self.reader && self.writers != 0
    }

    pub(crate) const fn queued_in(&self) -> u32 {
        self.queued_in
    }

    pub(crate) fn enter_queue(&mut self) {
        self.queued_in += 1;
    }

    pub(super) fn leave_queue(&mut self) {
        self.queued_in = self.queued_in.saturating_sub(1);
    }

    pub(crate) fn push(&mut self, message: super::NativeMessage) {
        self.add_holds(message.endpoints());
        self.queue.push_back(message);
        self.wake(Interest::Message);
    }

    pub(crate) fn add_holds(&mut self, count: u16) {
        self.holds = self
            .holds
            .checked_add(count)
            .unwrap_or_else(|| panic!("endpoint grants fit their counter"));
    }

    pub(crate) fn remove_holds(&mut self, count: u16) {
        self.holds = self.holds.saturating_sub(count);
    }

    pub(super) fn withdraw(&mut self, readers: u32, writers: u32) {
        self.writers -= writers;
        if readers != 0 {
            self.reader = false;
        }
    }
}

pub(super) struct Pair {
    #[cfg(feature = "test-smp-ipc")]
    pub(super) ticket: u64,
    first: End,
    second: End,
    charge: Option<Charge>,
}

impl Pair {
    /// Wakes every waiter on `side` and the peer's `Message` list in one deduplicated pass.
    pub(super) fn wake_closed(&mut self, side: Side) {
        let (closed, peer) = match side {
            Side::First => (&mut self.first, &mut self.second),
            Side::Second => (&mut self.second, &mut self.first),
        };
        let [a, b, c, d] = &mut closed.waiters;
        let peer_msg = waiter_list(&mut peer.waiters, Interest::Message);
        WaitList::wake_all_many(&mut [a, b, c, d, peer_msg]);
    }

    pub(super) fn allocate(
        arena: &mut ObjectArena,
        job: JobId,
        rights: [Rights; 2],
    ) -> Result<Control, AxiomError> {
        let [first, second] = rights.map(|rights| End {
            reader: rights.contains(Rights::READ),
            writers: u32::from(rights.contains(Rights::WRITE)),
            closed: false,
            queue: NativeQueue::empty(),
            holds: 0,
            queued_in: 0,
            calls: None,
            waiters: EMPTY_WAITERS,
            watched: false,
        });
        let payer = arena.ipc_payer(job);
        let stage = arena.stage_in((job, size_of::<Backing>()), || {
            Arc::try_new_in(
                Shared {
                    value: Lock::new(
                        LockName::Pair,
                        Self {
                            #[cfg(feature = "test-smp-ipc")]
                            ticket: 0,
                            first,
                            second,
                            charge: None,
                        },
                    ),
                    withdrawing: AtomicBool::new(false),
                    payer,
                },
                PairAllocator,
            )
            .map_err(|_| AxiomError::OutOfMemory)
        })?;
        let Charged { value, charge } = stage.commit(arena);
        value.lock().charge = Some(charge);
        Ok(value)
    }

    pub(super) fn end(&self, side: Side) -> &End {
        match side {
            Side::First => &self.first,
            Side::Second => &self.second,
        }
    }

    pub(super) fn end_mut(&mut self, side: Side) -> &mut End {
        match side {
            Side::First => &mut self.first,
            Side::Second => &mut self.second,
        }
    }

    pub(super) fn release(control: Control, arena: &mut ObjectArena) {
        let Some(shared) = Arc::into_inner(control) else {
            return;
        };
        let Self {
            first,
            second,
            charge,
            ..
        } = shared.value.into_inner();
        let Some(charge) = charge else {
            panic!("the pair lost its charge");
        };
        first.queue.discard(arena);
        second.queue.discard(arena);
        arena.give_back(charge);
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn fixed_bytes(&self) -> usize {
        size_of::<Backing>() + self.first.queue.backing_bytes() + self.second.queue.backing_bytes()
    }
}

// The pinned Arc layout. The allocator checks the complete layout.
#[repr(C)]
struct Backing {
    counts: [AtomicUsize; 2],
    value: Shared,
}

#[derive(Clone, Copy)]
pub(super) struct PairAllocator;

// SAFETY: every clone uses the same heap and layout check.
unsafe impl AllocatorClone for PairAllocator {}

// SAFETY: allocation and deallocation both use Global and the same layout.
unsafe impl Allocator for PairAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        assert_eq!(layout, Layout::new::<Backing>(), "pair control charge");
        heap::provision(layout.size(), || Global.allocate(layout))
    }

    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: the pointer was obtained from Global with this layout.
        unsafe { Global.deallocate(pointer, layout) };
    }
}
