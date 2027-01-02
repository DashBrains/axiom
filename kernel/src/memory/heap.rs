//! Kernel heap over an explicitly provisioned, contiguous virtual range.
//!
//! Before `init`, the heap is empty and every allocation fails. A failed
//! allocation returns null; fallible APIs such as `Vec::try_reserve` report
//! an error, and infallible ones end in the alloc error handler, which
//! panics (the documented fatal path).
#![expect(
    clippy::too_many_arguments,
    reason = "`#[global_allocator]` generates `__rust_realloc`, whose four parameters the allocator ABI fixes"
)]

use alloc::{alloc::alloc, boxed::Box, vec::Vec};
use core::alloc::{GlobalAlloc, Layout};
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};

use linked_list_allocator::{Heap, hole::HoleList};

use super::frame::{FRAME_BYTES, FRAME_RESERVE, FRAME_SIZE, Frame, FrameAllocator};
use super::{MemoryError, to_usize};
use crate::arch::paging::{KERNEL_MANAGED_START, KernelPage, KernelPageTable, LEAF_TABLE_BYTES};
use crate::synchronization::{Lock, LockName};
use abi::AxiomError;

/// Virtual base of the heap: the start of the kernel-managed region
/// which the boot adapter reserves for kernel mappings. A
/// collision would still fail with `AlreadyMapped` instead of replacing.
pub(crate) const HEAP_START: u64 = KERNEL_MANAGED_START;
/// Initial backing, including the RAM filesystem's 2 MiB allowance.
pub(crate) const BOOT_HEAP_BYTES: usize = 4 * 1024 * 1024;
pub(super) const EXTENT_PAGES: usize = 64;
pub(crate) const EXTENT_BYTES: usize = EXTENT_PAGES * FRAME_BYTES;
const MAX_HEAP_BYTES: usize = 32 * 1024 * 1024;

/// A fallible allocation with a priced footprint and no effects on refusal.
pub(crate) type Provision<'a> = dyn FnMut(usize, &mut dyn FnMut() -> bool) -> bool + 'a;

/// The root's physical heap backing. Logical object charges price allocations
/// inside this range; they do not add another physical frame charge.
pub(super) struct Backing {
    bytes: usize,
    limit: usize,
    staged: [Option<Frame>; EXTENT_PAGES],
    #[cfg(feature = "qemu-test")]
    pub(super) refuse_growth: bool,
}

struct KernelHeap(Lock<Heap>);

#[global_allocator]
static ALLOCATOR: KernelHeap = KernelHeap(Lock::new(LockName::Heap, Heap::empty()));

// SAFETY: the heap manages only its own mapped prefix, which is never
// unmapped; the lock serializes access,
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
) -> Result<Backing, MemoryError> {
    let limit = (to_usize(frames.usable_frames() / 8) / EXTENT_PAGES * EXTENT_BYTES)
        .clamp(BOOT_HEAP_BYTES, MAX_HEAP_BYTES);
    for offset in (BOOT_HEAP_BYTES..limit).step_by(LEAF_TABLE_BYTES) {
        page_table.prepare_kernel_data(HEAP_START + offset as u64, frames)?;
    }
    page_table.prepare_kernel_data(super::dma::DMA_BASE, frames)?;

    for page in 0..BOOT_HEAP_BYTES as u64 / FRAME_SIZE {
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
            BOOT_HEAP_BYTES,
        );
    }

    Ok(Backing {
        bytes: BOOT_HEAP_BYTES,
        limit,
        staged: [const { None }; EXTENT_PAGES],
        #[cfg(feature = "qemu-test")]
        refuse_growth: false,
    })
}

impl Backing {
    /// Stages one extent. Until all frames are available, the allocator and
    /// the page tables cannot see any of them.
    pub(super) fn grow(
        &mut self,
        page_table: &mut KernelPageTable,
        frames: &mut FrameAllocator,
    ) -> Result<(), MemoryError> {
        #[cfg(feature = "qemu-test")]
        if self.refuse_growth {
            return Err(MemoryError::OutOfHeap);
        }
        if self.bytes == self.limit {
            return Err(MemoryError::OutOfHeap);
        }

        for slot in &mut self.staged {
            if frames.available() <= FRAME_RESERVE {
                for frame in self.staged.iter_mut().filter_map(Option::take) {
                    assert_eq!(frames.free(frame), Ok(()));
                }
                return Err(MemoryError::OutOfFrames);
            }
            *slot = Some(frames.allocate().unwrap_or_else(|| {
                panic!("unpromised frames above the reserve must be available")
            }));
        }

        page_table.install_kernel_data(
            HEAP_START + self.bytes as u64,
            self.staged.iter_mut().filter_map(Option::take),
        );
        self.bytes += EXTENT_BYTES;
        // SAFETY: the new writable pages directly follow the heap's prefix,
        // have identical ownership and lifetime, and are all mapped above.
        unsafe { ALLOCATOR.0.lock().extend(EXTENT_BYTES) };
        Ok(())
    }

    #[cfg(feature = "test-limits")]
    pub(super) const fn limit(&self) -> usize {
        self.limit
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn recount(&self, page_table: &KernelPageTable) -> usize {
        let pages = page_table.count_kernel_pages(HEAP_START, self.limit);
        assert_eq!(
            pages * FRAME_BYTES,
            self.bytes,
            "the root heap backing charge differs from its mappings"
        );
        assert_eq!(
            self.bytes,
            usage().0,
            "the heap extent differs from its mappings"
        );
        pages
    }
}

/// Acquires backing at the requesting allocation site. The closure may be
/// retried and must leave its input unchanged on allocation failure.
#[inline]
pub(crate) fn provision<T, E>(
    bytes: usize,
    mut allocate: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    match allocate() {
        Ok(value) => Ok(value),
        Err(error) => provision_slow(bytes, allocate, error),
    }
}

#[cold]
fn provision_slow<T, E>(
    bytes: usize,
    mut allocate: impl FnMut() -> Result<T, E>,
    error: E,
) -> Result<T, E> {
    let mut retry = Retry::new(bytes);
    // Growth may have finished just before the first capacity snapshot.
    if let Ok(value) = allocate() {
        return Ok(value);
    }
    let mut error = error;
    while super::retry_heap(&mut retry) {
        match allocate() {
            Ok(value) => return Ok(value),
            Err(next) => error = next,
        }
    }
    Err(error)
}

pub(crate) fn provision_room(bytes: usize, allocate: &mut dyn FnMut() -> bool) -> bool {
    provision(bytes, || allocate().then_some(()).ok_or(())).is_ok()
}

/// At most the request's own extents, plus one retry per possible peer.
pub(super) struct Retry {
    bytes: usize,
    observed: usize,
    remaining: usize,
}

impl Retry {
    pub(super) fn new(bytes: usize) -> Self {
        let bytes = byte_allocation_size(bytes).unwrap_or(usize::MAX);
        let observed = usage().0;
        let remaining = bytes.div_ceil(EXTENT_BYTES) + cpu_state::MAX_CPUS - 1;
        Self {
            bytes,
            observed,
            remaining,
        }
    }

    pub(super) fn advance(
        &mut self,
        backing: &mut Backing,
        page_table: &mut KernelPageTable,
        frames: &mut FrameAllocator,
    ) -> bool {
        let Some(remaining) = self.remaining.checked_sub(1) else {
            return false;
        };
        if self.bytes > backing.limit.saturating_sub(usage().1) {
            return false;
        }
        self.remaining = remaining;
        if self.observed != backing.bytes {
            self.observed = backing.bytes;
            return true;
        }
        if backing.grow(page_table, frames).is_err() {
            return false;
        }
        self.observed = backing.bytes;
        true
    }
}

/// Heap capacity and bytes in use.
pub(super) fn usage() -> (usize, usize) {
    let heap = ALLOCATOR.0.lock();
    (heap.size(), heap.used())
}

/// Reserves a value's heap allocation before constructing the value on the stack.
pub(crate) fn allocate_uninit<T>() -> Result<Box<MaybeUninit<T>>, AxiomError> {
    Growth::Allowed.allocate_uninit()
}

#[derive(Clone, Copy)]
pub(crate) enum Growth {
    Allowed,
    MappedOnly,
}

impl Growth {
    pub(crate) fn allocate_uninit<T>(self) -> Result<Box<MaybeUninit<T>>, AxiomError> {
        let layout = Layout::new::<MaybeUninit<T>>();
        if layout.size() == 0 {
            return Ok(Box::new_uninit());
        }

        let ptr = self.allocate_layout(layout)?;

        // SAFETY: the global allocator returned this uniquely owned allocation
        // with the layout required by the box. MaybeUninit permits its contents.
        Ok(unsafe { Box::from_raw(ptr.cast().as_ptr()) })
    }

    pub(crate) fn allocate_layout(self, layout: Layout) -> Result<NonNull<u8>, AxiomError> {
        assert_ne!(layout.size(), 0, "the allocation layout must be nonempty");
        let allocate = || {
            // SAFETY: the layout has nonzero size.
            NonNull::new(unsafe { alloc(layout) }).ok_or(AxiomError::OutOfMemory)
        };
        match self {
            Self::Allowed => provision(layout.size(), allocate),
            Self::MappedOnly => allocate(),
        }
    }

    pub(crate) fn allocate_buffer(self, capacity: usize) -> Result<Vec<u8>, AxiomError> {
        match self {
            Self::Allowed => allocate_bytes(capacity),
            Self::MappedOnly => try_allocate_bytes(capacity),
        }
    }
}

/// Reserves an empty byte buffer with exactly the capacity its owner priced.
#[inline]
pub(crate) fn allocate_bytes(capacity: usize) -> Result<Vec<u8>, AxiomError> {
    provision(capacity, || try_allocate_bytes(capacity))
}

/// Reserves a buffer using the currently mapped heap extent.
pub(crate) fn try_allocate_bytes(capacity: usize) -> Result<Vec<u8>, AxiomError> {
    if capacity == 0 {
        return Ok(Vec::new());
    }
    let layout = Layout::array::<u8>(capacity).map_err(|_| AxiomError::OutOfMemory)?;
    // SAFETY: the byte layout has nonzero size.
    let ptr = NonNull::new(unsafe { alloc(layout) }).ok_or(AxiomError::OutOfMemory)?;

    // SAFETY: the pointer is unique, its layout is Vec<u8>'s layout for this
    // capacity, and an empty vector does not require initialized bytes.
    Ok(unsafe { Vec::from_raw_parts(ptr.as_ptr(), 0, capacity) })
}

/// The bytes charged by the heap for a nonempty byte allocation.
pub(crate) fn byte_allocation_size(length: usize) -> Option<usize> {
    let layout = Layout::array::<u8>(length).ok()?;
    Some(HoleList::align_layout(layout).ok()?.size())
}
