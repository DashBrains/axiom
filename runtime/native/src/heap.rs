//! The program's heap: what `alloc` types such as `Box`, `Vec`, and `String`
//! use. A program that needs them says `extern crate alloc`.
//!
//! The heap starts empty, grows by memory objects, and gives an object back
//! when nothing in it is in use. [`program_heap`] has the sizes and limits. A
//! program that never allocates makes none of the calls.
//!
//! An allocation fails if the kernel has no memory, no object, or no
//! addresses left, or if the program has too few free handle slots: two for the
//! first memory, one of which the heap keeps, and one while it grows later. Then
//! `Vec::try_reserve` and the like report it, and the program can go on. The
//! other allocating functions panic, which ends the program with
//! [`PANIC_STATUS`](crate::PANIC_STATUS).
//!
//! All threads of a program share the heap. A lock lets one in at a time, and the
//! others give up their turns meanwhile.

#![expect(
    clippy::too_many_arguments,
    reason = "`#[global_allocator]` generates `__rust_realloc`, whose four parameters the allocator ABI fixes"
)]

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};

use abi::memory::{MapRequest, Permissions};
use abi::{AxiomError, Rights};
use program_heap::{Memory, ProgramHeap};
use spin::RelaxStrategy;
use spin::mutex::Mutex;

use crate::memory::{self, AddressSpace, Afterward};
use crate::{close_quietly, raw, word, yield_now};

/// Memory objects that only their mapping keeps alive.
struct Objects {
    /// Opened for the first segment, and kept from then on, so that giving a
    /// segment back never needs a free handle slot.
    space: Option<AddressSpace>,
}

impl Objects {
    fn map_new(&mut self, length: usize) -> Result<NonNull<u8>, AxiomError> {
        if let Some(space) = &self.space {
            return map_object(space, length);
        }

        // Without a segment, the program gets its handle slot back.
        let space = AddressSpace::own()?;
        let start = map_object(&space, length)?;
        self.space = Some(space);
        Ok(start)
    }
}

/// Maps a new object of `length` bytes. This needs a free handle slot for the
/// time of the call.
fn map_object(space: &AddressSpace, length: usize) -> Result<NonNull<u8>, AxiomError> {
    let object = memory::create(word(length), Rights::READ.union(Rights::WRITE))?;
    let mapped = space.map(&MapRequest {
        object: raw(object),
        length: word(length),
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    });
    close_quietly(object);

    let start = usize::try_from(mapped?).map_err(|_| AxiomError::OutOfMemory)?;
    NonNull::new(ptr::with_exposed_provenance_mut(start)).ok_or(AxiomError::OutOfMemory)
}

// SAFETY: the kernel maps the pages of a new object, readable and writable,
// at addresses that nothing else in the program uses, and only `unmap` removes
// them. The pointer comes from the address that the kernel chose for all of
// them, and the compiler knows no other object there.
unsafe impl Memory for Objects {
    fn map(&mut self, length: usize) -> Option<NonNull<u8>> {
        self.map_new(length).ok()
    }

    unsafe fn unmap(&mut self, start: NonNull<u8>, length: usize) -> bool {
        let Some(space) = &self.space else {
            return false;
        };

        let start = word(start.as_ptr().expose_provenance());
        // SAFETY: the caller promises that the range is one mapping of `map`,
        // and that nothing uses it any more.
        unsafe { space.unmap(start, word(length), Afterward::Free) }.is_ok()
    }
}

/// How a thread waits for the lock: it gives up its turn. The thread with the
/// lock can be in a system call that takes many turns, and there is one CPU.
struct Yield;

impl RelaxStrategy for Yield {
    fn relax() {
        yield_now();
    }
}

struct GlobalHeap(Mutex<ProgramHeap<Objects>, Yield>);

#[global_allocator]
static HEAP: GlobalHeap = GlobalHeap(Mutex::new(ProgramHeap::new(Objects { space: None })));

// SAFETY: `ProgramHeap` hands out memory of its own segments that fits the
// layout and overlaps nothing in use, and the lock lets one thread in at a
// time.
unsafe impl GlobalAlloc for GlobalHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.0
            .lock()
            .allocate(layout)
            .map_or(ptr::null_mut(), NonNull::as_ptr)
    }

    unsafe fn dealloc(&self, start: *mut u8, layout: Layout) {
        if let Some(start) = NonNull::new(start) {
            // SAFETY: by the contract of `GlobalAlloc`, `start` came from
            // `alloc` with this `layout` and is not used any more.
            unsafe { self.0.lock().deallocate(start, layout) };
        }
    }
}
