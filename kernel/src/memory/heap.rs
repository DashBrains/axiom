//! Kernel heap: a fixed, pre-mapped region managed by `linked_list_allocator`.
//!
//! Before `init`, the heap is empty and every allocation fails. A failed
//! allocation returns null; fallible APIs such as `Vec::try_reserve` report
//! an error, and infallible ones end in the alloc error handler, which
//! panics (the documented fatal path).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};

use linked_list_allocator::Heap;
use spin::Mutex;

use super::MemoryError;
use super::frame::{FRAME_SIZE, FrameAllocator};
use crate::arch::paging::KernelPageTable;

/// Virtual base of the heap: the start of the kernel-managed region
/// (level-4 entry 510), which the bootloader is configured never to use. A
/// collision would still fail with `AlreadyMapped` instead of replacing.
pub const HEAP_START: u64 = super::KERNEL_MANAGED_START;
/// 4 MiB, mapped once at boot. Sized for the RAM file system's 2 MiB data
/// budget (`filesystem::LIMITS`) plus everything else, such as a program's
/// image while it loads; the file system enforces its own limits well below
/// it (ADR 0013; 2 MiB before M25, ADR 0029).
pub const HEAP_SIZE: usize = 4 * 1024 * 1024;

struct KernelHeap(Mutex<Heap>);

#[global_allocator]
static ALLOCATOR: KernelHeap = KernelHeap(Mutex::new(Heap::empty()));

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
        page_table.map_data_page(HEAP_START + page * FRAME_SIZE, frame, frames)?;
    }
    // SAFETY: the range was just mapped writable to frames owned by nothing
    // else, and it stays mapped for the kernel's lifetime; `memory::init`
    // calls this only once, so the heap is still empty.
    unsafe {
        ALLOCATOR.0.lock().init(
            ptr::with_exposed_provenance_mut(HEAP_START as usize),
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
