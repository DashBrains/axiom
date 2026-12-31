//! Kernel heap: a fixed, pre-mapped region managed by `linked_list_allocator`.
//!
//! Before `init`, the heap is empty and every allocation fails. A failed
//! allocation returns null; fallible APIs such as `Vec::try_reserve` report
//! an error, and infallible ones end in the alloc error handler, which
//! panics (the documented fatal path).
#![expect(
    clippy::too_many_arguments,
    reason = "`#[global_allocator]` generates `__rust_realloc`, whose four parameters the allocator ABI fixes"
)]

use alloc::{alloc::alloc, boxed::Box};
use core::alloc::{GlobalAlloc, Layout};
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};

use linked_list_allocator::{Heap, hole::HoleList};

use super::frame::{FRAME_SIZE, FrameAllocator};
use super::{MemoryError, to_usize};
use crate::arch::paging::{KERNEL_MANAGED_START, KernelPage, KernelPageTable};
use crate::synchronization::{Lock, LockName};
use abi::AxiomError;

/// Virtual base of the heap: the start of the kernel-managed region
/// which the boot adapter reserves for kernel mappings. A
/// collision would still fail with `AlreadyMapped` instead of replacing.
pub(crate) const HEAP_START: u64 = KERNEL_MANAGED_START;
/// 4 MiB, mapped once at boot. Sized for the RAM file system's data budget
/// (`filesystem::LIMITS`, 2 MiB) plus everything else, such as a program's
/// image while it loads; the file system enforces its own limits well below
/// it.
pub(crate) const HEAP_SIZE: usize = 4 * 1024 * 1024;

struct KernelHeap(Lock<Heap>);

#[global_allocator]
static ALLOCATOR: KernelHeap = KernelHeap(Lock::new(LockName::Heap, Heap::empty()));

// SAFETY: the heap manages only [HEAP_START, HEAP_START + HEAP_SIZE), which is
// mapped for the heap alone and never unmapped; the lock serializes access,
// and `allocate_first_fit` honors each layout's size and alignment.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.0
            .lock()
            .allocate_first_fit(layout)
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Some(ptr) = NonNull::new(ptr) {
            // SAFETY: the GlobalAlloc contract guarantees that `ptr` came
            // from `alloc` on this allocator with this `layout`.
            unsafe { self.0.lock().deallocate(ptr, layout) };
        }
    }
}

/// Maps the heap range to fresh frames and hands it to the allocator.
pub(super) fn init(
    page_table: &mut KernelPageTable,
    frames: &mut FrameAllocator,
) -> Result<(), MemoryError> {
    for page in 0..HEAP_SIZE as u64 / FRAME_SIZE {
        let frame = frames.allocate().ok_or(MemoryError::OutOfFrames)?;
        let virt = HEAP_START + page * FRAME_SIZE;
        page_table.map_data_page(KernelPage { virt, frame }, frames)?;
    }

    // SAFETY: the range was just mapped writable to frames owned by nothing
    // else, and it stays mapped for the kernel's lifetime; `memory::init`
    // calls this only once, so the heap is still empty.
    unsafe {
        ALLOCATOR.0.lock().init(
            ptr::with_exposed_provenance_mut(to_usize(HEAP_START)),
            HEAP_SIZE,
        );
    }

    Ok(())
}

/// Heap capacity and bytes in use.
pub(super) fn usage() -> (usize, usize) {
    let heap = ALLOCATOR.0.lock();
    (heap.size(), heap.used())
}

/// Reserves a value's heap allocation before constructing the value on the stack.
pub(crate) fn allocate_uninit<T>() -> Result<Box<MaybeUninit<T>>, AxiomError> {
    let layout = Layout::new::<MaybeUninit<T>>();
    if layout.size() == 0 {
        return Ok(Box::new_uninit());
    }

    // SAFETY: the layout has nonzero size.
    let ptr = unsafe { alloc(layout) };
    let ptr = NonNull::new(ptr.cast::<MaybeUninit<T>>()).ok_or(AxiomError::OutOfMemory)?;

    // SAFETY: the global allocator returned this uniquely owned allocation
    // with the layout required by the box. MaybeUninit permits its contents.
    Ok(unsafe { Box::from_raw(ptr.as_ptr()) })
}

/// The bytes charged by the heap for a nonempty byte allocation.
pub(crate) fn byte_allocation_size(length: usize) -> Option<usize> {
    let layout = Layout::array::<u8>(length).ok()?;
    Some(HoleList::align_layout(layout).ok()?.size())
}
