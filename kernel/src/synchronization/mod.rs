//! The locks of the kernel and their order (A6, I3, S2, ADR 0062).
//!
//! Every lock is a [`Lock`] and is made with its [`LockName`], which has a rank
//! in the lock order. CPUs get a lock in the order in which they asked for it.
//! `clippy.toml` refuses the lock types of `spin` in the rest of the kernel.
//! `spin::Once` has no rank, so only the boot CPU may initialize one, during boot.
//!
//! In a debug build a checker (`checked.rs`) knows the locks that each CPU
//! holds. It panics, with the names, for a lock that is taken out of order or
//! in an interrupt handler, and for one that is held where none may be. In a
//! release build `unchecked.rs` takes its place, which does nothing.
//!
//! The lock of an interrupt source is the one that a handler does take. So the
//! checker panics if anyone asks for it, or releases it, with interrupts on.

#[cfg(debug_assertions)]
mod checked;
mod order;
#[cfg(not(debug_assertions))]
mod unchecked;

use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};

#[cfg(debug_assertions)]
use checked as checker;
#[cfg(not(debug_assertions))]
use unchecked as checker;

#[cfg(debug_assertions)]
pub(crate) use checker::CpuLocks;
#[cfg(all(debug_assertions, feature = "test-smp-lock"))]
pub(crate) use checker::is_in_handler;
pub(crate) use checker::{assert_no_lock, enter_handler};
pub(crate) use order::LockName;

/// What a CPU does while it waits for a lock. Every lock uses this one.
struct Relax;

impl spin::RelaxStrategy for Relax {
    fn relax() {
        crate::arch::answer_kernel_entry(crate::arch::cpu_index());
        crate::arch::paging::answer_confirmation();
        #[cfg(feature = "test-cpu-start")]
        crate::arch::test_cpu_start_lock_wait();
        #[cfg(feature = "test-smp-lock")]
        crate::tests::smp_lock::relaxing();
        core::hint::spin_loop();
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "the one place that gives this lock a rank"
)]
type Ticket<T> = spin::mutex::TicketMutex<T, Relax>;
#[expect(clippy::disallowed_types, reason = "the guard of the lock with a rank")]
type TicketGuard<'a, T> = spin::mutex::TicketMutexGuard<'a, T, Relax>;

/// A lock with a place in the lock order.
pub(crate) struct Lock<T> {
    place: checker::Place,
    ticket: Ticket<T>,
}

impl<T> Lock<T> {
    pub(crate) const fn new(name: LockName, value: T) -> Self {
        Self {
            place: checker::Place::of(name),
            ticket: Ticket::new(value),
        }
    }

    /// Waits until this CPU has the lock. The caller follows A6 and releases
    /// the lock before it gives up the CPU. It is in no
    /// interrupt handler, except for the lock of an interrupt source, which it takes
    /// with interrupts off.
    #[cfg_attr(debug_assertions, track_caller)]
    pub(crate) fn lock(&self) -> LockGuard<'_, T> {
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::before_lock();
        self.place.check();

        LockGuard {
            value: self.ticket.lock(),
            _held: self.place.hold(),
            _stays_here: PhantomData,
        }
    }

    /// Tries once without entering the ticket queue.
    #[cfg_attr(debug_assertions, track_caller)]
    pub(crate) fn try_lock(&self) -> Option<LockGuard<'_, T>> {
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::before_lock();
        self.place.check();
        let value = self.ticket.try_lock()?;
        Some(LockGuard {
            value,
            _held: self.place.hold(),
            _stays_here: PhantomData,
        })
    }

    /// Consumes the lock and returns the protected value.
    pub(crate) fn into_inner(self) -> T {
        self.ticket.into_inner()
    }

    /// Keeps a ticket and its checker registration for a later withdrawal walk.
    ///
    /// # Safety
    ///
    /// The caller keeps this lock alive and releases it on this CPU with
    /// `release_kept` before leaving the object hold.
    pub(crate) unsafe fn keep_locked(&self, work: impl FnOnce(&mut T)) {
        let mut guard = self.lock();
        work(&mut guard);
        core::mem::forget(guard);
    }

    /// Mutates a value whose ticket this CPU kept.
    ///
    /// # Safety
    ///
    /// This CPU owns a kept ticket and nothing else borrows its value.
    pub(crate) unsafe fn with_kept(&self, work: impl FnOnce(&mut T)) {
        #[cfg(debug_assertions)]
        assert!(self.place.is_held(), "withdrawal lost its lock (A6)");
        // SAFETY: the kept ticket excludes other CPUs and the caller borrows once.
        work(unsafe { &mut *self.ticket.as_mut_ptr() });
    }

    /// Releases a kept ticket.
    ///
    /// # Safety
    ///
    /// This CPU owns a kept ticket and no borrow of the value remains.
    pub(crate) unsafe fn release_kept(&self) {
        #[cfg(debug_assertions)]
        assert!(
            self.place.is_held(),
            "withdrawal released an unheld lock (A6)"
        );
        self.place.release();
        // SAFETY: the caller owns the ticket and has finished using its value.
        unsafe { self.ticket.force_unlock() };
    }

    /// Whether this CPU holds this instance. Only a debug build knows.
    #[cfg(all(
        debug_assertions,
        any(feature = "user-page-hooks", feature = "device-hooks")
    ))]
    pub(crate) fn is_held_here(&self) -> bool {
        self.place.is_held()
    }
}

/// Access to the value of a [`Lock`], until it is dropped.
pub(crate) struct LockGuard<'a, T> {
    /// Clear the checker state before another CPU can acquire the ticket.
    _held: checker::Held<'a>,
    value: TicketGuard<'a, T>,
    /// The CPU that took the lock releases it, so a guard is not `Send`.
    _stays_here: PhantomData<*const ()>,
}

impl<T> Deref for LockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for LockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}
