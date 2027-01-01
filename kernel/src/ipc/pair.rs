//! The shared backing of the two independently retired native ends.

use abi::{AxiomError, Rights};
use alloc::alloc::{AllocError, Allocator, AllocatorClone, Global};
use alloc::sync::Arc;
use core::alloc::Layout;
use core::ptr::NonNull;
use core::sync::atomic::AtomicUsize;

use super::NativeQueue;
use crate::memory::heap;
use crate::objects::ObjectArena;
use crate::objects::jobs::{Charge, Charged};
use crate::synchronization::{Lock, LockName};

pub(super) type Control = Arc<Lock<Pair>, PairAllocator>;

#[derive(Clone, Copy)]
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

pub(super) struct End {
    pub(super) reader: bool,
    pub(super) writers: u32,
    pub(super) closed: bool,
    pub(super) queue: NativeQueue,
    pub(super) carries: u32,
}

pub(super) struct Pair {
    first: End,
    second: End,
    charge: Option<Charge>,
}

impl Pair {
    pub(super) fn allocate(
        arena: &mut ObjectArena,
        rights: [Rights; 2],
    ) -> Result<Control, AxiomError> {
        let [first, second] = rights.map(|rights| End {
            reader: rights.contains(Rights::READ),
            writers: u32::from(rights.contains(Rights::WRITE)),
            closed: false,
            queue: NativeQueue::empty(),
            carries: 0,
        });
        let stage = arena.stage(size_of::<Backing>(), || {
            Arc::try_new_in(
                Lock::new(
                    LockName::Pair,
                    Self {
                        first,
                        second,
                        charge: None,
                    },
                ),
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
        if Arc::strong_count(&control) != 1 {
            return;
        }
        let (charge, first, second) = {
            let mut pair = control.lock();
            let Some(charge) = pair.charge.take() else {
                panic!("the pair lost its charge");
            };
            let first = core::mem::replace(&mut pair.first.queue, NativeQueue::empty());
            let second = core::mem::replace(&mut pair.second.queue, NativeQueue::empty());
            (charge, first, second)
        };
        drop(control);
        first.discard(arena);
        second.discard(arena);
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
    value: Lock<Pair>,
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
