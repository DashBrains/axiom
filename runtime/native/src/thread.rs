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
//!   it running. A subsequent spawn, join, or handle drop can reclaim an ended
//!   thread if its closure returned. The stack of a thread that exits inside
//!   its closure stays mapped until the program ends. If no further thread
//!   operation runs after a detached thread ends, its resources also stay until
//!   the program ends.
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
/// If the heap has no memory for the closure, its value, or its list item.
pub fn spawn<F, T>(work: F) -> Result<JoinHandle<T>, AxiomError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    reap_detached(None);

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
    let entry = Box::new(Entry {
        thread,
        range,
        value,
        next: None,
    });
    if let Err(error) = start(&entry.thread, (&entry.range, work)) {
        // SAFETY: the thread has not started, so nothing has ever used the
        // range.
        unsafe { entry.range.unmap() };
        return Err(error);
    }

    Ok(JoinHandle {
        entry: Some(entry),
        erase: |entry| entry,
    })
}

/// A thread that [`spawn`] started. Dropping the handle detaches the thread.
pub struct JoinHandle<T> {
    entry: Option<Box<Entry<T>>>,
    /// Spawn establishes the result can be sent to the detached list.
    erase: fn(Box<Entry<T>>) -> Box<dyn Detached>,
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
    /// If cleanup of a detached thread panics, including in its result's
    /// destructor, or if the runtime cannot wait for a lock.
    pub fn join(mut self) -> Result<T, AxiomError> {
        reap_detached(None);

        let Some(entry) = self.entry.take() else {
            panic!("a join handle has no thread");
        };
        if let Err(error) = thread_wait(&entry.thread, Deadline::NEVER) {
            self.entry = Some(entry);
            return Err(error);
        }
        entry.take_result()
    }
}

impl<T> Drop for JoinHandle<T> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            reap_detached(Some((self.erase)(entry)));
        }
    }
}

impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle").finish_non_exhaustive()
    }
}

type List = Option<Box<dyn Detached>>;

static DETACHED: Mutex<List> = Mutex::new(None);

/// A list item is allocated before the thread starts so detaching does not
/// need heap space. Type erasure lets the list hold any closure result.
struct Entry<T> {
    thread: OwnedHandle,
    range: Range,
    value: Arc<Mutex<Option<T>>>,
    next: List,
}

impl<T> Entry<T> {
    /// The caller has already waited successfully for the thread to stop.
    fn take_result(self) -> Result<T, AxiomError> {
        drop(self.thread);

        // If the closure did not return, values on its stack may still be in
        // use, for example through references to pinned values.
        let value = self.value.lock().take().ok_or(AxiomError::NotFound)?;
        // SAFETY: the thread has stopped and its closure returned. The result
        // is 'static and the program follows the module rule for TLS borrows.
        unsafe { self.range.unmap() };
        Ok(value)
    }
}

trait Detached: Send {
    fn next(&mut self) -> &mut List;
    fn has_stopped(&self) -> bool;
    fn reclaim(self: Box<Self>);
}

impl<T: Send + 'static> Detached for Entry<T> {
    fn next(&mut self) -> &mut List {
        &mut self.next
    }

    fn has_stopped(&self) -> bool {
        // The kernel looks once. TimedOut and InvalidArgument (our own handle)
        // leave the item on the list, as does any other unconfirmed stop.
        thread_wait(&self.thread, Deadline::PASSED).is_ok()
    }

    fn reclaim(self: Box<Self>) {
        // An early exit has no result and leaves its range mapped. In either
        // case the kernel handle and the list item are released.
        drop(self.take_result());
    }
}

/// Walks the current list once. A running thread keeps its handle and range.
/// Unmapping, heap operations and result destructors run outside the lock.
fn reap_detached(new: List) {
    let mut finished = None;
    {
        let mut list = DETACHED.lock();
        let mut pending = list.take();
        if let Some(mut entry) = new {
            *entry.next() = pending;
            pending = Some(entry);
        }

        while let Some(mut entry) = pending {
            pending = entry.next().take();
            let destination = if entry.has_stopped() {
                &mut finished
            } else {
                &mut *list
            };
            *entry.next() = destination.take();
            *destination = Some(entry);
        }
    }

    while let Some(mut entry) = finished {
        finished = entry.next().take();
        entry.reclaim();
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
    // start fails, and a join or reap, after its wait, unmap it. Its block fits the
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
