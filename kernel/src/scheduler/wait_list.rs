//! Intrusive doubly-linked waiter lists backed by prepaid per-slot [`WaitLink`] nodes.
//!
//! Each [`WaitLink`] is guarded strictly by the lock owning the [`WaitList`] it
//! is in (never `SCHEDULER`). A thread assigns each active registration a distinct
//! link index `0..MAX_WAIT` and withdraws it under the owner's lock before reusing
//! that index, stopping, or letting its slot be reclaimed.

use core::cell::UnsafeCell;

use abi::channel::MAX_WAIT;
use cpu_state::ThreadPlace;

const LINK_SHIFT: u32 = 3;
const LINK_MASK: usize = (1 << LINK_SHIFT) - 1;
const NONE_LINK: u16 = u16::MAX;
const _: () = assert!(MAX_WAIT <= (1 << LINK_SHIFT));
const _: () = assert!((1024usize << LINK_SHIFT) < NONE_LINK as usize);

/// Prepaid intrusive link owned by one registration slot of a [`super::ThreadSlot`].
#[derive(Clone, Copy)]
pub(crate) struct WaitLink {
    prev: u16,
    next: u16,
    linked: bool,
    place: ThreadPlace,
}

impl WaitLink {
    pub(crate) const EMPTY: Self = Self {
        prev: NONE_LINK,
        next: NONE_LINK,
        linked: false,
        place: ThreadPlace::NONE,
    };

    pub(super) const fn is_linked(self) -> bool {
        self.linked
    }
}

/// Intrusive FIFO doubly-linked waiter list guarded by its owner's lock.
pub(crate) struct WaitList {
    head: u16,
    tail: u16,
    len: u32,
}

impl WaitList {
    pub(crate) const EMPTY: Self = Self {
        head: NONE_LINK,
        tail: NONE_LINK,
        len: 0,
    };

    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(any(feature = "test-user-copy", feature = "thread-hooks"))]
    pub(crate) const fn len(&self) -> u32 {
        self.len
    }

    /// Appends `place`'s `link` node to the tail under the owner's lock.
    pub(crate) fn push_back(&mut self, place: ThreadPlace, link: usize) {
        debug_assert!(place.is_user() && link < MAX_WAIT);
        let id = encode(place.index(), link);
        let cell = super::wait_link_cell(place.index(), link);
        // SAFETY: caller holds this list's owning lock; `link` belongs exclusively to this wait.
        unsafe {
            let node = &mut *cell.get();
            assert!(!node.linked, "wait link is already in a WaitList");
            *node = WaitLink {
                prev: self.tail,
                next: NONE_LINK,
                linked: true,
                place,
            };
        }
        if self.tail == NONE_LINK {
            self.head = id;
        } else {
            // SAFETY: `self.tail` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell(self.tail).get()).next = id };
        }
        self.tail = id;
        self.len += 1;
    }

    /// Removes `place`'s `link` node if a wake or teardown has not already unlinked it.
    pub(crate) fn remove(&mut self, place: ThreadPlace, link: usize) {
        if !place.is_user() {
            return;
        }
        debug_assert!(link < MAX_WAIT);
        let id = encode(place.index(), link);
        let cell = super::wait_link_cell(place.index(), link);
        // SAFETY: caller holds this list's owning lock; `link` is never reused before withdraw.
        let node = unsafe { *cell.get() };
        if !node.linked {
            return;
        }
        debug_assert!(node.place == place && self.len > 0);
        if node.prev == NONE_LINK {
            debug_assert_eq!(self.head, id, "wait link belongs to another WaitList");
            self.head = node.next;
        } else {
            // SAFETY: `node.prev` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell(node.prev).get()).next = node.next };
        }
        if node.next == NONE_LINK {
            debug_assert_eq!(self.tail, id, "wait link belongs to another WaitList");
            self.tail = node.prev;
        } else {
            // SAFETY: `node.next` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell(node.next).get()).prev = node.prev };
        }
        self.len -= 1;
        // SAFETY: `cell` is unlinked under the list's owning lock.
        unsafe { *cell.get() = WaitLink::EMPTY };
    }

    /// Pops and unlinks up to `out.len()` waiters from the head.
    pub(crate) fn pop_batch(&mut self, out: &mut [ThreadPlace]) -> usize {
        let mut count = 0;
        for dst in out.iter_mut() {
            if self.head == NONE_LINK {
                break;
            }
            let cell = link_cell(self.head);
            // SAFETY: `self.head` belongs to this `WaitList` under the owner's lock.
            let node = unsafe { *cell.get() };
            debug_assert!(node.linked, "unlinked node in WaitList");
            self.head = node.next;
            if self.head == NONE_LINK {
                self.tail = NONE_LINK;
            } else {
                // SAFETY: new head belongs to this `WaitList` under the same lock.
                unsafe { (*link_cell(self.head).get()).prev = NONE_LINK };
            }
            self.len -= 1;
            // SAFETY: `cell` is unlinked under the owner's lock before any wake.
            unsafe { *cell.get() = WaitLink::EMPTY };
            *dst = node.place;
            count += 1;
        }
        count
    }

    /// Drains all waiters in fixed-size batches under the list's owning lock.
    #[inline(never)]
    pub(crate) fn drain_batches(&mut self, mut deliver: impl FnMut(&[ThreadPlace])) {
        let mut batch = [ThreadPlace::NONE; 16];
        loop {
            let count = self.pop_batch(&mut batch);
            let Some(slice) = batch.get(..count).filter(|slice| !slice.is_empty()) else {
                break;
            };
            deliver(slice);
        }
    }

    /// Unlinks and wakes every waiter in this list in fixed-size batches.
    #[inline(never)]
    pub(crate) fn wake_all(&mut self) {
        self.drain_batches(super::wake_places);
    }
}

impl Drop for WaitList {
    fn drop(&mut self) {
        assert!(self.is_empty(), "WaitList dropped with linked waiters");
    }
}

#[inline(always)]
fn encode(slot: usize, link: usize) -> u16 {
    u16::try_from((slot << LINK_SHIFT) | link).unwrap_or_else(|_| panic!("wait link id fits u16"))
}

#[inline(always)]
fn link_cell(id: u16) -> &'static UnsafeCell<WaitLink> {
    let raw = usize::from(id);
    super::wait_link_cell(raw >> LINK_SHIFT, raw & LINK_MASK)
}
