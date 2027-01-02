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
const KERNEL_CURSOR_LINK: u16 = u16::MAX - 2;
const KERNEL_LINK: u16 = u16::MAX - 1;
const NONE_LINK: u16 = u16::MAX;
const _: () = assert!(MAX_WAIT <= (1 << LINK_SHIFT));
const _: () = assert!((1024usize << LINK_SHIFT) < KERNEL_CURSOR_LINK as usize);

/// Prepaid intrusive link owned by one registration slot of a [`super::ThreadSlot`].
/// A linked node with `place == ThreadPlace::NONE` is a multi-part walk marker
/// whose `thread` field names the list's owning object.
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

    pub(crate) fn cursor_id(place: ThreadPlace) -> u16 {
        if place == ThreadPlace::KERNEL {
            return KERNEL_CURSOR_LINK;
        }
        debug_assert!(place.is_user());
        encode(place.index(), 0)
    }

    /// Appends `place`'s `link` node to the tail under the owner's lock.
    pub(crate) fn push_back(&mut self, (place, link, thread): (ThreadPlace, usize, ObjectId)) {
        debug_assert!(place.is_user() && link < MAX_WAIT);
        let id = encode(place.index(), link);
        let cell = super::wait_link_cell(place.index(), link);
        self.append_node((id, cell), (place, thread));
    }

    fn append_node(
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
            unsafe { (*link_cell(self.tail).get()).next = id };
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
        self.append_node((id, cell), (place, tag));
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
        let node = unsafe { *link_cell(id).get() };
        debug_assert!(node.linked, "unlinked node in WaitList");
        let next = (node.next != NONE_LINK).then_some(node.next);
        (node.place, node.thread, next)
    }

    /// Inserts a multi-part walk marker before `before` without changing `len`.
    #[cold]
    #[inline(never)]
    pub(crate) fn insert_cursor_before(
        &mut self,
        (cursor_id, before): (u16, u16),
        owner: ObjectId,
    ) {
        // SAFETY: caller holds this list's owning lock and `before` is linked in it.
        let prev = unsafe {
            let target = &mut *link_cell(before).get();
            debug_assert!(target.linked);
            core::mem::replace(&mut target.prev, cursor_id)
        };
        // SAFETY: caller holds this list's owning lock and owns `cursor_id`.
        unsafe {
            let node = &mut *link_cell(cursor_id).get();
            assert!(!node.linked, "walk marker link is already in a WaitList");
            *node = WaitLink {
                prev,
                next: before,
                linked: true,
                place: ThreadPlace::NONE,
                thread: owner,
            };
        }
        if prev == NONE_LINK {
            debug_assert_eq!(self.head, before);
            self.head = cursor_id;
        } else {
            // SAFETY: `prev` belongs to this `WaitList` under the same lock.
            unsafe { (*link_cell(prev).get()).next = cursor_id };
        }
    }

    /// Unlinks `cursor_id` if still linked as a marker for `owner`, returning its successor.
    #[cold]
    #[inline(never)]
    pub(crate) fn take_cursor(&mut self, cursor_id: u16, owner: ObjectId) -> Option<u16> {
        // SAFETY: caller holds this list's owning lock and owns `cursor_id`.
        let node = unsafe { *link_cell(cursor_id).get() };
        if !node.linked {
            return None;
        }
        assert!(
            node.place == ThreadPlace::NONE && node.thread == owner,
            "walk marker belongs to another wait or list"
        );
        let next = (node.next != NONE_LINK).then_some(node.next);
        let _ = self.unlink_id(cursor_id);
        next
    }

    pub(crate) fn for_each(&self, mut visit: impl FnMut(ThreadPlace, ObjectId)) {
        let mut cursor = self.head_link();
        while let Some(id) = cursor {
            let (place, thread, next) = self.entry(id);
            if place != ThreadPlace::NONE {
                visit(place, thread);
            }
            cursor = next;
        }
    }

    /// Unlinks `id`, which must currently be linked in this list under its owning lock.
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub(crate) fn unlink_id(&mut self, id: u16) -> ThreadPlace {
        let cell = link_cell(id);
        // SAFETY: caller holds this list's owning lock and `id` is linked in this list.
        let node = unsafe { *cell.get() };
        debug_assert!(node.linked);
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
        if node.place != ThreadPlace::NONE {
            debug_assert!(self.len > 0);
            self.len -= 1;
        }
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
        let _ = self.unlink_id(id);
    }

    /// Pops and unlinks the front waiter, returning its `(place, tag)`.
    pub(crate) fn pop_front(&mut self) -> Option<(ThreadPlace, ObjectId)> {
        while self.head != NONE_LINK {
            let id = self.head;
            let cell = link_cell(id);
            // SAFETY: caller holds this list's owning lock and `id` is `self.head`.
            let node = unsafe { *cell.get() };
            debug_assert!(node.linked && node.prev == NONE_LINK);
            self.head = node.next;
            if node.next == NONE_LINK {
                self.tail = NONE_LINK;
            } else {
                // SAFETY: `node.next` belongs to this `WaitList` under the same lock.
                unsafe { (*link_cell(node.next).get()).prev = NONE_LINK };
            }
            // SAFETY: `cell` is unlinked under this list's owning lock.
            unsafe { *cell.get() = WaitLink::EMPTY };
            if node.place != ThreadPlace::NONE {
                debug_assert!(self.len > 0);
                self.len -= 1;
                return Some((node.place, node.thread));
            }
        }
        None
    }

    /// Drains all waiters and markers in fixed-size batches under the list's owning lock.
    #[inline(never)]
    pub(crate) fn drain_batches(&mut self, mut deliver: impl FnMut(&[ThreadPlace])) {
        let mut cursor = core::mem::replace(&mut self.head, NONE_LINK);
        self.tail = NONE_LINK;
        self.len = 0;
        let mut batch = [ThreadPlace::NONE; 16];
        while cursor != NONE_LINK {
            let mut count = 0;
            while cursor != NONE_LINK
                && let Some(dst) = batch.get_mut(count)
            {
                let cell = link_cell(cursor);
                // SAFETY: caller holds this list's owning lock and detached the list above.
                let node = unsafe { *cell.get() };
                debug_assert!(node.linked);
                // SAFETY: node is unlinked under the list's owning lock before any wake runs.
                unsafe { *cell.get() = WaitLink::EMPTY };
                cursor = node.next;
                if node.place != ThreadPlace::NONE {
                    *dst = node.place;
                    count += 1;
                }
            }
            if let Some(slice) = batch.get(..count).filter(|slice| !slice.is_empty()) {
                deliver(slice);
            }
        }
    }

    /// Unlinks and wakes every waiter in this list in fixed-size batches.
    #[inline(never)]
    pub(crate) fn wake_all(&mut self) {
        self.drain_batches(super::wake_places);
    }

    /// Unlinks and wakes every unique waiter across `lists`, waking each user slot at
    /// most once under the lock that owns all of `lists`.
    #[inline(never)]
    pub(crate) fn wake_all_many(lists: &mut [&mut Self]) {
        const WORDS: usize = super::USER_THREADS / u64::BITS as usize;
        let mut seen = [0_u64; WORDS];
        let mut batch = [ThreadPlace::NONE; 16];
        let mut count = 0;

        for list in lists {
            let mut cursor = core::mem::replace(&mut list.head, NONE_LINK);
            list.tail = NONE_LINK;
            list.len = 0;
            while cursor != NONE_LINK {
                let cell = link_cell(cursor);
                // SAFETY: caller holds the owning lock of every list in `lists`.
                let node = unsafe { *cell.get() };
                debug_assert!(node.linked);
                // SAFETY: node is unlinked under its owning lock before any wake runs.
                unsafe { *cell.get() = WaitLink::EMPTY };
                cursor = node.next;
                if !node.place.is_user() {
                    continue;
                }
                let index = node.place.index();
                let bit = 1_u64 << (index & 63);
                if let Some(word) = seen.get_mut(index >> 6) {
                    if *word & bit != 0 {
                        continue;
                    }
                    *word |= bit;
                }
                if let Some(dst) = batch.get_mut(count) {
                    *dst = node.place;
                    count += 1;
                }
                if count == batch.len() {
                    super::wake_places(&batch);
                    count = 0;
                }
            }
        }

        if let Some(slice) = batch.get(..count).filter(|slice| !slice.is_empty()) {
            super::wake_places(slice);
        }
    }
}

impl Drop for WaitList {
    fn drop(&mut self) {
        assert!(
            self.head == NONE_LINK && self.tail == NONE_LINK && self.len == 0,
            "WaitList dropped with linked waiters"
        );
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

#[cold]
#[inline(never)]
fn special_link_cell(id: u16) -> &'static UnsafeCell<WaitLink> {
    if id == KERNEL_LINK {
        super::kernel_wait_link_cell()
    } else {
        super::kernel_walk_cursor_cell()
    }
}

#[inline(always)]
fn link_cell(id: u16) -> &'static UnsafeCell<WaitLink> {
    if id >= KERNEL_CURSOR_LINK {
        return special_link_cell(id);
    }
    let raw = usize::from(id);
    super::wait_link_cell(raw >> LINK_SHIFT, raw & LINK_MASK)
}
