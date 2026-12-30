//! Threads that run a closure (ADR 0059).
//!
//! [`spawn`] starts one, and [`JoinHandle::join`] waits for it and returns the
//! value of the closure. All threads share the memory, the handles, and the
//! [heap](crate::heap) of the program. Each has its own thread-local variables,
//! which start with their initial values, and its own registers, also those that
//! hold the rounding mode.
//!
//! - **End of the program:** it ends when `run` returns, when any thread panics
//!   or calls [`exit`](crate::exit), or at a fault. The other threads end with
//!   it, wherever they are, and nothing of theirs is dropped. So a program that
//!   needs the work of its threads joins them first.
//! - **Memory:** each thread takes one range of the address space: a guard page
//!   without memory, a stack of [`STACK_BYTES`], and its variables. A thread that
//!   needs more stack faults at the guard page. [`JoinHandle::join`] gives the
//!   range back.
//! - **Without a join:** dropping a [`JoinHandle`] leaves the thread running and
//!   closes its kernel handle. Its stack and its variables stay mapped until the
//!   program ends, also after the thread has ended. So a program that starts
//!   threads again and again has to join them.
//! - **Limits:** 16 threads in a program, with the first one. A [`JoinHandle`]
//!   takes one of the program's 16 handles, and each range one of the memory
//!   objects that all programs share. The runtime keeps one more handle, for the
//!   address space, which the heap uses too.
//!
//! There are no destructors for thread-local variables.
//!
//! **Never hold a reference to a `#[thread_local]` variable across an `await`.**
//! The pinned compiler accepts it, but the future can then leave the thread and
//! use the variable after [`JoinHandle::join`] has freed it. Read or copy the
//! value instead.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::arch::naked_asm;
use core::fmt;

use abi::arch::x86_64::ThreadStart;
use abi::channel::FOREVER;
use abi::memory::{MapRequest, Permissions};
use abi::{AxiomError, Rights, process, user};
use spin::Mutex;
use thread_block::x86_64;

use crate::memory::{self, Afterward};
use crate::{
    OwnedHandle, best_effort, raw, thread_create, thread_exit, thread_local, thread_start,
    thread_wait, word,
};

/// Bytes of the stack of each thread. The first thread has as many.
pub const STACK_BYTES: u64 = process::STACK_PAGES * user::PAGE_SIZE;

/// Bytes below the stack that stay without memory.
const GUARD_BYTES: u64 = user::PAGE_SIZE;

/// What a new thread runs: the closure of [`spawn`], which also stores its
/// value.
type Work = Box<dyn FnOnce() + Send>;

/// Starts a thread that runs `work`.
///
/// # Errors
///
/// `OutOfMemory` if the program or the system has all the threads it can have,
/// or if there is no free handle slot, no memory, or no free range of addresses.
/// Then `work` is dropped, and nothing of the thread is left.
///
/// # Panics
///
/// If the heap has no memory for the closure and its value, as for every `Box`.
pub fn spawn<F, T>(work: F) -> Result<JoinHandle<T>, AxiomError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    // First what fails most easily. If the last handle to a thread that never
    // started closes, the thread is gone.
    let thread = thread_create()?;
    let range = Range::map()?;

    let value = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&value);
    let work: Work = Box::new(move || {
        let value = work();
        *slot.lock() = Some(value);
    });
    if let Err(error) = start(&thread, (&range, work)) {
        // SAFETY: the thread has not started, so nothing has ever used the
        // range.
        unsafe { range.unmap() };
        return Err(error);
    }

    Ok(JoinHandle {
        thread,
        range,
        value,
    })
}

/// A thread that [`spawn`] started. Dropping it leaves the thread running, and
/// its stack and its variables mapped until the program ends.
pub struct JoinHandle<T> {
    thread: OwnedHandle,
    range: Range,
    /// `None` until the closure has returned.
    value: Arc<Mutex<Option<T>>>,
}

impl<T> JoinHandle<T> {
    /// Waits until the thread has ended, and returns the value of its closure.
    /// The memory of the thread is then free.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` in the thread itself, which would wait forever, and
    /// `NotFound` if the thread left with [`thread_exit`] and so has no value.
    /// After an error, the memory of the thread stays, as if this handle had been
    /// dropped.
    pub fn join(self) -> Result<T, AxiomError> {
        let Self {
            thread,
            range,
            value,
        } = self;
        thread_wait(&thread, FOREVER)?;
        drop(thread);

        // A closure that did not return can have left values on the stack that
        // others rely on, such as pinned ones.
        let value = value.lock().take().ok_or(AxiomError::NotFound)?;
        // SAFETY: `thread_wait` has returned, so the thread has stopped and never
        // runs again. Its closure had returned before, so everything on the stack
        // was dropped. The value is `'static`, so it borrows nothing from there.
        // The compiler also refuses a reference to a thread-local variable in it,
        // except for one that an `async` block holds across an `await`. The module
        // documentation forbids that one.
        unsafe { range.unmap() };
        Ok(value)
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle").finish_non_exhaustive()
    }
}

/// Starts the created `thread` on `range` with `work`. If it does not start,
/// `work` is dropped here.
fn start(thread: &OwnedHandle, (range, work): (&Range, Work)) -> Result<(), AxiomError> {
    // A pointer of one word, for a register.
    let work = Box::into_raw(Box::new(work));
    let start = ThreadStart {
        entry: word((thread_entry as extern "C" fn() -> !) as usize),
        stack: range.stack_top,
        thread_pointer: range.pointer,
        args: [word(work.expose_provenance()), 0],
        ..ThreadStart::default()
    };

    // SAFETY: `thread_entry` never returns. The range is mapped, belongs to this
    // thread alone, and stays until the thread has stopped: only `spawn`, if the
    // start fails, and `join`, after its wait, unmap it. Its block fits the
    // variables of this program.
    let started = unsafe { thread_start(thread, &start) };
    if started.is_err() {
        // SAFETY: the pointer comes from `into_raw` above, and no thread has got
        // it.
        drop(unsafe { Box::from_raw(work) });
    }
    started
}

/// Where a thread begins, with the aligned end of its stack in `rsp` and its
/// work in `rdi`. The `call` gives `run` the stack that its ABI wants.
#[unsafe(naked)]
extern "C" fn thread_entry() -> ! {
    naked_asm!("and rsp, -16", "call {}", "ud2", sym run)
}

/// Runs the work and ends the thread. Everything that the thread owned is
/// dropped before that, because nothing after it can do so.
extern "C" fn run(work: usize) -> ! {
    let work: *mut Work = core::ptr::with_exposed_provenance_mut(work);
    // SAFETY: `start` made this pointer with `into_raw`, and gave it to this
    // thread alone.
    let work = *unsafe { Box::from_raw(work) };
    work();
    thread_exit(0)
}

/// The memory of one thread: a guard page, the stack, and the block with its
/// variables. Dropping this leaves the memory mapped.
struct Range {
    start: u64,
    length: u64,
    stack_top: u64,
    pointer: u64,
}

impl Range {
    /// Maps the memory and makes the block.
    fn map() -> Result<Self, AxiomError> {
        let segment = thread_local::segment();
        let area = x86_64::area_size(&segment).ok_or(AxiomError::OutOfMemory)?;
        let length = area
            .checked_add(STACK_BYTES)
            .and_then(|bytes| bytes.checked_next_multiple_of(user::PAGE_SIZE))
            .and_then(|mapped| mapped.checked_add(GUARD_BYTES))
            .ok_or(AxiomError::OutOfMemory)?;

        let start = map_above_guard(length)?;
        // The end is that of a page, and so a multiple of the pointer's
        // alignment. Below the area, the stack has at least its size.
        let end = start + length;
        let range = Self {
            start,
            length,
            stack_top: (end - area) & !15,
            pointer: end - x86_64::control_size(&segment),
        };

        // SAFETY: the pages are new, so they are 0 and nothing else uses them.
        // The area has room for the block and all that is at the pointer.
        if let Err(error) = unsafe { thread_local::make_block(range.pointer) } {
            // SAFETY: nothing uses the range.
            unsafe { range.unmap() };
            return Err(error);
        }
        Ok(range)
    }

    /// Gives the memory and the addresses back.
    ///
    /// # Safety
    ///
    /// No thread runs on this range any more or will, and nothing refers to
    /// anything in it.
    unsafe fn unmap(self) {
        let unmapped = memory::with_own_space(|space| {
            // SAFETY: the caller promises that nothing uses the range, which is
            // one that `map_above_guard` made.
            unsafe { space.unmap(self.start, self.length, Afterward::Free) }
        });

        // The range is whole and the runtime has kept its handle, so this
        // cannot fail. If it did, the memory would stay until the end.
        best_effort(unmapped);
    }
}

/// Takes a range of `length` bytes and maps new memory to all of it but the first
/// page, which nothing can use. Returns the start of that page.
fn map_above_guard(length: u64) -> Result<u64, AxiomError> {
    let mapped = length - GUARD_BYTES;
    memory::with_own_space(|space| {
        let object = memory::create(mapped, Rights::READ.union(Rights::WRITE))?;
        let object = OwnedHandle::adopt(object);
        let start = space.reserve(0, length)?;

        let request = MapRequest {
            object: raw(object.as_handle()?),
            address: start + GUARD_BYTES,
            length: mapped,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            ..MapRequest::default()
        };
        // SAFETY: the reservation was made just now, for this mapping. Its first
        // page is the guard, which the request leaves out.
        if let Err(error) = unsafe { space.map_in_reserved(&request) } {
            // SAFETY: nothing uses the reservation.
            let unmapped = unsafe { space.unmap(start, length, Afterward::Free) };
            best_effort(unmapped);
            return Err(error);
        }
        Ok(start)
    })
}
