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
//! - **Without a join:** dropping a [`JoinHandle`] detaches the thread and leaves
//!   it running. A subsequent spawn, join, or handle drop collects an ended
//!   thread. It frees the stack if the closure returned and the worker finished
//!   releasing the result. The last owner drops an unused result in place.
//!   This is the worker if the handle has released its reference, or the
//!   thread dropping the handle if the worker released its reference first.
//!   If no later operation collects a stopped thread, its range stays until
//!   the program ends. The range also stays if the worker exits inside the
//!   closure or its result's destructor.
//! - **Limits:** 16 threads in a program, with the first one. A [`JoinHandle`]
//!   takes one of the program's 256 handles. A detached thread keeps that slot
//!   until a later spawn, join, or handle drop finds it stopped. Each range
//!   takes one of the memory objects that all programs share. The runtime keeps
//!   another handle for the address space, which the heap also uses.
//!
//! There are no destructors for thread-local variables.
//!
//! **Never hold a reference to a `#[thread_local]` variable across an `await`.**
//! The pinned compiler accepts it, but the future can then leave the thread and
//! use the variable after joining or collecting the detached thread frees it.
//! Read or copy the value instead.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::arch::naked_asm;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use abi::arch::x86_64::ThreadStart;
use abi::memory::{MapRequest, Permissions};
use abi::{AxiomError, Rights, process, user};
use thread_block::x86_64;

use crate::memory::{self, Afterward};
use crate::{
    Deadline, Mutex, OwnedHandle, best_effort, raw, thread_create, thread_exit, thread_local,
    thread_start, thread_wait, word,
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
/// If the heap has no memory for the closure, result, or list item, or the
/// kernel cannot wait for a runtime lock or wake its waiters. A captured
/// value's destructor can also panic when a failed start drops `work`.
pub fn spawn<F, T>(work: F) -> Result<JoinHandle<T>, AxiomError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    reap_detached();

    // First what fails most easily. If the last handle to a thread that never
    // started closes, the thread is gone.
    let thread = thread_create()?;
    let range = Range::map()?;

    let value = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&value);
    let returned = Arc::new(AtomicBool::new(false));
    let completed = Arc::clone(&returned);
    let work: Work = Box::new(move || {
        let value = work();
        *slot.lock() = Some(value);
        drop(slot);
        // Publish only after dropping the worker's reference. The result's
        // destructor can call thread_exit before this point.
        completed.store(true, Ordering::Release);
    });
    let entry = Box::new(Entry {
        thread,
        range,
        returned,
        next: None,
    });
    if let Err((error, work)) = start(&entry.thread, (&entry.range, work)) {
        let Entry { thread, range, .. } = *entry;
        // SAFETY: the thread has not started, so nothing has ever used the
        // range.
        unsafe { range.unmap() };
        drop(thread);
        // Last, because a captured value's destructor can call thread_exit.
        drop(work);
        return Err(error);
    }

    Ok(JoinHandle {
        entry: Some(entry),
        value: Some(value),
    })
}

/// A thread that [`spawn`] started. Dropping the handle detaches the thread
/// and releases its reference to the result. If the worker already released
/// its reference, the unused result is destroyed on the dropping thread.
pub struct JoinHandle<T> {
    entry: List,
    value: Option<Arc<Mutex<Option<T>>>>,
}

impl<T> JoinHandle<T> {
    /// Waits until the thread has ended, and returns the value of its closure.
    /// The memory of a thread that returned is then free.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` in the thread itself, which stays running and is
    /// detached. `NotFound` if the thread left with [`thread_exit`] and so has
    /// no value. Its stack then stays mapped until the program ends.
    ///
    /// # Panics
    ///
    /// If the runtime cannot wait for a lock or wake its waiters.
    pub fn join(mut self) -> Result<T, AxiomError> {
        reap_detached();

        let Some(entry) = self.entry.take() else {
            panic!("a join handle has no thread");
        };
        if let Err(error) = thread_wait(&entry.thread, Deadline::NEVER) {
            self.entry = Some(entry);
            return Err(error);
        }
        // SAFETY: the wait above has seen the thread stop.
        unsafe { entry.reclaim() };
        self.value
            .as_ref()
            .and_then(|value| value.lock().take())
            .ok_or(AxiomError::NotFound)
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        if let Some(mut entry) = self.entry.take() {
            {
                let mut list = DETACHED.lock();
                entry.next = list.take();
                *list = Some(entry);
            }

            // An unused result can run arbitrary code, including thread_exit.
            // Its entry is already on the list, and we hold no runtime lock.
            drop(self.value.take());
            reap_detached();
        }
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle").finish_non_exhaustive()
    }
}

type List = Option<Box<Entry>>;

static DETACHED: Mutex<List> = Mutex::new(None);

/// Spawn allocates the list item before the thread starts. The list owns the
/// handle and range independently of the closure's result.
struct Entry {
    thread: OwnedHandle,
    range: Range,
    returned: Arc<AtomicBool>,
    next: List,
}

impl Entry {
    /// Closes the handle, and gives the range back if the closure returned.
    ///
    /// # Safety
    ///
    /// The caller has waited for the thread, and the wait has succeeded.
    unsafe fn reclaim(self) {
        drop(self.thread);

        // Acquire sees the worker's publication after it releases the result.
        if self.returned.load(Ordering::Acquire) {
            // SAFETY: the caller promises that the thread stopped, and that was
            // after the closure returned and released its result. The result is
            // 'static and the program follows the module rule for TLS borrows.
            unsafe { self.range.unmap() };
        }
    }
}

/// Walks the current list once. A running thread keeps its handle and range.
/// Unmapping, closing handles, and freeing entries run outside the lock.
fn reap_detached() {
    let mut finished = None;
    {
        let mut list = DETACHED.lock();
        let mut pending = list.take();
        while let Some(mut entry) = pending {
            pending = entry.next.take();
            // TimedOut, InvalidArgument (our own thread), and any other
            // unconfirmed stop keep the entry on the list.
            let destination = if thread_wait(&entry.thread, Deadline::PASSED).is_ok() {
                &mut finished
            } else {
                &mut *list
            };
            entry.next = destination.take();
            *destination = Some(entry);
        }
    }

    while let Some(mut entry) = finished {
        finished = entry.next.take();
        // SAFETY: only entries whose wait succeeded are on this list.
        unsafe { entry.reclaim() };
    }
}

/// Starts the created `thread` on `range` with `work`.
///
/// # Errors
///
/// The error of `thread_start`, with `work`, which has not run.
fn start(thread: &OwnedHandle, (range, work): (&Range, Work)) -> Result<(), (AxiomError, Work)> {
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
    // start fails, and a join or reap, after its wait, unmap it. Its block fits the
    // variables of this program.
    unsafe { thread_start(thread, &start) }.map_err(|error| {
        // SAFETY: the pointer comes from `into_raw` above, and no thread has got
        // it.
        (error, *unsafe { Box::from_raw(work) })
    })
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
