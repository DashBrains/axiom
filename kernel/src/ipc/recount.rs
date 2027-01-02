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
