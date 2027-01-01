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

#[cfg(feature = "lock-study-counters")]
use crate::tests::performance::locks::{self, Acquisition, Hold};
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
        let cpu = crate::arch::cpu_index();
        #[cfg(feature = "lock-study-counters")]
        locks::relax(cpu);
        crate::arch::answer_kernel_entry(cpu);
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
    #[cfg(feature = "lock-study-counters")]
    name: LockName,
}

impl<T> Lock<T> {
    pub(crate) const fn new(name: LockName, value: T) -> Self {
        Self {
            place: checker::Place::of(name),
            ticket: Ticket::new(value),
            #[cfg(feature = "lock-study-counters")]
            name,
        }
    }

    /// Waits until this CPU has the lock. The caller holds only locks with a
    /// lower rank, and it releases the lock before it gives up the CPU. It is in no
    /// interrupt handler, except for the lock of an interrupt source, which it takes
    /// with interrupts off.
    #[cfg_attr(debug_assertions, track_caller)]
    pub(crate) fn lock(&self) -> LockGuard<'_, T> {
        self.place.check();

        #[cfg(feature = "lock-study-counters")]
        let acquisition = Acquisition::start();
        let value = self.ticket.lock();

        LockGuard {
            #[cfg(feature = "lock-study-counters")]
            _sample: acquisition.map(|sample| sample.acquired(self.name)),
            value,
            _held: self.place.hold(),
            _stays_here: PhantomData,
        }
    }

    /// Tries once without entering the ticket queue.
    #[cfg_attr(debug_assertions, track_caller)]
    pub(crate) fn try_lock(&self) -> Option<LockGuard<'_, T>> {
        self.place.check();
        #[cfg(feature = "lock-study-counters")]
        let acquisition = Acquisition::start();
        let Some(value) = self.ticket.try_lock() else {
            #[cfg(feature = "lock-study-counters")]
            if let Some(sample) = acquisition {
                sample.refused(self.name);
            }
            return None;
        };
        Some(LockGuard {
            #[cfg(feature = "lock-study-counters")]
            _sample: acquisition.map(|sample| sample.acquired(self.name)),
            value,
            _held: self.place.hold(),
            _stays_here: PhantomData,
        })
    }

    /// Whether this CPU holds the lock, or another one with its name. Only a debug
    /// build knows.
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
    value: TicketGuard<'a, T>,
    /// Dropped after the lock is released.
    _held: checker::Held,
    /// Samples the end just after the ticket advances.
    #[cfg(feature = "lock-study-counters")]
    _sample: Option<Hold>,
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
