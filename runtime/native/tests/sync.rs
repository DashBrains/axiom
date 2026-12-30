//! Host checks for the access and ownership rules of the runtime locks. The
//! syscall stubs only supply explicit results. Ring-3 tests exercise parking.

extern crate self as abi;

#[path = "../src/sync.rs"]
mod sync;

use std::cell::Cell;
use std::sync::atomic::AtomicU32;

use sync::{Condvar, Mutex, Once, WaitOutcome};

#[derive(Clone, Copy, Debug)]
enum AxiomError {
    InvalidArgument,
    PageUnavailable,
    TimedOut,
}

#[derive(Clone, Copy)]
enum WordScope {
    Private,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Deadline(bool);

impl Deadline {
    const NEVER: Self = Self(false);
    const PASSED: Self = Self(true);
}

thread_local! {
    static WAIT_ERROR: Cell<Option<AxiomError>> = const { Cell::new(None) };
    static WAKE_COUNT: Cell<Option<u32>> = const { Cell::new(None) };
}

fn atomic_wait(_: &AtomicU32, _: u32, _: (WordScope, Deadline)) -> Result<(), AxiomError> {
    match WAIT_ERROR.take() {
        Some(error) => Err(error),
        None => panic!("unexpected atomic_wait"),
    }
}

fn atomic_wake(_: *const AtomicU32, count: u32, _: WordScope) -> Result<u32, AxiomError> {
    assert_eq!(WAKE_COUNT.take(), Some(count), "unexpected atomic_wake");
    Ok(0)
}

#[test]
fn condition_notifications_pass_the_exact_wake_count() {
    let condvar = Condvar::new();
    WAKE_COUNT.set(Some(1));
    condvar.notify_one();
    assert!(WAKE_COUNT.take().is_none());
    WAKE_COUNT.set(Some(u32::MAX));
    condvar.notify_all();
    assert!(WAKE_COUNT.take().is_none());
}

#[test]
fn uncontended_mutex_and_guard_access() {
    let mut mutex = Mutex::new(4);
    *mutex.get_mut() += 1;
    let mut guard = mutex.lock();
    *guard += 2;
    assert!(mutex.try_lock().is_none());
    std::thread::scope(|scope| {
        scope.spawn(|| assert!(mutex.try_lock().is_none()));
        scope.spawn(|| assert_eq!(*guard, 7));
    });
    drop(guard);
    assert_eq!(*mutex.try_lock().unwrap(), 7);
    assert_eq!(mutex.into_inner(), 7);
}

#[test]
fn once_drops_only_an_initialized_value() {
    struct Witness<'a>(&'a Cell<u32>);

    impl Drop for Witness<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let dropped = Cell::new(0);
    drop(Once::<Witness<'_>>::new());
    let cell = Once::new();
    assert!(cell.get().is_none());
    let value = cell.call_once(|| {
        assert!(cell.get().is_none());
        Witness(&dropped)
    });
    assert!(std::ptr::eq(cell.get().unwrap(), value));
    assert!(std::ptr::eq(
        cell.call_once(|| panic!("initialized twice")),
        value
    ));
    assert_eq!(dropped.get(), 0);

    drop(cell);
    assert_eq!(dropped.get(), 1);
}

#[test]
fn a_timed_condition_wait_reacquires_the_mutex() {
    let mutex = Mutex::new(5);
    let condvar = Condvar::new();
    let guard = mutex.lock();
    WAIT_ERROR.set(Some(AxiomError::TimedOut));

    let (guard, outcome) = condvar.wait_deadline(guard, Deadline::PASSED);
    assert_eq!(outcome, WaitOutcome::TimedOut);
    assert!(mutex.try_lock().is_none());
    assert_eq!(*guard, 5);
}

#[test]
fn a_condition_wait_panics_on_word_errors() {
    for error in [
        AxiomError::InvalidArgument,
        AxiomError::PageUnavailable,
        AxiomError::TimedOut,
    ] {
        let ran = std::panic::catch_unwind(|| {
            let mutex = Mutex::new(());
            let condvar = Condvar::new();
            WAIT_ERROR.set(Some(error));
            let guard = condvar.wait(mutex.lock());
            drop(guard);
        });
        assert!(ran.is_err());
        assert!(WAIT_ERROR.take().is_none());
    }
}

#[test]
fn an_unavailable_mutex_word_does_not_grant_the_lock() {
    let mutex = Mutex::new(5);
    let guard = mutex.lock();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        WAIT_ERROR.set(Some(AxiomError::PageUnavailable));
        drop(mutex.lock());
    }));
    assert!(ran.is_err());
    assert!(WAIT_ERROR.take().is_none());
    assert_eq!(*guard, 5);
    // Only the host continues after the panic. Its guard still owns the mutex.
    WAKE_COUNT.set(Some(1));
    drop(guard);
}
