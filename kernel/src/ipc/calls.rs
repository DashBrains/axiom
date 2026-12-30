//! Endpoint reply IDs and the resources owned by a calling thread.

use abi::channel::{FOREVER, MESSAGE_HANDLES};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use alloc::{boxed::Box, vec::Vec};
use handle_table::Access;
use object_arena::ObjectId;

use super::{Interest, Payload, Transfer, endpoint, endpoint_mut};
use crate::objects::{HandleRef, ObjectArena, ProcessHandles};
use crate::scheduler::{self, clock};

/// Allocates one value and keeps a thin pointer to it.
pub(crate) fn allocate_one<T>(value: T) -> Result<Box<[T; 1]>, AxiomError> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(1)
        .map_err(|_| AxiomError::OutOfMemory)?;
    values.push(value);
    let Ok(single) = Box::<[T; 1]>::try_from(values.into_boxed_slice()) else {
        panic!("single-value allocation changed length");
    };
    Ok(single)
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
    pub(crate) fn allocate() -> Result<Box<[Self; 1]>, AxiomError> {
        allocate_one(Self {
            next: FIRST_ID,
            occupied: [None; MAX_CALLS],
        })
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

    #[cfg(feature = "test-msg-call")]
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

/// The thread owns this object after the request commits. Its endpoint
/// reference keeps the cycle counts valid if its handle is closed or moved.
pub(crate) struct Call {
    pub caller: ObjectId,
    pub handle: Handle,
    pub end: ObjectId,
    pub peer: ObjectId,
    pub deadline: u64,
    pub id: u16,
    pub original: [u8; 2],
    pub payload: Payload,
    pub slots: [Option<Handle>; MESSAGE_HANDLES],
    pub capacity: usize,
    pub phase: Phase,
}

impl Call {
    pub(crate) fn expired(&self) -> bool {
        self.expired_at(clock::ticks())
    }

    pub(crate) fn expired_at(&self, now: u64) -> bool {
        self.deadline != FOREVER && now >= self.deadline
    }

    pub(crate) fn handle_live(&self, handles: &ProcessHandles) -> bool {
        let access = Access::new(ObjectKind::Channel, Rights::READ);
        handles.get(self.handle, access) == Ok(self.end)
    }

    pub(crate) fn peer_open(&self, arena: &ObjectArena) -> bool {
        endpoint(arena, self.peer).is_some_and(|end| end.has_reader() && end.has_writer())
    }

    pub(crate) fn references(&self) -> impl Iterator<Item = HandleRef> {
        let handles = match &self.phase {
            Phase::Arrived(reply) => reply.handles(),
            Phase::Waiting | Phase::Failed | Phase::Delivered => &[],
        };
        core::iter::once(HandleRef::new(self.end, Rights::NONE))
            .chain(handles.iter().map(|transfer| transfer.reference()))
    }
}

pub(crate) fn get(arena: &ObjectArena, thread: ObjectId) -> &Call {
    let Some(call) = arena
        .get(thread)
        .ok()
        .and_then(|object| object.as_thread().ok())
        .and_then(|thread| thread.call.as_deref())
        .map(|[call]| call)
    else {
        panic!("thread lost its committed call");
    };
    call
}

pub(crate) fn get_mut(arena: &mut ObjectArena, thread: ObjectId) -> &mut Call {
    let Some(call) = arena
        .get_mut(thread)
        .ok()
        .and_then(|object| object.as_thread_mut().ok())
        .and_then(|thread| thread.call.as_deref_mut())
        .map(|[call]| call)
    else {
        panic!("thread lost its committed call");
    };
    call
}

fn withdraw(arena: &mut ObjectArena, (peer, slot): (ObjectId, usize)) {
    if let Some(end) = endpoint_mut(arena, peer) {
        end.remove_waiter(Interest::CallPeer, slot);
    }
}

/// Takes all call ownership at normal completion or process teardown.
/// The returned owner frees payload and references after OBJECTS is dropped.
pub(crate) fn take(
    arena: &mut ObjectArena,
    thread_id: ObjectId,
    handles: &mut ProcessHandles,
) -> Option<Box<[Call; 1]>> {
    let thread = arena.get_mut(thread_id).ok()?.as_thread_mut().ok()?;
    let slot = thread.kernel_stack;
    let mut owner = thread.call.take()?;
    let [call] = owner.as_mut();
    withdraw(arena, (call.peer, slot));

    match &call.phase {
        Phase::Waiting => {
            if let Some(entries) =
                endpoint_mut(arena, call.end).and_then(super::Endpoint::calls_mut)
            {
                entries.abandon(call.id, thread_id);
            }
        }
        Phase::Arrived(reply) => leave_reply(arena, call.end, reply),
        Phase::Failed | Phase::Delivered => {}
    }
    for token in call.slots.iter_mut().filter_map(Option::take) {
        handles.cancel_reserved(token);
    }
    Some(owner)
}

pub(crate) fn leave_reply(arena: &mut ObjectArena, end: ObjectId, reply: &Reply) {
    let mut count = 0;
    for transfer in reply.handles() {
        if let Some(carried) = endpoint_mut(arena, transfer.id) {
            carried.leave_queue();
            count += 1;
        }
    }
    if let Some(end) = endpoint_mut(arena, end) {
        end.remove_holds(count);
    }
}

pub(crate) fn wake(arena: &ObjectArena, thread: ObjectId) {
    let Some(thread) = arena
        .get(thread)
        .ok()
        .and_then(|object| object.as_thread().ok())
    else {
        panic!("committed reply lost its thread");
    };
    scheduler::wake_message_waiters(1 << thread.kernel_stack);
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
