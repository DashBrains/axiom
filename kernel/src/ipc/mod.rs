//! Channels (M17, ADR 0020): connected pairs of endpoints that carry
//! bounded messages of bytes and handles between processes.
//!
//! - **Objects:** each endpoint is an arena object (`Object::Channel`) with
//!   the queue of messages sent *to* it. Its link to the other endpoint is
//!   a generation-checked id, not a reference: endpoints never keep each
//!   other alive, and a stale id means the peer is gone.
//! - **Handles in messages:** a queued message owns one arena reference per
//!   handle it carries (O1). Receiving moves those references into the
//!   receiver's table; destroying the endpoint releases them (O3). Channel
//!   endpoints themselves cannot be sent, so no queue can hold the endpoint
//!   that keeps it alive (no reference cycles); they travel only at `spawn`.
//! - **Waiting:** a receiver registers its scheduler slot on its endpoint
//!   and blocks (`Block::Message`). A send, or the peer's destruction,
//!   sets the waiters' wake flags (scheduler), all under `OBJECTS`.
//! - **Bounds:** at most [`QUEUE_MESSAGES`] messages of [`MAX_BYTES`]
//!   bytes and [`MAX_HANDLES`] handles per endpoint, allocated when the
//!   pair is created, so no send or receive allocates.

use abi::channel::{MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::{AxiomError, ObjectKind, Rights};
use message_queue::Queue;
use object_arena::{Arena, ObjectId};

use crate::objects::{OBJECT_CAPACITY, Object, PROCESS_HANDLES, arena_error};
use crate::process::usermode::KERNEL_STACK_SLOTS;
use crate::scheduler;

/// A handle carried in a message: the object, and the kind and rights the
/// receiver's handle will have.
#[derive(Clone, Copy, Debug)]
pub struct Transfer {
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

pub type MessageQueue = Queue<Transfer, MAX_BYTES, MAX_HANDLES>;
pub type Message = message_queue::Message<Transfer, MAX_BYTES, MAX_HANDLES>;

// A destroyed endpoint hands every queued handle to the release chain, which
// takes at most `PROCESS_HANDLES + 2` children per object.
const _: () = assert!(QUEUE_MESSAGES * MAX_HANDLES <= PROCESS_HANDLES + 2);
// Waiters are a bit mask of user thread slots.
const _: () = assert!(KERNEL_STACK_SLOTS <= u16::BITS as usize);

/// One end of a channel.
pub struct Endpoint {
    /// The other end; stale once it is destroyed.
    peer: ObjectId,
    /// Messages sent to this end, oldest first.
    queue: MessageQueue,
    /// Scheduler slots blocked receiving on this end.
    waiters: u16,
}

impl Endpoint {
    pub const fn peer(&self) -> ObjectId {
        self.peer
    }

    pub fn queue(&self) -> &MessageQueue {
        &self.queue
    }

    pub fn queue_mut(&mut self) -> &mut MessageQueue {
        &mut self.queue
    }

    /// Registers the running thread as a waiter.
    pub fn add_waiter(&mut self, slot: usize) {
        if slot < KERNEL_STACK_SLOTS {
            self.waiters |= 1 << slot;
        }
    }

    /// Wakes every waiter (each re-checks and re-registers if needed).
    pub fn wake(&mut self) {
        scheduler::wake_message_waiters(self.waiters);
        self.waiters = 0;
    }
}

/// Creates a connected pair in `arena`, one reference each. Fails with
/// nothing created.
pub fn create_pair(
    arena: &mut Arena<Object, OBJECT_CAPACITY>,
) -> Result<(ObjectId, ObjectId), AxiomError> {
    let queue = || MessageQueue::new(QUEUE_MESSAGES).map_err(|_| AxiomError::OutOfMemory);
    let (first_queue, second_queue) = (queue()?, queue()?);
    let first = arena
        .insert(Object::Channel(Endpoint {
            peer: ObjectId::from_raw(0),
            queue: first_queue,
            waiters: 0,
        }))
        .map_err(arena_error)?;
    let second = match arena.insert(Object::Channel(Endpoint {
        peer: first,
        queue: second_queue,
        waiters: 0,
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
pub fn is_live(arena: &Arena<Object, OBJECT_CAPACITY>, id: ObjectId) -> bool {
    matches!(arena.get(id), Ok(Object::Channel(_)))
}

/// Destroys an endpoint that lost its last reference (outside the
/// `OBJECTS` lock): hands its queued handles to `release`, then wakes the
/// peer's waiters, which now see `PeerClosed` once their queue is empty.
pub fn finalize(mut endpoint: Endpoint, mut release: impl FnMut(ObjectId)) {
    endpoint.queue.drain(|transfer| release(transfer.id));
    crate::objects::with_objects(|arena, _| {
        if let Ok(Object::Channel(peer)) = arena.get_mut(endpoint.peer) {
            peer.wake();
        }
    });
}

/// A pair in the kernel's own handle table, to hand to user contexts by
/// delegation (test kernels).
#[cfg(feature = "qemu-test")]
pub fn kernel_pair() -> Result<(abi::Handle, abi::Handle), AxiomError> {
    use abi::channel::ENDPOINT_RIGHTS;
    crate::objects::with_objects(|arena, kernel| {
        let (first, second) = create_pair(arena)?;
        let undo = |arena: &mut Arena<Object, OBJECT_CAPACITY>| {
            let _ = arena.release(first);
            let _ = arena.release(second);
        };
        let a = match kernel.insert(ObjectKind::Channel, ENDPOINT_RIGHTS, first) {
            Ok(handle) => handle,
            Err(error) => {
                undo(arena);
                return Err(error);
            }
        };
        match kernel.insert(ObjectKind::Channel, ENDPOINT_RIGHTS, second) {
            Ok(b) => Ok((a, b)),
            Err(error) => {
                let _ = kernel.close(a);
                undo(arena);
                Err(error)
            }
        }
    })
}
