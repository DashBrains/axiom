//! Channels: connected pairs of endpoints that carry bounded messages of
//! bytes and handles between processes.
//!
//! - **Objects:** each endpoint is an arena object (`Object::Channel`) with
//!   the queue of messages sent *to* it. Its link to the other endpoint is
//!   a generation-checked id, not a reference: endpoints never keep each
//!   other alive, and a stale id means the peer is gone.
//! - **Handles in messages:** a queued message owns one arena reference per
//!   handle it carries (O1). Receiving moves those references into the
//!   receiver's table; destroying the endpoint releases them (O3).
//! - **Endpoints in messages:** an endpoint W may be sent into destination
//!   D's queue only if W is not D, W's own queue holds no endpoints
//!   (`holds == 0`), and D sits in no queue (`queued_in == 0`).
//!   Every new "queue holds endpoint" edge therefore points at an endpoint
//!   with no such edges of its own, so the edges never form a cycle (no
//!   endpoint keeps itself alive), and an endpoint in a queue never holds
//!   endpoints (nesting is one level deep, which bounds release chains).
//! - **Waiting:** a receiver watches its own queue and a sender watches
//!   the peer's queue. Enqueue, dequeue, and endpoint destruction wake the
//!   affected slots under `OBJECTS`.
//! - **Bounds:** at most [`QUEUE_MESSAGES`] messages of [`MAX_BYTES`]
//!   bytes and [`MAX_HANDLES`] handles per endpoint, allocated when the
//!   pair is created, so no send or receive allocates.

use abi::channel::{ENDPOINT_RIGHTS, MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable};
use message_queue::Queue;
use object_arena::{Arena, ObjectId};

use crate::objects::{
    self, OBJECT_CAPACITY, Object, PROCESS_HANDLES, arena_error, drop_reference, undo_insert,
};
use crate::process::usermode::KERNEL_STACK_SLOTS;
use crate::scheduler;

/// A handle carried in a message: the object, and the kind and rights the
/// receiver's handle will have.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Transfer {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub rights: Rights,
}

impl Default for Transfer {
    fn default() -> Self {
        Self {
            id: ObjectId::from_raw(0),
            kind: ObjectKind::Console,
            rights: Rights::NONE,
        }
    }
}

pub(crate) type MessageQueue = Queue<Transfer, MAX_BYTES, MAX_HANDLES>;
pub(crate) type Message = message_queue::Message<Transfer, MAX_BYTES, MAX_HANDLES>;

// A destroyed endpoint hands every queued handle to the release chain, which
// takes at most `PROCESS_HANDLES + 2` children per object.
const _: () = assert!(QUEUE_MESSAGES * MAX_HANDLES <= PROCESS_HANDLES + 2);
// Waiters are a bit mask of user thread slots.
const _: () = assert!(KERNEL_STACK_SLOTS <= u16::BITS as usize);

/// Which change a waiter watches on this queue.
#[derive(Clone, Copy)]
pub(crate) enum Interest {
    Message,
    Room,
}

/// One end of a channel.
pub(crate) struct Endpoint {
    /// The other end; stale once it is destroyed.
    peer: ObjectId,
    /// Messages sent to this end, oldest first.
    queue: MessageQueue,
    readers: u16,
    writers: u16,
    /// Endpoints carried by the messages in `queue`.
    holds: u16,
    /// Queued messages (anywhere) that carry this endpoint.
    queued_in: u16,
}

impl Endpoint {
    fn new(peer: ObjectId, queue: MessageQueue) -> Self {
        Self {
            peer,
            queue,
            readers: 0,
            writers: 0,
            holds: 0,
            queued_in: 0,
        }
    }

    pub(crate) const fn peer(&self) -> ObjectId {
        self.peer
    }

    pub(crate) fn queue(&self) -> &MessageQueue {
        &self.queue
    }

    pub(crate) fn queue_mut(&mut self) -> &mut MessageQueue {
        &mut self.queue
    }

    fn waiters(&mut self, interest: Interest) -> &mut u16 {
        match interest {
            Interest::Message => &mut self.readers,
            Interest::Room => &mut self.writers,
        }
    }

    /// Registers the running thread as a waiter.
    pub(crate) fn add_waiter(&mut self, interest: Interest, slot: usize) {
        if slot < KERNEL_STACK_SLOTS {
            *self.waiters(interest) |= 1 << slot;
        }
    }

    /// Withdraws a waiter that stopped waiting here.
    pub(crate) fn remove_waiter(&mut self, interest: Interest, slot: usize) {
        if slot < KERNEL_STACK_SLOTS {
            *self.waiters(interest) &= !(1 << slot);
        }
    }

    /// Whether a wait on this end would return now: a message is queued, or
    /// the peer is gone (which the caller checks).
    pub(crate) fn has_message(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(crate) const fn holds(&self) -> u16 {
        self.holds
    }

    pub(crate) const fn queued_in(&self) -> u16 {
        self.queued_in
    }

    /// Records `count` endpoints added to this end's queue.
    pub(crate) fn add_holds(&mut self, count: u16) {
        self.holds = self.holds.saturating_add(count);
    }

    /// Records `count` endpoints taken from this end's queue.
    pub(crate) fn remove_holds(&mut self, count: u16) {
        self.holds = self.holds.saturating_sub(count);
    }

    /// Records this endpoint entering a queue.
    pub(crate) fn enter_queue(&mut self) {
        self.queued_in = self.queued_in.saturating_add(1);
    }

    /// Records this endpoint leaving a queue.
    pub(crate) fn leave_queue(&mut self) {
        self.queued_in = self.queued_in.saturating_sub(1);
    }

    /// Wakes every waiter (each re-checks and re-registers if needed).
    pub(crate) fn wake(&mut self, interest: Interest) {
        scheduler::wake_message_waiters(core::mem::take(self.waiters(interest)));
    }
}

/// The endpoint `id` names, if it is a live one.
pub(crate) fn endpoint(arena: &Arena<Object, OBJECT_CAPACITY>, id: ObjectId) -> Option<&Endpoint> {
    arena.get(id).ok()?.as_channel().ok()
}

/// The endpoint `id` names, to change it, if it is a live one.
pub(crate) fn endpoint_mut(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
    id: ObjectId,
) -> Option<&mut Endpoint> {
    arena.get_mut(id).ok()?.as_channel_mut().ok()
}

/// Creates a connected pair in `arena`, one reference each. Fails with
/// nothing created.
pub(crate) fn create_pair(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
) -> Result<(ObjectId, ObjectId), AxiomError> {
    // The queues own heap memory, so they are made only if both ends fit.
    if !arena.has_free_slots(2) {
        return Err(AxiomError::OutOfMemory);
    }
    let queue = || MessageQueue::new(QUEUE_MESSAGES).map_err(|_| AxiomError::OutOfMemory);
    let (first_queue, second_queue) = (queue()?, queue()?);

    let first = arena
        .insert(Object::Channel(Endpoint::new(
            ObjectId::from_raw(0),
            first_queue,
        )))
        .map_err(arena_error)?;
    let second = match arena.insert(Object::Channel(Endpoint::new(first, second_queue))) {
        Ok(id) => id,
        Err(error) => {
            // Empty and never shared: dropping it here frees only memory.
            drop_reference(arena, first);
            return Err(arena_error(error));
        }
    };

    if let Some(endpoint) = endpoint_mut(arena, first) {
        endpoint.peer = second;
    }
    Ok((first, second))
}

/// Creates a connected pair and inserts both endpoints into `handles` with
/// the full endpoint rights. Fails with nothing created or inserted.
pub(crate) fn open_pair<const N: usize>(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
    handles: &mut HandleTable<ObjectId, N>,
) -> Result<(Handle, Handle), AxiomError> {
    let (first, second) = create_pair(arena)?;
    let access = Access::new(ObjectKind::Channel, ENDPOINT_RIGHTS);

    // Neither endpoint was ever shared: dropping them here frees only their
    // (empty) queues.
    let first_handle = match handles.insert(access, first) {
        Ok(handle) => handle,
        Err(error) => {
            drop_reference(arena, first);
            drop_reference(arena, second);
            return Err(error);
        }
    };
    match handles.insert(access, second) {
        Ok(second_handle) => Ok((first_handle, second_handle)),
        Err(error) => {
            undo_insert(handles, first_handle);
            drop_reference(arena, first);
            drop_reference(arena, second);
            Err(error)
        }
    }
}

/// Destroys an endpoint that lost its last reference (outside the
/// `OBJECTS` lock): hands its queued handles to `release`, marks the
/// endpoints among them as out of its queue. Wakes writers watching its
/// queue and readers on the peer, which can still drain the peer's queue.
pub(crate) fn finalize(mut endpoint: Endpoint, mut release: impl FnMut(ObjectId)) {
    let mut endpoints = [ObjectId::from_raw(0); QUEUE_MESSAGES * MAX_HANDLES];
    let mut count = 0;
    endpoint.queue.drain(|transfer| {
        if transfer.kind == ObjectKind::Channel
            && let Some(slot) = endpoints.get_mut(count)
        {
            *slot = transfer.id;
            count += 1;
        }
        release(transfer.id);
    });

    objects::with_objects(|arena, _| {
        // Still alive: the references are released after this.
        for &id in endpoints.iter().take(count) {
            if let Some(carried) = endpoint_mut(arena, id) {
                carried.leave_queue();
            }
        }
        endpoint.wake(Interest::Room);
        if let Some(peer) = endpoint_mut(arena, endpoint.peer) {
            peer.wake(Interest::Message);
        }
    });
}

/// A pair in the kernel's own handle table, to hand to user contexts by
/// delegation (boot services; test kernels).
pub(crate) fn kernel_pair() -> Result<(Handle, Handle), AxiomError> {
    objects::with_objects(open_pair)
}
