//! Intrusive doubly-linked waiter lists backed by prepaid per-slot [`WaitLink`] nodes.
//!
//! Each [`WaitLink`] is guarded strictly by the lock owning the [`WaitList`] it
//! is in (never `SCHEDULER`). A thread assigns each active registration a distinct
//! link index `0..MAX_WAIT` and withdraws it under the owner's lock before reusing
//! that index, stopping, or letting its slot be reclaimed.

use core::cell::UnsafeCell;

use abi::channel::MAX_WAIT;
use cpu_state::ThreadPlace;
use object_arena::ObjectId;

const LINK_SHIFT: u32 = 3;
const LINK_MASK: usize = (1 << LINK_SHIFT) - 1;
const KERNEL_LINK: u16 = u16::MAX - 1;
const NONE_LINK: u16 = u16::MAX;
const _: () = assert!(MAX_WAIT <= (1 << LINK_SHIFT));
const _: () = assert!((1024usize << LINK_SHIFT) < KERNEL_LINK as usize);

/// Prepaid intrusive link owned by one registration slot of a [`super::ThreadSlot`].
#[derive(Clone, Copy)]
pub(crate) struct WaitLink {
    prev: u16,
    next: u16,
    linked: bool,
    place: ThreadPlace,
    thread: ObjectId,
}

impl WaitLink {
    pub(crate) const EMPTY: Self = Self {
        prev: NONE_LINK,
        next: NONE_LINK,
        linked: false,
        place: ThreadPlace::NONE,
        thread: ObjectId::from_raw(0),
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
    pub(crate) fn push_back(&mut self, (place, link, thread): (ThreadPlace, usize, ObjectId)) {
        debug_assert!(place.is_user() && link < MAX_WAIT);
        let id = encode(place.index(), link);
        let cell = super::wait_link_cell(place.index(), link);
        self.append_node::<false>((id, cell), (place, thread));
    }

    fn append_node<const ALLOW_KERNEL: bool>(
        &mut self,
        (id, cell): (u16, &'static UnsafeCell<WaitLink>),
        (place, thread): (ThreadPlace, ObjectId),
    ) {
        // SAFETY: caller holds this list's owning lock; `id` belongs exclusively to this wait.
        unsafe {
            let node = &mut *cell.get();
            assert!(!node.linked, "wait link is already in a WaitList");
            *node = WaitLink {
                prev: self.tail,
                next: NONE_LINK,
                linked: true,
                place,
                thread,
            };
        }
        if self.tail == NONE_LINK {
            self.head = id;
        } else {
            // SAFETY: `self.tail` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell::<ALLOW_KERNEL>(self.tail).get()).next = id };
        }
        self.tail = id;
        self.len += 1;
    }

    /// Appends `place` if not already linked in this list (preserves FIFO position on re-check).
    pub(crate) fn push_back_once(&mut self, place: ThreadPlace, tag: ObjectId) {
        let (id, cell) = single_node(place);
        // SAFETY: caller holds this list's owning lock; `id` belongs to `place`.
        let node = unsafe { *cell.get() };
        if node.linked {
            assert_eq!(
                (node.place, node.thread),
                (place, tag),
                "the wait link belongs to another wait"
            );
            return;
        }
        self.append_node::<true>((id, cell), (place, tag));
    }

    pub(crate) const fn head_link(&self) -> Option<u16> {
        if self.head == NONE_LINK {
            None
        } else {
            Some(self.head)
        }
    }

    pub(crate) fn entry(&self, id: u16) -> (ThreadPlace, ObjectId, Option<u16>) {
        // SAFETY: caller holds this list's owning lock and `id` came from walking it.
        let node = unsafe { *link_cell::<false>(id).get() };
        debug_assert!(node.linked, "unlinked node in WaitList");
        let next = (node.next != NONE_LINK).then_some(node.next);
        (node.place, node.thread, next)
    }

    pub(crate) fn for_each(&self, mut visit: impl FnMut(ThreadPlace, ObjectId)) {
        let mut cursor = self.head_link();
        while let Some(id) = cursor {
            let (place, thread, next) = self.entry(id);
            visit(place, thread);
            cursor = next;
        }
    }

    /// Unlinks `id`, which must currently be linked in this list under its owning lock.
    pub(crate) fn unlink_id(&mut self, id: u16) -> ThreadPlace {
        self.unlink_node::<false>(id)
    }

    fn unlink_node<const ALLOW_KERNEL: bool>(&mut self, id: u16) -> ThreadPlace {
        let cell = link_cell::<ALLOW_KERNEL>(id);
        // SAFETY: caller holds this list's owning lock and `id` is linked in this list.
        let node = unsafe { *cell.get() };
        debug_assert!(node.linked && self.len > 0);
        if node.prev == NONE_LINK {
            debug_assert_eq!(self.head, id, "wait link belongs to another WaitList");
            self.head = node.next;
        } else {
            // SAFETY: `node.prev` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell::<ALLOW_KERNEL>(node.prev).get()).next = node.next };
        }
        if node.next == NONE_LINK {
            debug_assert_eq!(self.tail, id, "wait link belongs to another WaitList");
            self.tail = node.prev;
        } else {
            // SAFETY: `node.next` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell::<ALLOW_KERNEL>(node.next).get()).prev = node.prev };
        }
        self.len -= 1;
        // SAFETY: `cell` is unlinked under the list's owning lock.
        unsafe { *cell.get() = WaitLink::EMPTY };
        node.place
    }

    /// Removes `place`'s `link` node if a wake or teardown has not already unlinked it.
    pub(crate) fn remove(&mut self, place: ThreadPlace, link: usize) {
        if !place.is_user() {
            return;
        }
        debug_assert!(link < MAX_WAIT);
        let id = encode(place.index(), link);
        // SAFETY: caller holds this list's owning lock; `link` is never reused before withdraw.
        let node = unsafe { *super::wait_link_cell(place.index(), link).get() };
        if !node.linked {
            return;
        }
        debug_assert_eq!(node.place, place);
        let _ = self.unlink_id(id);
    }

    /// Removes `place`'s single-slot node (user or kernel thread) if still linked.
    pub(crate) fn remove_single(&mut self, place: ThreadPlace) {
        let (id, cell) = single_node(place);
        // SAFETY: caller holds this list's owning lock; `id` belongs to `place`.
        let node = unsafe { *cell.get() };
        if !node.linked {
            return;
        }
        debug_assert_eq!(node.place, place);
        let _ = self.unlink_node::<true>(id);
    }

    /// Pops and unlinks the front waiter, returning its `(place, tag)`.
    pub(crate) fn pop_front(&mut self) -> Option<(ThreadPlace, ObjectId)> {
        let id = self.head_link()?;
        // SAFETY: caller holds this list's owning lock and `id` is the head of this list.
        let node = unsafe { *link_cell::<true>(id).get() };
        let _ = self.unlink_node::<true>(id);
        Some((node.place, node.thread))
    }

    /// Pops and unlinks up to `out.len()` waiters from the head.
    pub(crate) fn pop_batch(&mut self, out: &mut [ThreadPlace]) -> usize {
        let mut count = 0;
        for dst in out.iter_mut() {
            let Some(id) = self.head_link() else {
                break;
            };
            *dst = self.unlink_id(id);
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

fn single_node(place: ThreadPlace) -> (u16, &'static UnsafeCell<WaitLink>) {
    if place == ThreadPlace::KERNEL {
        (KERNEL_LINK, super::kernel_wait_link_cell())
    } else {
        debug_assert!(place.is_user());
        (
            encode(place.index(), 0),
            super::wait_link_cell(place.index(), 0),
        )
    }
}

#[inline(always)]
fn link_cell<const ALLOW_KERNEL: bool>(id: u16) -> &'static UnsafeCell<WaitLink> {
    if ALLOW_KERNEL && id == KERNEL_LINK {
        return super::kernel_wait_link_cell();
    }
    let raw = usize::from(id);
    super::wait_link_cell(raw >> LINK_SHIFT, raw & LINK_MASK)
}
