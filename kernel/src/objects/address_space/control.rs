//! Stable backing shared by the arena entry and its user-memory rounds.

use alloc::alloc::{AllocError, Allocator, AllocatorClone, Global, Layout};
use alloc::sync::Arc;
use core::ptr::NonNull;
use core::sync::atomic::AtomicUsize;

use super::SpaceState;
use crate::memory::heap;
use crate::synchronization::Lock;

pub(crate) type Control = Arc<Lock<SpaceState>, ControlAllocator>;

#[repr(C)]
struct Backing {
    counts: [AtomicUsize; 2],
    value: Lock<SpaceState>,
}

pub(super) const BYTES: usize = size_of::<Backing>();

#[derive(Clone, Copy)]
pub(crate) struct ControlAllocator;

// SAFETY: every clone uses the global heap and checks the same Arc layout.
unsafe impl AllocatorClone for ControlAllocator {}

// SAFETY: allocation and deallocation use Global with identical layouts.
unsafe impl Allocator for ControlAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        assert_eq!(layout, Layout::new::<Backing>(), "space control charge");
        heap::provision(layout.size(), || Global.allocate(layout))
    }

    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: the caller gives back a block obtained from Global with this layout.
        unsafe { Global.deallocate(pointer, layout) };
    }
}
