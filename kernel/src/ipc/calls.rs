//! Endpoint reply IDs and the resources owned by a calling thread.

use abi::channel::{FOREVER, MESSAGE_HANDLES};
use abi::{AxiomError, Handle, Rights};
use alloc::alloc::{Layout, dealloc};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;
use object_arena::ObjectId;

use super::pair::{Control, Pair, Side};
use super::{LockedEnd, PairOwner, Transfer, count_endpoints, endpoint_mut};
use crate::objects::jobs::{IpcCharge, IpcRecord};
use crate::objects::{HandleRef, HandleState, ObjectArena, ProcessLocal};
use crate::process;
use crate::scheduler::{self, WaitList, clock};
use crate::synchronization::LockGuard;

/// Allocates one value and keeps a thin pointer to it.
pub(crate) fn allocate_one<T>(value: T) -> Result<Box<[T; 1]>, AxiomError> {
    Ok(Box::write(crate::memory::heap::allocate_uninit()?, [value]))
}

pub(crate) const MAX_CALLS: usize = 16;
pub(crate) const FIRST_ID: u16 = 0x8000;

#[derive(Clone, Copy)]
struct Entry {
    id: u16,
    thread: Option<ObjectId>,
}

pub(crate) struct Entries {
    next: u16,
    occupied: [Option<Entry>; MAX_CALLS],
}

impl Entries {
    pub(crate) fn allocate(charge: IpcCharge) -> Result<IpcRecord<Self>, AxiomError> {
        IpcRecord::allocate(
            Self {
                next: FIRST_ID,
                occupied: [None; MAX_CALLS],
            },
            charge,
        )
    }

    pub(crate) fn is_full(&self) -> bool {
        self.occupied.iter().all(Option::is_some)
    }

    pub(crate) fn register(&mut self, thread: ObjectId) -> u16 {
        // A free entry means at most 15 IDs can be skipped.
        let id = loop {
            let id = self.next;
            self.next = self.next.wrapping_add(1) | FIRST_ID;
            if self.occupied.iter().flatten().all(|entry| entry.id != id) {
                break id;
            }
        };
        let Some(slot) = self.occupied.iter_mut().find(|slot| slot.is_none()) else {
            panic!("validated call entry did not fit");
        };
        *slot = Some(Entry {
            id,
            thread: Some(thread),
        });
        id
    }

    pub(crate) fn thread(&self, id: u16) -> Option<ObjectId> {
        self.occupied
            .iter()
            .flatten()
            .find(|entry| entry.id == id)?
            .thread
    }

    pub(crate) fn remove(&mut self, id: u16) {
        if let Some(slot) = self
            .occupied
            .iter_mut()
            .find(|slot| slot.is_some_and(|entry| entry.id == id))
        {
            *slot = None;
        }
    }

    fn abandon(&mut self, id: u16, thread: ObjectId) {
        if let Some(entry) = self
            .occupied
            .iter_mut()
            .flatten()
            .find(|entry| entry.id == id && entry.thread == Some(thread))
        {
            entry.thread = None;
        }
    }

    #[cfg(any(feature = "test-msg-call", feature = "test-stop"))]
    pub(crate) fn count(&self) -> usize {
        self.occupied.iter().flatten().count()
    }

    #[cfg(feature = "test-msg-call")]
    pub(crate) fn set_next(&mut self, next: u16) {
        assert!(next >= FIRST_ID);
        self.next = next;
    }
}

pub(crate) enum Phase {
    Waiting,
    Arrived(Reply),
    Failed,
    Delivered,
}

pub(crate) struct Reply {
    pub len: usize,
    pub count: usize,
    pub label: u64,
    pub transfers: [Transfer; MESSAGE_HANDLES],
}

impl Reply {
    pub(crate) fn handles(&self) -> &[Transfer] {
        let Some(handles) = self.transfers.get(..self.count) else {
            panic!("reply exceeds the handle limit");
        };
        handles
    }
}

/// The process owns this call record after the request commits. Its endpoint
/// reference keeps the cycle counts valid if its handle is closed or moved.
pub(crate) struct Call {
    /// Set under the pair when the exact handle leaves the caller's table.
    pub revoked: bool,
    pub end: ObjectId,
    pub peer: ObjectId,
    pub deadline: u64,
    pub id: u16,
    pub original: [u8; 2],
    pub payload: Vec<u8>,
    pub capacity: usize,
    pub phase: Phase,
}

impl Call {
    pub(crate) fn expired(&self) -> bool {
        expired(self.deadline)
    }

    pub(crate) fn expired_at(&self, now: u64) -> bool {
        deadline_passed(self.deadline, now)
    }

    fn references(&self) -> impl Iterator<Item = HandleRef> {
        let handles = match &self.phase {
            Phase::Arrived(reply) => reply.handles(),
            Phase::Waiting | Phase::Failed | Phase::Delivered => &[],
        };
        core::iter::once(HandleRef::new(self.end, Rights::NONE))
            .chain(handles.iter().map(|transfer| transfer.queued_reference()))
    }
}

pub(crate) fn expired(deadline: u64) -> bool {
    deadline_passed(deadline, clock::ticks())
}

fn deadline_passed(deadline: u64, now: u64) -> bool {
    deadline != FOREVER && now >= deadline
}

/// The thread's global lookup link. The process registration owns the record.
#[derive(PartialEq, Eq)]
pub(crate) struct CallLink(NonNull<Backing>);

// SAFETY: moving the address grants no access. A live record is borrowed
// through its owner or through the thread link protected by OBJECTS.
unsafe impl Send for CallLink {}

/// Owns the stable allocation and returns its charge after the storage is freed.
pub(crate) struct Active {
    link: CallLink,
    _charge: IpcCharge,
    handle: Handle,
    linked: bool,
}

/// # Safety invariant
///
/// The draft owns the allocation until commit moves its owner into the
/// caller's Process registration. OBJECTS protects the thread link and Pair
/// protects the ID route. A bare link grants no access. Only a guard for this
/// record's Pair opens the cell, and mutable access borrows that guard mutably.
/// Cleanup clears the route and thread link before taking the owner. The owner
/// drops after the borrowing guards end and before the retained end is released.
struct Backing {
    control: Control,
    side: Side,
    call: UnsafeCell<Call>,
}

impl Active {
    pub(crate) const BYTES: usize = size_of::<Backing>();

    pub(crate) fn allocate(
        end: &PairOwner,
        (handle, call): (Handle, Call),
        charge: IpcCharge,
    ) -> Result<Self, AxiomError> {
        let record = crate::memory::heap::allocate_layout(Layout::new::<Backing>())?.cast();
        // SAFETY: this uniquely owned allocation has Backing's layout.
        unsafe {
            record.write(Backing {
                control: Arc::clone(&end.control),
                side: end.side,
                call: UnsafeCell::new(call),
            });
        }
        Ok(Self {
            link: CallLink(record),
            _charge: charge,
            handle,
            linked: false,
        })
    }

    fn backing(&self) -> &Backing {
        // SAFETY: borrowing the owner keeps the initialized allocation alive.
        unsafe { self.link.0.as_ref() }
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn usage(&self) -> (usize, usize) {
        (Self::BYTES, self.backing().lock().payload.capacity())
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        assert!(!self.linked, "freed a linked call record");
        // SAFETY: the owner is unique and no route or borrower remains.
        unsafe { self.link.0.drop_in_place() };
        // SAFETY: the value was dropped and its storage has the allocation layout.
        unsafe { dealloc(self.link.0.cast().as_ptr(), Layout::new::<Backing>()) };
    }
}

impl Backing {
    fn lock(&self) -> Guard<'_> {
        Guard {
            pair: self.control.lock(),
            record: self,
        }
    }

    fn check_pair(&self, pair: &LockedEnd<'_>, side: Side) {
        assert!(
            core::ptr::eq(Arc::as_ptr(&self.control), pair.control) && self.side == side,
            "call opened under the wrong pair"
        );
    }

    fn read_in<'a>(&'a self, pair: &'a LockedEnd<'_>, side: Side) -> &'a Call {
        self.check_pair(pair, side);
        // SAFETY: the matching ticket stays borrowed for this shared view.
        unsafe { &*self.call.get() }
    }

    fn write_in<'a>(&'a self, side: Side, pair: &'a mut LockedEnd<'_>) -> &'a mut Call {
        self.check_pair(pair, side);
        // SAFETY: the matching ticket is borrowed exclusively for this view.
        unsafe { &mut *self.call.get() }
    }
}

pub(crate) struct Guard<'a> {
    pair: LockGuard<'a, Pair>,
    record: &'a Backing,
}

impl Guard<'_> {
    pub(crate) fn peer_open(&self) -> bool {
        self.pair.end(self.record.side.other()).is_open()
    }

    pub(crate) fn peer_waiters(&mut self) -> &mut WaitList {
        self.pair
            .end_mut(self.record.side.other())
            .waiters(super::Interest::CallPeer)
    }
}

impl Deref for Guard<'_> {
    type Target = Call;

    fn deref(&self) -> &Call {
        // SAFETY: this guard holds the record's Pair for the borrow.
        unsafe { &*self.record.call.get() }
    }
}

impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Call {
        // SAFETY: this borrow has exclusive use of the record's Pair guard.
        unsafe { &mut *self.record.call.get() }
    }
}

impl Guard<'_> {
    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn ticket(&self) -> u64 {
        self.pair.ticket
    }

    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn check_commit(&self, ticket: u64) {
        assert_eq!(
            self.ticket(),
            ticket,
            "reply delivery released Pair before commit"
        );
    }

    pub(crate) fn deliver(&mut self) -> Reply {
        let Phase::Arrived(reply) = core::mem::replace(&mut self.phase, Phase::Delivered) else {
            panic!("delivered reply disappeared");
        };
        super::remove_holds(
            &mut self.pair.end_mut(self.record.side).carries,
            count_endpoints(reply.handles()),
        );
        reply
    }
}

pub(crate) fn publish(
    arena: &mut ObjectArena,
    (thread, pair): (ObjectId, &mut LockedEnd<'_>),
    (active, entries): (&mut Active, Option<IpcRecord<Entries>>),
) -> u16 {
    assert!(!active.linked, "call already published");
    let ids = &mut pair.here_mut().calls;
    if let Some(entries) = entries {
        assert!(ids.is_none(), "endpoint already has call IDs");
        *ids = Some(entries);
    }
    let Some(ids) = ids else {
        panic!("validated call IDs disappeared");
    };
    let [ids] = ids.as_mut();
    let id = ids.register(thread);
    active.backing().write_in(pair.side, pair).id = id;

    let Ok(thread) = process::thread_mut(arena, thread) else {
        panic!("committing call lost its thread");
    };
    assert!(thread.reply.is_none(), "thread already owns a reply");
    active.linked = true;
    thread.reply = Some(CallLink(active.link.0));
    id
}

fn linked(arena: &ObjectArena, thread: ObjectId) -> Option<&Backing> {
    let link = process::thread_ref(arena, thread).ok()?.reply.as_ref()?;
    // SAFETY: the arena hold keeps the published link and its owner alive.
    Some(unsafe { link.0.as_ref() })
}

pub(crate) fn reply_in<'a>(
    arena: &'a ObjectArena,
    thread: ObjectId,
    pair: &'a LockedEnd<'_>,
) -> &'a Call {
    linked(arena, thread)
        .unwrap_or_else(|| panic!("reply route lost its call"))
        .read_in(pair, pair.side.other())
}

pub(crate) fn reply_mut_in<'a>(
    arena: &'a ObjectArena,
    thread: ObjectId,
    pair: &'a mut LockedEnd<'_>,
) -> &'a mut Call {
    linked(arena, thread)
        .unwrap_or_else(|| panic!("reply route lost its call"))
        .write_in(pair.side.other(), pair)
}

pub(crate) fn receive(
    arena: &ObjectArena,
    pair: &mut LockedEnd<'_>,
    (id, recipient): (u16, Option<(ObjectId, Phase)>),
) {
    if let Some((thread, phase)) = recipient {
        reply_mut_in(arena, thread, pair).phase = phase;
    }
    let Some([entries]) = pair.peer_mut().calls.as_deref_mut() else {
        panic!("classified reply lost its call table");
    };
    entries.remove(id);
}

/// Revokes the binding of every call on the removed handle while OBJECTS
/// still protects the caller's table and the calls of its threads.
pub(crate) fn revoke(pair: &mut LockedEnd<'_>, (local, handle): (&ProcessLocal, Handle)) {
    for active in local.active_calls() {
        if active.handle == handle {
            active.backing().write_in(pair.side, pair).revoked = true;
        }
    }
}

pub(crate) fn get(arena: &ObjectArena, thread: ObjectId) -> Guard<'_> {
    get_if_active(arena, thread).unwrap_or_else(|| panic!("thread lost its committed call"))
}

pub(crate) fn get_if_active(arena: &ObjectArena, thread: ObjectId) -> Option<Guard<'_>> {
    Some(linked(arena, thread)?.lock())
}

/// Takes the call from its thread, whether it has a reply or not. A reply that
/// comes later finds an abandoned entry. The returned owner frees the payload,
/// and gives the references to release, after the hold of `OBJECTS`. The endpoints in a
/// reply count as queued until then.
pub(crate) fn take(
    arena: &mut ObjectArena,
    state: &mut HandleState,
    (thread_id, references): (ObjectId, &mut [Option<HandleRef>; 1 + MESSAGE_HANDLES]),
) -> Option<Active> {
    let slot = state.local.reply_cleanup(thread_id);
    let active = &slot.as_ref()?.call;
    let thread = process::thread_mut(arena, thread_id)
        .unwrap_or_else(|_| panic!("call cleanup lost its thread"));
    {
        let mut call = active.backing().lock();
        let side = call.record.side;
        match &call.phase {
            Phase::Waiting => {
                let id = call.id;
                if let Some(entries) = &mut call.pair.end_mut(side).calls {
                    let [entries] = entries.as_mut();
                    entries.abandon(id, thread_id);
                    debug_assert_ne!(
                        entries.thread(id),
                        Some(thread_id),
                        "call route still linked"
                    );
                }
            }
            Phase::Arrived(reply) => {
                let count = count_endpoints(reply.handles());
                if count != 0 {
                    super::remove_holds(&mut call.pair.end_mut(side).carries, count);
                }
            }
            Phase::Failed | Phase::Delivered => {}
        }
        for (place, reference) in references.iter_mut().zip(call.references()) {
            *place = Some(reference);
        }
        assert!(
            thread.reply.take().is_some_and(|link| link == active.link),
            "lost the call link"
        );
    }
    let mut cleanup = slot
        .take()
        .unwrap_or_else(|| panic!("call cleanup disappeared"));
    cleanup.call.linked = false;

    for token in cleanup.slots.into_iter().flatten() {
        state.handles.cancel_reserved(token);
    }
    Some(cleanup.call)
}

/// The endpoints in a reply that is delivered are in the table of the caller now.
pub(crate) fn leave_reply(arena: &mut ObjectArena, reply: &Reply) {
    for transfer in reply.handles() {
        if let Some(carried) = endpoint_mut(arena, transfer.id) {
            carried.leave_queue();
        }
    }
}

#[cfg(feature = "test-msg-call")]
pub(crate) fn replace_test_handle(
    local: &mut ProcessLocal,
    (thread, handle): (ObjectId, Handle),
    pair: &LockedEnd<'_>,
) {
    let cleanup = local
        .reply_cleanup(thread)
        .as_mut()
        .unwrap_or_else(|| panic!("the fixture needs a committed call"));
    cleanup.call.backing().check_pair(pair, pair.side);
    cleanup.call.handle = handle;
}

pub(crate) fn wake(arena: &ObjectArena, thread: ObjectId) {
    let Some(thread) = arena
        .get(thread)
        .ok()
        .and_then(|object| object.as_thread().ok())
    else {
        panic!("committed reply lost its thread");
    };
    scheduler::wake_place(thread.place);
}

#[cfg(feature = "test-msg-call")]
static ARRIVAL_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(FOREVER);

#[cfg(feature = "test-msg-call")]
pub(crate) fn next_arrival_at(tick: u64) {
    ARRIVAL_TICK.store(tick, core::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn arrival_ticks() -> u64 {
    #[cfg(feature = "test-msg-call")]
    {
        let tick = ARRIVAL_TICK.swap(FOREVER, core::sync::atomic::Ordering::Relaxed);
        if tick != FOREVER {
            return tick;
        }
    }
    clock::ticks()
}
