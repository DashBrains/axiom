//! Test-only admission fence for counting IPC allocations.

use core::sync::atomic::{AtomicUsize, Ordering};

const CLOSED: usize = 1 << (usize::BITS - 1);
static ROUNDS: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct Activity;

impl Activity {
    pub(crate) fn enter() -> Self {
        update_open(|state| state + 1);
        Self
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        ROUNDS.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct Recount;

impl Recount {
    pub(crate) fn close() -> Self {
        #[cfg(debug_assertions)]
        assert!(
            !crate::objects::is_held_here(),
            "recount must close admission before OBJECTS"
        );
        update_open(|state| state | CLOSED);
        while ROUNDS.load(Ordering::Acquire) != CLOSED {
            core::hint::spin_loop();
        }
        Self
    }
}

impl Drop for Recount {
    fn drop(&mut self) {
        ROUNDS.store(0, Ordering::Release);
    }
}

fn update_open(change: impl Fn(usize) -> usize) {
    while ROUNDS
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |state| {
            (state & CLOSED == 0).then(|| change(state))
        })
        .is_err()
    {
        core::hint::spin_loop();
    }
}

// Transitions already holding OBJECTS must never wait on closed admission.
static DETACHED: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct Detached;

impl Detached {
    pub(crate) fn new() -> Self {
        DETACHED.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        DETACHED.fetch_sub(1, Ordering::Release);
    }
}

/// A detached owner leaves within a few rounds, unless the caller holds one itself.
const QUIET_TRIES: usize = 1 << 20;

pub(crate) fn with_quiet<R>(
    visible: usize,
    mut work: impl FnMut(&mut crate::objects::ObjectArena, &mut crate::objects::ProcessHandles) -> R,
) -> R {
    for _ in 0..QUIET_TRIES {
        let _admission = Recount::close();
        if let Some(result) = crate::objects::with_objects(|arena, kernel| {
            (DETACHED.load(Ordering::Acquire) == visible).then(|| work(arena, kernel))
        }) {
            return result;
        }
        core::hint::spin_loop();
    }
    panic!("a recount waits for detached work that nobody finishes");
}
