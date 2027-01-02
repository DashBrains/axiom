//! Test-only admission fence for counting IPC allocations.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::objects::jobs::JobId;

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

/// Detached reply and queue payload refunds finish in a few rounds.
const QUIET_TRIES: usize = 1 << 20;

pub(crate) fn with_quiet<R>(
    mut work: impl FnMut(&mut crate::objects::ObjectArena, &mut crate::objects::ProcessHandles) -> R,
) -> R {
    for _ in 0..QUIET_TRIES {
        let _admission = Recount::close();
        if let Some(result) = crate::objects::with_objects(|arena, kernel| {
            (DETACHED.load(Ordering::Acquire) == 0).then(|| work(arena, kernel))
        }) {
            return result;
        }
        core::hint::spin_loop();
    }
    panic!("a recount waits for detached work that nobody finishes");
}

/// One test bookkeeping slot per installed queue backing, reserved at creation.
enum Queue {
    Free(Option<usize>),
    Attached,
    Detached {
        payer: JobId,
        fixed: usize,
        payload: usize,
    },
}

pub(crate) struct Queues {
    slots: alloc::vec::Vec<Queue>,
    free: Option<usize>,
}

impl Queues {
    pub(crate) const EMPTY: Self = Self {
        slots: alloc::vec::Vec::new(),
        free: None,
    };

    pub(crate) fn reserve(&mut self) -> Result<usize, abi::AxiomError> {
        if let Some(slot) = self.free {
            let entry = self.entry(slot);
            let Queue::Free(next) = core::mem::replace(entry, Queue::Attached) else {
                panic!("queue recount free list points to live backing");
            };
            self.free = next;
            return Ok(slot);
        }
        let bytes = self.slots.capacity().max(4) * 2 * size_of::<Queue>();
        crate::memory::heap::provision(bytes, || self.slots.try_reserve(1))
            .map_err(|_| abi::AxiomError::OutOfMemory)?;
        let slot = self.slots.len();
        self.slots.push(Queue::Attached);
        Ok(slot)
    }

    pub(super) fn detach(&mut self, slot: usize, (payer, fixed, payload): (JobId, usize, usize)) {
        let entry = self.entry(slot);
        assert!(matches!(entry, Queue::Attached), "a queue detaches once");
        *entry = Queue::Detached {
            payer,
            fixed,
            payload,
        };
    }

    pub(super) fn clear_payload(&mut self, slot: usize) {
        let Queue::Detached { payload, .. } = self.entry(slot) else {
            panic!("a detached queue owns the released payload");
        };
        *payload = 0;
    }

    pub(super) fn restore(&mut self, slot: usize) {
        let entry = self.entry(slot);
        assert!(matches!(entry, Queue::Detached { payload: 0, .. }));
        *entry = Queue::Attached;
    }

    pub(super) fn free(&mut self, slot: usize) {
        let next = self.free;
        let old = core::mem::replace(self.entry(slot), Queue::Free(next));
        assert!(!matches!(old, Queue::Free(_)), "a queue refunds once");
        self.free = Some(slot);
    }

    #[cfg(any(
        feature = "thread-hooks",
        feature = "test-jobs-root",
        feature = "test-msg",
        feature = "test-msg-call"
    ))]
    pub(crate) fn registry_bytes(&self) -> usize {
        self.slots.capacity() * size_of::<Queue>()
    }

    pub(crate) fn detached(&self, mut count: impl FnMut(JobId, usize, usize)) {
        for entry in &self.slots {
            if let Queue::Detached {
                payer,
                fixed,
                payload,
            } = *entry
            {
                count(payer, fixed, payload);
            }
        }
    }

    fn entry(&mut self, slot: usize) -> &mut Queue {
        self.slots
            .get_mut(slot)
            .unwrap_or_else(|| panic!("queue recount slot is installed"))
    }
}
