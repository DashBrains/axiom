//! Endpoint reply IDs and the charged records of active calls.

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
use crate::memory::heap::Growth;
use crate::objects::jobs::{IpcCharge, IpcRecord};
use crate::objects::{HandleRef, HandleState, ObjectArena, ProcessLocal};
use crate::scheduler::{ThreadPlace, WaitList, clock};
use crate::synchronization::LockGuard;

/// Allocates one value and keeps a thin pointer to it.
pub(crate) fn allocate_one<T>(value: T) -> Result<Box<[T; 1]>, AxiomError> {
    Ok(Box::write(crate::memory::heap::allocate_uninit()?, [value]))
}

pub(crate) const MAX_CALLS: usize = 16;
pub(crate) const FIRST_ID: u16 = 0x8000;

struct Entry {
    id: u16,
    call: Option<CallLink>,
}

pub(crate) struct Entries {
    next: u16,
    occupied: [Option<Entry>; MAX_CALLS],
}

impl Entries {
    pub(crate) fn allocate(
        charge: IpcCharge,
        growth: Growth,
    ) -> Result<IpcRecord<Self>, AxiomError> {
        IpcRecord::allocate(
            Self {
                next: FIRST_ID,
                occupied: [const { None }; MAX_CALLS],
            },
            charge,
            growth,
        )
    }

    pub(crate) fn is_full(&self) -> bool {
        self.occupied.iter().all(Option::is_some)
    }

    fn register(&mut self, link: CallLink) -> u16 {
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
            call: Some(link),
        });
        id
    }

    fn link(&self, id: u16) -> Option<&CallLink> {
        self.occupied
            .iter()
            .flatten()
            .find(|entry| entry.id == id)?
            .call
            .as_ref()
    }

    fn remove(&mut self, id: u16) {
        if let Some(slot) = self
            .occupied
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|entry| entry.id == id))
        {
            *slot = None;
        }
    }

    fn abandon(&mut self, id: u16, link: &CallLink) {
        if let Some(entry) = self
            .occupied
            .iter_mut()
            .flatten()
            .find(|entry| entry.id == id && entry.call.as_ref() == Some(link))
        {
            entry.call = None;
        }
    }

    #[cfg(any(feature = "test-msg-call", feature = "test-stop"))]
    pub(crate) fn count(&self) -> usize {
        self.occupied.iter().flatten().count()
    }

    #[cfg(feature = "test-stop")]
    pub(crate) fn has_route(&self, id: u16) -> bool {
        self.link(id).is_some()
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

/// A reply ID borrows this address from the process registration.
#[derive(PartialEq, Eq)]
struct CallLink(NonNull<Backing>);

// SAFETY: moving the address grants no access. A live record is borrowed
// through its owner or through the live link protected by Pair.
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
/// caller's Process registration. Pair protects the live ID route and is the
/// only guard that opens the cell. A mutable view borrows the guard exclusively.
/// The owner withdraws the route under Pair before taking the registration.
/// No borrow remains when cleanup frees the backing and refunds its charge.
struct Backing {
    control: Control,
    side: Side,
    place: ThreadPlace,
    call: UnsafeCell<Call>,
}

impl Active {
    pub(crate) const BYTES: usize = size_of::<Backing>();

    /// The charge comes before the call, so a refusal frees the reply buffer
    /// before it gives its bytes back.
    pub(crate) fn allocate(
        end: &PairOwner,
        (charge, growth): (IpcCharge, Growth),
        (handle, place, call): (Handle, ThreadPlace, Call),
    ) -> Result<Self, AxiomError> {
        let record = growth.allocate_layout(Layout::new::<Backing>())?.cast();
        // SAFETY: this uniquely owned allocation has Backing's layout.
        unsafe {
            record.write(Backing {
                control: Arc::clone(&end.control),
                side: end.side,
                place,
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

    pub(crate) fn lock(&self) -> Guard<'_> {
        self.backing().lock()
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
    pub(crate) fn watched(&self) -> bool {
        self.pair.end(self.record.side).watched || self.pair.end(self.record.side.other()).watched
    }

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
            "a call round released Pair before commit"
        );
    }

    pub(crate) fn deliver(&mut self) -> Reply {
        let Phase::Arrived(reply) = core::mem::replace(&mut self.phase, Phase::Delivered) else {
            panic!("delivered reply disappeared");
        };
        self.pair
            .end_mut(self.record.side)
            .remove_holds(count_endpoints(reply.handles()));
        reply
    }
}

pub(crate) fn publish(
    pair: &mut LockedEnd<'_>,
    (active, entries): (&mut Active, Option<IpcRecord<Entries>>),
) -> u16 {
    assert!(!active.linked, "call already published");
    let table = &mut pair.here_mut().calls;
    if let Some(entries) = entries {
        assert!(table.is_none(), "endpoint already has call IDs");
        *table = Some(entries);
    }
    let [ids] = table
        .as_deref_mut()
        .unwrap_or_else(|| panic!("call IDs not staged"));
    let id = ids.register(CallLink(active.link.0));
    active.backing().write_in(pair.side, pair).id = id;
    active.linked = true;
    id
}

fn reply_link(pair: &LockedEnd<'_>, id: u16) -> Option<NonNull<Backing>> {
    let [entries] = pair.peer().calls.as_deref()?;
    Some(entries.link(id)?.0)
}

pub(crate) fn reply_in<'a>(pair: &'a LockedEnd<'_>, id: u16) -> Option<&'a Call> {
    let link = reply_link(pair, id)?;
    // SAFETY: the matching Pair keeps the ID route and its backing live.
    Some(unsafe { link.as_ref() }.read_in(pair, pair.side.other()))
}

pub(crate) fn reply_mut_in<'a>(pair: &'a mut LockedEnd<'_>, id: u16) -> &'a mut Call {
    let link = reply_link(pair, id).unwrap_or_else(|| panic!("reply route disappeared"));
    // SAFETY: the matching Pair keeps the ID route and its backing live.
    unsafe { link.as_ref() }.write_in(pair.side.other(), pair)
}

/// Publishes an arrival or failure before removing the route.
pub(crate) fn receive(pair: &mut LockedEnd<'_>, id: u16, phase: Phase) -> Option<ThreadPlace> {
    let place = reply_link(pair, id).map(|link| {
        // SAFETY: the route and its backing are live under Pair until this removal.
        unsafe { link.as_ref() }.place
    });
    if place.is_some() {
        reply_mut_in(pair, id).phase = phase;
    }
    if let Some([entries]) = pair.peer_mut().calls.as_deref_mut() {
        entries.remove(id);
    }
    place
}

/// Revokes the binding of every call on the removed handle while Process
/// still protects the caller's table and the calls of its threads.
pub(crate) fn revoke(pair: &mut LockedEnd<'_>, (local, handle): (&ProcessLocal, Handle)) {
    for active in local.active_calls() {
        if active.handle == handle {
            active.backing().write_in(pair.side, pair).revoked = true;
        }
    }
}

pub(crate) struct DetachedCall {
    owner: Active,
    #[cfg(feature = "job-recount")]
    _activity: super::recount::Detached,
}

impl DetachedCall {
    pub(crate) const fn handle(&self) -> Handle {
        self.owner.handle
    }
}

/// Detaches the owner under Process and Pair, leaving an ID with no live
/// route when a reply is still due. The caller frees the detached backing.
pub(crate) fn take(
    state: &mut HandleState,
    (member, references): (
        (crate::objects::MemberIndex, ObjectId),
        &mut [Option<HandleRef>; 1 + MESSAGE_HANDLES],
    ),
) -> Option<DetachedCall> {
    let slot = state
        .local
        .reply_cleanup_at(member)
        .unwrap_or_else(|| panic!("a call lost its process membership"));
    let active = &slot.as_ref()?.call;
    {
        let mut call = active.lock();
        let side = call.record.side;
        match &call.phase {
            Phase::Waiting => {
                let id = call.id;
                if let Some([entries]) = call.pair.end_mut(side).calls.as_deref_mut() {
                    entries.abandon(id, &active.link);
                    debug_assert!(entries.link(id).is_none(), "call route still linked");
                }
            }
            Phase::Arrived(reply) => {
                let count = count_endpoints(reply.handles());
                call.pair.end_mut(side).remove_holds(count);
            }
            Phase::Failed | Phase::Delivered => {}
        }
        for (place, reference) in references.iter_mut().zip(call.references()) {
            *place = Some(reference);
        }
    }
    let mut cleanup = slot
        .take()
        .unwrap_or_else(|| panic!("call cleanup disappeared"));
    cleanup.call.linked = false;
    for token in cleanup.slots.into_iter().flatten() {
        state.handles.cancel_reserved(token);
    }
    Some(DetachedCall {
        owner: cleanup.call,
        #[cfg(feature = "job-recount")]
        _activity: super::recount::Detached::new(),
    })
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

#[cfg(feature = "test-msg-call")]
static ARRIVAL_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(FOREVER);

#[cfg(feature = "test-msg-call")]
pub(crate) fn next_arrival_at(tick: u64) {
    ARRIVAL_TICK.store(tick, core::sync::atomic::Ordering::Relaxed);
}

// A local refusal can replay the same test timestamp globally.
pub(crate) fn peek_arrival_ticks() -> u64 {
    #[cfg(feature = "test-msg-call")]
    {
        let tick = ARRIVAL_TICK.load(core::sync::atomic::Ordering::Relaxed);
        if tick != FOREVER {
            return tick;
        }
    }
    clock::ticks()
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
