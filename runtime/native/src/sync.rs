//! Locks and one-time initialization for threads of one program.
//!
//! The slow paths sleep on private atomic words. A panic ends the program, so
//! locks do not poison.

use abi::AxiomError;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ops::{Deref, DerefMut};
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::{Deadline, WordScope, atomic_wait, atomic_wake};

/// Reports whether the deadline passed. A successful wait is only a hint.
fn wait_word(word: &AtomicU32, expected: u32, deadline: Deadline) -> WaitOutcome {
    match atomic_wait(word, expected, (WordScope::Private, deadline)) {
        Ok(_) => WaitOutcome::ChangedOrWoken,
        Err(AxiomError::TimedOut) if deadline != Deadline::NEVER => WaitOutcome::TimedOut,
        Err(error) => panic!("cannot wait for a runtime lock: {error:?}"),
    }
}

/// Uses only the address, which may have been freed since a release.
fn wake_word(word: *const AtomicU32, count: u32) {
    if let Err(error) = atomic_wake(word, count, WordScope::Private) {
        panic!("cannot wake a runtime lock: {error:?}");
    }
}

const FREE: u32 = 0;
const LOCKED: u32 = 1;
const CONTENDED: u32 = 2;

/// Gives one thread at a time access to a value. An uncontended acquisition
/// and release make no system calls. The lock does not poison.
///
/// Recursive acquisition blocks the calling thread.
pub struct Mutex<T: ?Sized> {
    state: AtomicU32,
    value: UnsafeCell<T>,
}

// SAFETY: the atomic state grants exclusive access, so threads may take turns
// owning a mutable borrow of a Send value.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    /// Creates an unlocked mutex.
    pub const fn new(value: T) -> Self {
        Self {
            state: AtomicU32::new(FREE),
            value: UnsafeCell::new(value),
        }
    }

    /// Returns the value. Ownership of the mutex excludes other threads.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Locks the mutex, waiting if necessary.
    ///
    /// # Panics
    ///
    /// If the kernel cannot supply the page of its wait word, rejects its
    /// address, returns a timeout for the infinite wait, or reports another
    /// error. An error cannot grant access or serve as a wake.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        if let Some(guard) = self.try_lock() {
            return guard;
        }

        self.lock_contended();
        self.guard()
    }

    /// Tries once to lock the mutex without waiting.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        // Acquire sees the previous owner's writes. Failure grants no access.
        self.state
            .compare_exchange(FREE, LOCKED, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| self.guard())
    }

    /// Borrows the value. The exclusive borrow already excludes other threads.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    #[cold]
    fn lock_contended(&self) {
        loop {
            // Acquire sees the previous owner's writes on success. Keep
            // CONTENDED when taking the lock so the next unlock wakes a peer.
            if self.state.swap(CONTENDED, Ordering::Acquire) == FREE {
                return;
            }

            // A wake or a changed word means to try the acquisition again.
            let _ = wait_word(&self.state, CONTENDED, Deadline::NEVER);
        }
    }

    /// Only the thread that took the lock can make its guard.
    fn guard(&self) -> MutexGuard<'_, T> {
        MutexGuard {
            mutex: self,
            thread: PhantomData,
        }
    }
}

/// Exclusive access to a mutex's value. Only the acquiring thread can release
/// it. Dropping the guard releases the lock.
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    thread: PhantomData<*mut ()>,
}

// SAFETY: sharing the guard only exposes shared references to the Sync value.
// Unlock and mutable access require ownership or an exclusive borrow.
unsafe impl<T: ?Sized + Sync> Sync for MutexGuard<'_, T> {}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this guard owns the lock, and a shared guard only reads.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this guard owns the lock, and its exclusive borrow excludes
        // all other references to the value.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        let word = ptr::from_ref(&self.mutex.state);
        // Release publishes writes to the next guard. The raw address is
        // ready before the release, so the wake does not borrow freed memory.
        if self.mutex.state.swap(FREE, Ordering::Release) == CONTENDED {
            wake_word(word, 1);
        }
    }
}

/// The outcome of a condition variable wait. Check the predicate under the
/// returned guard after either outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WaitOutcome {
    /// The sequence changed before parking, or the kernel chose this waiter.
    /// The predicate can still be false.
    ChangedOrWoken,
    /// The kernel reached the deadline before choosing this waiter.
    TimedOut,
}

/// Waits for notifications while a mutex is unlocked. The caller guards the
/// predicate with that mutex and checks it again after each wait. The sequence
/// wraps after 2^32 notifications. Exactly that many between the snapshot and
/// the wait can make a waiter miss the change.
pub struct Condvar {
    sequence: AtomicU32,
}

impl Condvar {
    /// Creates a condition variable.
    pub const fn new() -> Self {
        Self {
            sequence: AtomicU32::new(0),
        }
    }

    /// Unlocks the mutex, waits, and locks the same mutex again.
    ///
    /// # Panics
    ///
    /// If the kernel cannot wait on the sequence word or the mutex.
    pub fn wait<'a, T: ?Sized>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        self.wait_deadline(guard, Deadline::NEVER).0
    }

    /// Like [`Self::wait`], with a deadline for the notification. Reacquiring
    /// the mutex can take longer.
    ///
    /// # Panics
    ///
    /// If the kernel reports an error other than a timeout.
    pub fn wait_deadline<'a, T: ?Sized>(
        &self,
        guard: MutexGuard<'a, T>,
        deadline: Deadline,
    ) -> (MutexGuard<'a, T>, WaitOutcome) {
        self.wait_after_unlock(guard, (deadline, || {}))
    }

    /// Allows the test program to arrange a notification in the gap before
    /// the syscall.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn wait_with_hook<'a, T: ?Sized>(
        &self,
        guard: MutexGuard<'a, T>,
        options: (Deadline, impl FnOnce()),
    ) -> (MutexGuard<'a, T>, WaitOutcome) {
        self.wait_after_unlock(guard, options)
    }

    fn wait_after_unlock<'a, T: ?Sized>(
        &self,
        guard: MutexGuard<'a, T>,
        (deadline, after_unlock): (Deadline, impl FnOnce()),
    ) -> (MutexGuard<'a, T>, WaitOutcome) {
        let mutex = guard.mutex;
        // Only the sequence matters here. The mutex orders predicate access.
        let expected = self.sequence.load(Ordering::Relaxed);
        drop(guard);
        after_unlock();

        let outcome = wait_word(&self.sequence, expected, deadline);
        (mutex.lock(), outcome)
    }

    /// Wakes one current waiter, if any.
    ///
    /// # Panics
    ///
    /// If the kernel rejects the private wake.
    pub fn notify_one(&self) {
        self.notify(1);
    }

    /// Wakes all current waiters.
    ///
    /// # Panics
    ///
    /// If the kernel rejects the private wake.
    pub fn notify_all(&self) {
        self.notify(u32::MAX);
    }

    fn notify(&self, count: u32) {
        let word = ptr::from_ref(&self.sequence);
        // The sequence only detects notifications. The mutex publishes data.
        self.sequence.fetch_add(1, Ordering::Relaxed);
        wake_word(word, count);
    }
}

impl Default for Condvar {
    fn default() -> Self {
        Self::new()
    }
}

const EMPTY: u32 = 0;
const RUNNING: u32 = 1;
const WAITED: u32 = 2;
const READY: u32 = 3;

/// Stores a value initialized once. Reading an initialized value does not
/// make a system call.
pub struct Once<T> {
    state: AtomicU32,
    value: UnsafeCell<MaybeUninit<T>>,
}

// SAFETY: initialization sends the value to the cell, which can be dropped on
// another thread. The release publishes it before readers share references.
unsafe impl<T: Send + Sync> Sync for Once<T> {}

impl<T> Once<T> {
    /// Creates an empty cell.
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(EMPTY),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Returns the value if initialization has finished, without waiting.
    pub fn get(&self) -> Option<&T> {
        // Acquire pairs with the initializer's release before reading the value.
        (self.state.load(Ordering::Acquire) == READY).then(|| self.value())
    }

    /// Initializes the cell or waits for the thread that is initializing it.
    /// Calling this on the same cell from its initializer blocks forever.
    /// Calling [`Self::get`] from the initializer returns `None`.
    ///
    /// # Panics
    ///
    /// If the initializer panics, the program ends. A wait or wake error from
    /// the kernel also ends the program.
    pub fn call_once(&self, initialize: impl FnOnce() -> T) -> &T {
        loop {
            // Acquire pairs with the initializer's release if we see READY.
            match self.state.load(Ordering::Acquire) {
                READY => return self.value(),
                EMPTY => {
                    // This claims the right to initialize. No value exists yet.
                    if self
                        .state
                        .compare_exchange(EMPTY, RUNNING, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                    {
                        return self.initialize(initialize);
                    }
                }
                RUNNING => {
                    // Record a waiter without overwriting a concurrent release.
                    if self
                        .state
                        .compare_exchange(RUNNING, WAITED, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                    {
                        let _ = wait_word(&self.state, WAITED, Deadline::NEVER);
                    }
                }
                WAITED => {
                    let _ = wait_word(&self.state, WAITED, Deadline::NEVER);
                }
                _ => panic!("invalid state of a runtime Once"),
            }
        }
    }

    fn initialize(&self, initialize: impl FnOnce() -> T) -> &T {
        let value = initialize();
        // SAFETY: only the thread that changed EMPTY to RUNNING can write.
        // Other threads cannot read until it publishes READY.
        unsafe { (*self.value.get()).write(value) };

        let word = ptr::from_ref(&self.state);
        // Release makes initialization visible to all readers of READY.
        if self.state.swap(READY, Ordering::Release) == WAITED {
            wake_word(word, u32::MAX);
        }
        self.value()
    }

    /// The caller saw READY or initialized the value itself.
    fn value(&self) -> &T {
        // SAFETY: every caller knows that initialization finished, and the
        // cell cannot be dropped while the shared reference exists.
        unsafe { &*self.value.get().cast::<T>() }
    }
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Drop for Once<T> {
    fn drop(&mut self) {
        if *self.state.get_mut() == READY {
            // SAFETY: READY means the value was written, and the exclusive
            // borrow excludes both initialization and readers.
            unsafe { self.value.get_mut().assume_init_drop() };
        }
    }
}
