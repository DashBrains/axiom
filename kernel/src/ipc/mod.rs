//! Channels (M17, ADR 0020): connected pairs of endpoints that carry
//! bounded messages of bytes and handles between processes.
//!
//! - **Objects:** each endpoint is an arena object (`Object::Channel`) with
//!   the queue of messages sent *to* it. Its link to the other endpoint is
//!   a generation-checked id, not a reference: endpoints never keep each
//!   other alive, and a stale id means the peer is gone.
//! - **Handles in messages:** a queued message owns one arena reference per
//!   handle it carries (O1). Receiving moves those references into the
//!   receiver's table; destroying the endpoint releases them (O3).
//! - **Endpoints in messages (M18, ADR 0021):** an endpoint W may be sent
//!   into destination D's queue only if W is not D, W's own queue holds no
//!   endpoints (`holds == 0`), and D sits in no queue (`queued_in == 0`).
//!   Every new "queue holds endpoint" edge therefore points at an endpoint
//!   with no such edges of its own, so the edges never form a cycle (no
//!   endpoint keeps itself alive), and an endpoint in a queue never holds
//!   endpoints (nesting is one level deep, which bounds release chains).
//! - **Waiting:** a receiver registers its scheduler slot on its endpoint
//!   and blocks (`Block::Message`). A send, or the peer's destruction,
//!   sets the waiters' wake flags (scheduler), all under `OBJECTS`.
//! - **Bounds:** at most [`QUEUE_MESSAGES`] messages of [`MAX_BYTES`]
//!   bytes and [`MAX_HANDLES`] handles per endpoint, allocated when the
//!   pair is created, so no send or receive allocates.

use abi::channel::{MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::{AxiomError, ObjectKind, Rights};
use handle_table::Access;
use message_queue::Queue;
use object_arena::{Arena, ObjectId};

use crate::objects::{OBJECT_CAPACITY, Object, PROCESS_HANDLES, arena_error};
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

/// One end of a channel.
pub(crate) struct Endpoint {
    /// The other end; stale once it is destroyed.
    peer: ObjectId,
    /// Messages sent to this end, oldest first.
    queue: MessageQueue,
    /// Scheduler slots blocked receiving on this end.
    waiters: u16,
    /// Endpoints carried by the messages in `queue`.
    holds: u16,
    /// Queued messages (anywhere) that carry this endpoint.
    queued_in: u16,
}

impl Endpoint {
    pub(crate) const fn peer(&self) -> ObjectId {
        self.peer
    }

    pub(crate) fn queue(&self) -> &MessageQueue {
        &self.queue
    }

    pub(crate) fn queue_mut(&mut self) -> &mut MessageQueue {
        &mut self.queue
    }

    /// Registers the running thread as a waiter.
    pub(crate) fn add_waiter(&mut self, slot: usize) {
        if slot < KERNEL_STACK_SLOTS {
            self.waiters |= 1 << slot;
        }
    }

    /// Withdraws a waiter that stopped waiting here (`wait_any`).
    pub(crate) fn remove_waiter(&mut self, slot: usize) {
        if slot < KERNEL_STACK_SLOTS {
            self.waiters &= !(1 << slot);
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

    /// Records `count` endpoints added to (or, negative, taken from) this
    /// end's queue.
    pub(crate) fn adjust_holds(&mut self, added: bool, count: u16) {
        self.holds = if added {
            self.holds.saturating_add(count)
        } else {
            self.holds.saturating_sub(count)
        };
    }

    /// Records this endpoint entering (or leaving) a queue.
    pub(crate) fn adjust_queued_in(&mut self, entered: bool) {
        self.queued_in = if entered {
            self.queued_in.saturating_add(1)
        } else {
            self.queued_in.saturating_sub(1)
        };
    }

    /// Wakes every waiter (each re-checks and re-registers if needed).
    pub(crate) fn wake(&mut self) {
        scheduler::wake_message_waiters(self.waiters);
        self.waiters = 0;
    }
}

/// Creates a connected pair in `arena`, one reference each. Fails with
/// nothing created.
pub(crate) fn create_pair(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
) -> Result<(ObjectId, ObjectId), AxiomError> {
    let queue = || MessageQueue::new(QUEUE_MESSAGES).map_err(|_| AxiomError::OutOfMemory);
    let (first_queue, second_queue) = (queue()?, queue()?);
    let first = arena
        .insert(Object::Channel(Endpoint {
            peer: ObjectId::from_raw(0),
            queue: first_queue,
            waiters: 0,
            holds: 0,
            queued_in: 0,
        }))
        .map_err(arena_error)?;
    let second = match arena.insert(Object::Channel(Endpoint {
        peer: first,
        queue: second_queue,
        waiters: 0,
        holds: 0,
        queued_in: 0,
    })) {
        Ok(id) => id,
        Err(error) => {
            // Empty and never shared: dropping it here frees only memory.
            let _ = arena.release(first);
            return Err(arena_error(error));
        }
    };
    if let Ok(Object::Channel(endpoint)) = arena.get_mut(first) {
        endpoint.peer = second;
    }
    Ok((first, second))
}

/// Whether `id` is a live endpoint (the peer of some endpoint).
pub(crate) fn is_live(arena: &Arena<Object, OBJECT_CAPACITY>, id: ObjectId) -> bool {
    matches!(arena.get(id), Ok(Object::Channel(_)))
}

/// Destroys an endpoint that lost its last reference (outside the
/// `OBJECTS` lock): hands its queued handles to `release`, marks the
/// endpoints among them as out of its queue, then wakes the peer's
/// waiters, which now see `PeerClosed` once their queue is empty.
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
    crate::objects::with_objects(|arena, _| {
        // Still alive: the references are released after this.
        for &id in endpoints.iter().take(count) {
            if let Ok(Object::Channel(carried)) = arena.get_mut(id) {
                carried.adjust_queued_in(false);
            }
        }
        if let Ok(Object::Channel(peer)) = arena.get_mut(endpoint.peer) {
            peer.wake();
        }
    });
}

/// A pair in the kernel's own handle table, to hand to user contexts by
/// delegation (boot services; test kernels).
pub(crate) fn kernel_pair() -> Result<(abi::Handle, abi::Handle), AxiomError> {
    use abi::channel::ENDPOINT_RIGHTS;
    crate::objects::with_objects(|arena, kernel| {
        let (first, second) = create_pair(arena)?;
        let undo = |arena: &mut Arena<Object, OBJECT_CAPACITY>| {
            let _ = arena.release(first);
            let _ = arena.release(second);
        };
        let a = match kernel.insert(Access::new(ObjectKind::Channel, ENDPOINT_RIGHTS), first) {
            Ok(handle) => handle,
            Err(error) => {
                undo(arena);
                return Err(error);
            }
        };
        match kernel.insert(Access::new(ObjectKind::Channel, ENDPOINT_RIGHTS), second) {
            Ok(b) => Ok((a, b)),
            Err(error) => {
                let _ = kernel.close(a);
                undo(arena);
                Err(error)
            }
        }
    })
}
