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
//!   affected native waiters under Pair. Legacy waiters and wait-set entries
//!   publish under `OBJECTS` ([`changed`]).
//! - **Bounds:** at most [`QUEUE_MESSAGES`] messages of [`MAX_BYTES`]
//!   bytes and [`MAX_HANDLES`] handles per old endpoint. New endpoints
//!   reserve queue slots at creation, and sends allocate the message bytes.

use abi::channel::{ENDPOINT_RIGHTS, MAX_BYTES, MAX_HANDLES, MESSAGE_HANDLES, QUEUE_MESSAGES};
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::ptr::NonNull;
use handle_table::Access;
use message_queue::Queue;
use object_arena::ObjectId;
use wait_set::Watchers;

use crate::objects::jobs::{Charged, IpcCharge, IpcPayer, IpcUsage, JobId};
use crate::objects::{
    self, HandleRef, OBJECT_LIMIT, Object, ObjectArena, conditions::changed, drop_reference,
    undo_insert,
};
use crate::scheduler::WaitList;

pub(crate) mod calls;
mod pair;
mod queue;
#[cfg(feature = "job-recount")]
pub(crate) mod recount;

use pair::{Control, Pair, Shared, Side};

use queue::Record as QueueRecord;
pub(crate) use queue::{DetachedQueue, NativeQueue};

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

/// A full queue can hold 4 × 8 = 32 handle references.
pub(crate) const QUEUE_REFERENCES: usize = QUEUE_MESSAGES * MESSAGE_HANDLES;

/// The next edge can add a full queue while 31 siblings remain. An endpoint
/// carried by that queue holds no further endpoints (X5).
pub(crate) const RELEASE_CHAIN_REFERENCES: usize = 2 * QUEUE_REFERENCES - 1;

/// A send can detach one queue per transfer in addition to the chain it drains.
const MAX_DETACHED_REFERENCES: usize =
    MESSAGE_HANDLES * QUEUE_REFERENCES + RELEASE_CHAIN_REFERENCES;

// An end holds endpoints in its queue and in pending replies (`holds: u16`).
// Its own references can also sit in every queue, pending reply, and detached
// release list (`queued_in: u32`), bounded by `KERNEL_STACK_SLOTS = 1,024`.
const _: () = assert!(
    QUEUE_REFERENCES + crate::process::usermode::KERNEL_STACK_SLOTS * MESSAGE_HANDLES
        <= u16::MAX as usize
);
const _: () = assert!(
    OBJECT_LIMIT * QUEUE_REFERENCES
        + crate::process::usermode::KERNEL_STACK_SLOTS * MESSAGE_HANDLES
        + (crate::process::usermode::KERNEL_STACK_SLOTS + 1) * MAX_DETACHED_REFERENCES
        <= u32::MAX as usize
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub bytes: u32,
    pub handles: u32,
}

pub(crate) const PAYLOAD_LIMIT: usize = 1024 * 1024;

/// Owns the allocation and its charge, including when a queue is detached.
/// The buffer goes back to the heap before its charge is returned.
pub(crate) struct Payload(Charged<Vec<u8>, IpcCharge>);

impl Payload {
    pub(crate) const EMPTY: Self = Self(Charged {
        value: Vec::new(),
        charge: IpcCharge::EMPTY,
    });

    pub(crate) fn usage(length: usize) -> Result<IpcUsage, AxiomError> {
        let capacity = if length == 0 {
            0
        } else {
            crate::memory::heap::byte_allocation_size(length).ok_or(AxiomError::OutOfMemory)?
        };
        Ok(IpcUsage::payload(capacity))
    }

    pub(crate) fn allocate(payer: IpcPayer, length: usize) -> Result<Self, AxiomError> {
        let [charge] = IpcCharge::reserve([(payer, Self::usage(length)?)])?;
        Self::allocate_charged(length, (charge, crate::memory::heap::Growth::Allowed))
    }

    pub(crate) fn allocate_local(payer: IpcPayer, length: usize) -> Result<Self, AxiomError> {
        let [charge] = IpcCharge::reserve([(payer, Self::usage(length)?)])?;
        let value = Self::buffer_with(length, &charge, crate::memory::heap::try_allocate_bytes)?;
        Ok(Self(Charged { value, charge }))
    }

    pub(crate) fn allocate_charged(
        length: usize,
        (charge, growth): (IpcCharge, crate::memory::heap::Growth),
    ) -> Result<Self, AxiomError> {
        let value = Self::allocate_buffer(length, (&charge, growth))?;
        Ok(Self(Charged { value, charge }))
    }

    pub(crate) fn allocate_buffer(
        length: usize,
        (charge, growth): (&IpcCharge, crate::memory::heap::Growth),
    ) -> Result<Vec<u8>, AxiomError> {
        Self::buffer_with(length, charge, |capacity| growth.allocate_buffer(capacity))
    }

    fn buffer_with(
        length: usize,
        charge: &IpcCharge,
        allocate: impl FnOnce(usize) -> Result<Vec<u8>, AxiomError>,
    ) -> Result<Vec<u8>, AxiomError> {
        let mut bytes = allocate(charge.payload_bytes())?;
        assert_eq!(
            bytes.capacity(),
            charge.payload_bytes(),
            "payload allocation differs from its charge"
        );
        assert!(length <= bytes.capacity(), "payload exceeds its charge");
        bytes.resize(length, 0);
        Ok(bytes)
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.0.value
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0.value
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn backing_bytes(&self) -> usize {
        self.0.value.capacity()
    }
}

#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-msg",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-smp-ipc",
    feature = "test-smp-stress",
    feature = "test-stop"
))]
pub(crate) fn payload_bytes() -> usize {
    objects::jobs::ipc_usage().payload
}

pub(crate) struct NativeMessage {
    pub payload: Payload,
    pub transfers: [Transfer; MESSAGE_HANDLES],
    pub count: usize,
    pub sender_label: u64,
}

impl NativeMessage {
    pub(crate) fn handles(&self) -> &[Transfer] {
        self.transfers.get(..self.count).unwrap_or_default()
    }

    /// How many endpoints it carries.
    fn endpoints(&self) -> u16 {
        count_endpoints(self.handles())
    }
}

impl Transfer {
    /// The reference of a handle that no queue has held.
    pub(crate) const fn reference(self) -> HandleRef {
        HandleRef::new(self.id, self.rights)
    }

    /// The reference of a handle in a message that was in a queue, or in a reply that has
    /// arrived.
    pub(crate) const fn queued_reference(self) -> HandleRef {
        HandleRef::queued(self.id, self.rights)
    }
}

/// Cacheable address and immutable metadata. It owns no pair reference.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct NativeBinding {
    pair: NonNull<Shared>,
    side: Side,
    peer: ObjectId,
    limits: Limits,
}

// SAFETY: moving a binding only moves an address. Borrowing it separately
// requires proof that the endpoint is live and the pair lock protects access.
unsafe impl Send for NativeBinding {}

impl NativeBinding {
    /// # Safety
    ///
    /// The endpoint that supplied this binding must stay live for the borrow.
    pub(crate) unsafe fn borrow<'a>(self) -> BoundEnd<'a> {
        BoundEnd {
            pair: self.pair,
            _live: core::marker::PhantomData,
            side: self.side,
            peer: self.peer,
            limits: self.limits,
        }
    }
}

pub(crate) struct BoundEnd<'a> {
    pair: NonNull<Shared>,
    _live: core::marker::PhantomData<&'a Shared>,
    side: Side,
    pub(crate) peer: ObjectId,
    pub(crate) limits: Limits,
}

/// Keeps the Pair backing alive while a global round edits its table or arena.
pub(crate) struct PairOwner {
    control: Control,
    side: Side,
}

impl PairOwner {
    pub(crate) fn lock(&self) -> LockedEnd<'_> {
        LockedEnd {
            control: &self.control,
            side: self.side,
            pair: self.control.lock(),
        }
    }
}

pub(crate) struct LockedEnd<'a> {
    control: &'a Shared,
    side: Side,
    pair: crate::synchronization::LockGuard<'a, Pair>,
}

impl LockedEnd<'_> {
    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn ticket(&self) -> u64 {
        self.pair.ticket
    }

    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn check_commit(&self, ticket: u64) {
        assert_eq!(
            self.ticket(),
            ticket,
            "native IPC released Pair before commit"
        );
    }

    pub(crate) fn payer(&self) -> &IpcPayer {
        &self.control.payer
    }

    pub(crate) fn here(&self) -> &pair::End {
        self.pair.end(self.side)
    }

    pub(crate) fn here_mut(&mut self) -> &mut pair::End {
        self.pair.end_mut(self.side)
    }

    pub(crate) fn peer(&self) -> &pair::End {
        self.pair.end(self.side.other())
    }

    pub(crate) fn peer_mut(&mut self) -> &mut pair::End {
        self.pair.end_mut(self.side.other())
    }

    pub(crate) fn lose_rights(
        &mut self,
        (id, peer): (ObjectId, ObjectId),
        (rights, completion): (Rights, Option<ObjectId>),
    ) -> Option<DetachedQueue> {
        let end = self.here_mut();
        let reader = rights.contains(Rights::READ);
        let writer = rights.contains(Rights::WRITE);
        end.withdraw(u32::from(reader), u32::from(writer));
        #[cfg(feature = "test-delegate-smp")]
        if reader || writer {
            crate::tests::delegate_smp::endpoint_rights_lost(id);
        }
        reader
            .then(|| detach_unread(end, (id, peer), completion))
            .flatten()
    }

    pub(crate) fn last_rights_lost(&self, withdrawn: Rights) -> Rights {
        if self.here().writers == 0 {
            withdrawn
        } else {
            withdrawn.difference(Rights::WRITE)
        }
    }

    pub(crate) fn wake_loss(&mut self, lost: Rights) {
        let reader = lost.contains(Rights::READ);
        let writer = lost.contains(Rights::WRITE);
        self.here_mut().wake_loss((reader, writer));
        if writer {
            self.peer_mut().wake(Interest::Message);
        }
    }
}

impl BoundEnd<'_> {
    pub(crate) fn payer(&self) -> &IpcPayer {
        // SAFETY: the live table binding retains the shared pair for this borrow,
        // and `payer` is immutable after creation.
        unsafe { &self.pair.as_ref().payer }
    }

    pub(crate) fn lock(&self) -> LockedEnd<'_> {
        // SAFETY: the live table binding retains the shared pair for this borrow.
        let pair = unsafe { self.pair.as_ref() };
        LockedEnd {
            control: pair,
            side: self.side,
            pair: pair.lock(),
        }
    }

    pub(crate) fn pin(&self, arena: &ObjectArena, id: ObjectId) -> PairOwner {
        let owner = endpoint(arena, id)
            .and_then(|end| end.pair_owner().ok())
            .unwrap_or_else(|| panic!("the validated native endpoint disappeared"));
        debug_assert!(Arc::as_ptr(&owner.control) == self.pair.as_ptr() && owner.side == self.side);
        owner
    }

    pub(crate) fn pin_local(&self) -> PairOwner {
        let raw = self.pair.as_ptr();
        // SAFETY: the raw pointer came from Arc::into_raw_with_allocator and the binding
        // keeps its original strong reference live throughout this borrow.
        unsafe { Arc::increment_strong_count_in(raw, pair::PairAllocator) };
        // SAFETY: this Arc owns the strong count just added with the same allocator.
        let control = unsafe { Arc::from_raw_in(raw, pair::PairAllocator) };
        PairOwner {
            control,
            side: self.side,
        }
    }
}

struct NativeEnd {
    limits: Limits,
    control: Control,
    side: Side,
}

enum Messages {
    Legacy(Box<QueueRecord<MessageQueue>>),
    Native(NativeEnd),
}

impl Messages {
    fn pair(
        arena: &mut ObjectArena,
        job: JobId,
        (limits, rights): (Option<Limits>, [Rights; 2]),
    ) -> Result<[Self; 2], AxiomError> {
        let Some(limits) = limits else {
            let first = QueueRecord::legacy(arena, job)?;
            return match QueueRecord::legacy(arena, job) {
                Ok(second) => Ok([Self::Legacy(first), Self::Legacy(second)]),
                Err(error) => {
                    first.free_in(arena);
                    Err(error)
                }
            };
        };

        let control = Pair::allocate(arena, job, rights)?;
        for side in [Side::First, Side::Second] {
            let queue = match NativeQueue::allocate(arena, job) {
                Ok(queue) => queue,
                Err(error) => {
                    Pair::release(control, arena);
                    return Err(error);
                }
            };
            control.lock().end_mut(side).queue = queue;
        }
        let first = Arc::clone(&control);
        Ok(
            [(Side::First, first), (Side::Second, control)].map(|(side, control)| {
                Self::Native(NativeEnd {
                    limits,
                    side,
                    control,
                })
            }),
        )
    }

    fn discard(self, arena: &mut ObjectArena) {
        match self {
            Self::Legacy(record) => {
                assert!(record.queue.is_empty(), "unshared channel queue is empty");
                record.free_in(arena);
            }
            Self::Native(end) => Pair::release(end.control, arena),
        }
    }
}

/// Which change a waiter watches on this queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interest {
    Message,
    Room,
    ReaderLoss,
    CallPeer,
}

type Waiters = [WaitList; 4];

const EMPTY_WAITERS: Waiters = [const { WaitList::EMPTY }; 4];

/// One end of a channel.
pub(crate) struct Endpoint {
    /// The other end; stale once it is destroyed.
    peer: ObjectId,
    /// Messages sent to this end, oldest first.
    messages: Messages,
    legacy_waiters: Waiters,
    /// The entries of wait sets that name this end.
    watchers: Watchers,
    /// Legacy-end grants held in this end's queue, and grants of this end held
    /// in queues, replies, or detached releases.
    holds: u16,
    queued_in: u32,
}

impl Endpoint {
    fn new(peer: ObjectId, messages: Messages) -> Self {
        Self {
            peer,
            messages,
            legacy_waiters: EMPTY_WAITERS,
            watchers: Watchers::EMPTY,
            holds: 0,
            queued_in: 0,
        }
    }

    pub(crate) const fn peer(&self) -> ObjectId {
        self.peer
    }

    pub(crate) const fn is_native(&self) -> bool {
        matches!(self.messages, Messages::Native(_))
    }

    pub(crate) fn queue(&self) -> Result<&MessageQueue, AxiomError> {
        match &self.messages {
            Messages::Legacy(record) => Ok(&record.queue),
            Messages::Native(_) => Err(AxiomError::Unsupported),
        }
    }

    pub(crate) fn queue_mut(&mut self) -> Result<&mut MessageQueue, AxiomError> {
        match &mut self.messages {
            Messages::Legacy(record) => Ok(&mut record.queue),
            Messages::Native(_) => Err(AxiomError::Unsupported),
        }
    }

    pub(crate) fn discard_unshared(self, arena: &mut ObjectArena) {
        self.messages.discard(arena);
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn backing_bytes(&self) -> usize {
        match &self.messages {
            Messages::Legacy(record) => record.backing_bytes(),
            Messages::Native(end) => {
                let pair = end.control.lock();
                if matches!(end.side, Side::First) || pair.end(Side::First).closed {
                    pair.fixed_bytes()
                } else {
                    0
                }
            }
        }
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn ipc_usage(&self) -> IpcUsage {
        let Messages::Native(end) = &self.messages else {
            return IpcUsage::default();
        };
        let guard = end.control.lock();
        let end = guard.end(end.side);
        IpcUsage {
            payload: end
                .queue
                .iter()
                .map(|message| message.payload.backing_bytes())
                .sum(),
            records: end
                .calls
                .as_ref()
                .map_or(0, |entries| size_of_val(entries.as_ref())),
        }
    }

    /// Whether destroying the queue can release a handle.
    pub(crate) fn has_queued_handles(&self) -> bool {
        match &self.messages {
            Messages::Legacy(record) => !record.queue.is_empty(),
            Messages::Native(end) => end
                .control
                .lock()
                .end(end.side)
                .queue
                .iter()
                .any(|message| !message.handles().is_empty()),
        }
    }

    #[cfg(any(
        feature = "test-ipc",
        feature = "test-netd",
        feature = "test-services",
        feature = "test-tcp"
    ))]
    pub(crate) fn with_queue<R>(
        &self,
        read: impl FnOnce(&NativeQueue) -> R,
    ) -> Result<R, AxiomError> {
        let Messages::Native(end) = &self.messages else {
            return Err(AxiomError::Unsupported);
        };
        Ok(read(&end.control.lock().end(end.side).queue))
    }

    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn with_queue_mut<R>(
        &self,
        change: impl FnOnce(&mut NativeQueue) -> R,
    ) -> Result<R, AxiomError> {
        let Messages::Native(end) = &self.messages else {
            return Err(AxiomError::Unsupported);
        };
        Ok(change(&mut end.control.lock().end_mut(end.side).queue))
    }

    pub(crate) fn lock_native(&self) -> Option<LockedEnd<'_>> {
        let Messages::Native(end) = &self.messages else {
            return None;
        };
        Some(LockedEnd {
            control: &end.control,
            side: end.side,
            pair: end.control.lock(),
        })
    }

    pub(crate) fn pair_owner(&self) -> Result<PairOwner, AxiomError> {
        let Messages::Native(end) = &self.messages else {
            return Err(AxiomError::Unsupported);
        };
        Ok(PairOwner {
            control: Arc::clone(&end.control),
            side: end.side,
        })
    }

    pub(crate) fn native_binding(&self) -> Result<NativeBinding, AxiomError> {
        let Messages::Native(end) = &self.messages else {
            return Err(AxiomError::Unsupported);
        };
        let (raw, allocator) = Arc::into_raw_with_allocator(Arc::clone(&end.control));
        // SAFETY: this takes back the ownership of the clone just converted.
        // The live end keeps the allocation valid for the cached pointer.
        drop(unsafe { Arc::from_raw_in(raw, allocator) });
        Ok(NativeBinding {
            pair: NonNull::new(raw.cast_mut())
                .unwrap_or_else(|| panic!("a live Arc has a nonnull pointer")),
            side: end.side,
            peer: self.peer,
            limits: end.limits,
        })
    }

    #[cfg(any(feature = "test-jobs-root", feature = "test-msg-negative"))]
    pub(crate) fn pop_message(&self) -> Option<NativeMessage> {
        let owner = self.pair_owner().ok()?;
        owner.lock().pop_message()
    }
}

impl LockedEnd<'_> {
    pub(crate) fn readable(&self) -> bool {
        self.here().queue.len() != 0 || self.peer().writers == 0
    }

    pub(crate) fn condition_holds(&self, condition: Conditions) -> Option<bool> {
        match condition {
            Conditions::READABLE => Some(self.readable()),
            Conditions::WRITABLE => {
                Some(!self.peer().reader || self.peer().queue.len() < QUEUE_MESSAGES)
            }
            Conditions::CLOSED => Some(!self.peer().reader),
            _ => None,
        }
    }

    pub(crate) fn front_dimensions(&self) -> Result<(usize, usize, u64), AxiomError> {
        if let Some(message) = self.here().queue.front() {
            return Ok((
                message.payload.as_slice().len(),
                message.handles().len(),
                message.sender_label,
            ));
        }
        if self.peer().writers != 0 {
            Err(AxiomError::Busy)
        } else {
            Err(AxiomError::PeerClosed)
        }
    }

    pub(crate) fn send_may_reply(&self, bytes: usize) -> Result<bool, AxiomError> {
        let side = self.peer();
        if !side.reader {
            return Err(AxiomError::PeerClosed);
        }
        let may_reply = side.calls.is_some() && bytes >= 2;
        if !may_reply && side.queue.len() == QUEUE_MESSAGES {
            return Err(AxiomError::Busy);
        }
        Ok(may_reply)
    }

    pub(crate) fn call_table_full(&self) -> Result<Option<bool>, AxiomError> {
        let side = self.peer();
        if !side.is_open() {
            return Err(AxiomError::PeerClosed);
        }
        if side.queue.len() == QUEUE_MESSAGES {
            return Err(AxiomError::Busy);
        }
        Ok(self.here().calls.as_deref().map(|[ids]| ids.is_full()))
    }

    pub(crate) fn pop_message(&mut self) -> Option<NativeMessage> {
        let side = self.here_mut();
        let message = side.queue.pop_front()?;
        side.remove_holds(message.endpoints());
        Some(message)
    }
}

impl Endpoint {
    pub(crate) const fn limits(&self) -> Option<Limits> {
        match &self.messages {
            Messages::Native(end) => Some(end.limits),
            Messages::Legacy(_) => None,
        }
    }

    #[cfg(any(feature = "test-msg-call", feature = "test-stop"))]
    pub(crate) fn with_calls<R>(&self, work: impl FnOnce(Option<&mut calls::Entries>) -> R) -> R {
        let Messages::Native(end) = &self.messages else {
            return work(None);
        };
        let mut pair = end.control.lock();
        work(
            pair.end_mut(end.side)
                .calls
                .as_deref_mut()
                .map(|[entries]| entries),
        )
    }

    #[cfg(any(feature = "test-delegate-end", feature = "test-limits"))]
    pub(crate) fn has_reader(&self) -> bool {
        match &self.messages {
            Messages::Legacy(_) => true,
            Messages::Native(end) => end.control.lock().end(end.side).reader,
        }
    }

    #[cfg(feature = "test-limits")]
    pub(crate) fn has_writer(&self) -> bool {
        match &self.messages {
            Messages::Legacy(_) => true,
            Messages::Native(end) => end.control.lock().end(end.side).writers != 0,
        }
    }

    /// The threads that watch this queue for `interest`.
    pub(crate) fn with_waiters<R>(
        &mut self,
        interest: Interest,
        work: impl FnOnce(&mut WaitList) -> R,
    ) -> R {
        match &self.messages {
            Messages::Legacy(_) => work(waiter_list(&mut self.legacy_waiters, interest)),
            Messages::Native(end) => work(end.control.lock().end_mut(end.side).waiters(interest)),
        }
    }

    pub(crate) fn check_watched(&self, pair: &LockedEnd<'_>) {
        debug_assert_eq!(pair.here().watched, !self.watchers.is_empty());
    }

    pub(crate) const fn watchers(&mut self) -> &mut Watchers {
        &mut self.watchers
    }

    /// Whether a wait on this end would return now: a message is queued, or
    /// the peer is gone (which the caller checks).
    #[cfg(feature = "test-delegate-end")]
    pub(crate) fn has_message(&self) -> bool {
        match &self.messages {
            Messages::Legacy(record) => !record.queue.is_empty(),
            Messages::Native(end) => end.control.lock().end(end.side).queue.len() != 0,
        }
    }

    pub(crate) fn holds(&self) -> u32 {
        match &self.messages {
            Messages::Legacy(_) => u32::from(self.holds),
            Messages::Native(end) => u32::from(end.control.lock().end(end.side).holds),
        }
    }

    pub(crate) fn queued_in(&self) -> u32 {
        match &self.messages {
            Messages::Legacy(_) => self.queued_in,
            Messages::Native(end) => end.control.lock().end(end.side).queued_in,
        }
    }

    /// Records `count` endpoints added to this end's queue.
    pub(crate) fn add_holds(&mut self, count: u16) {
        if count == 0 {
            return;
        }
        match &self.messages {
            Messages::Legacy(_) => {
                self.holds = self
                    .holds
                    .checked_add(count)
                    .unwrap_or_else(|| panic!("endpoint grants fit their counter"));
            }
            Messages::Native(end) => end.control.lock().end_mut(end.side).add_holds(count),
        }
    }

    /// Records `count` endpoints taken from this end's queue.
    pub(crate) fn remove_holds(&mut self, count: u16) {
        if count == 0 {
            return;
        }
        match &self.messages {
            Messages::Legacy(_) => self.holds = self.holds.saturating_sub(count),
            Messages::Native(end) => end.control.lock().end_mut(end.side).remove_holds(count),
        }
    }

    /// Records this endpoint entering a queue.
    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn enter_queue(&mut self) {
        match &self.messages {
            Messages::Legacy(_) => self.queued_in += 1,
            Messages::Native(end) => end.control.lock().end_mut(end.side).enter_queue(),
        }
    }

    /// Records this endpoint leaving a queue.
    pub(crate) fn leave_queue(&mut self) {
        match &self.messages {
            Messages::Legacy(_) => self.queued_in = self.queued_in.saturating_sub(1),
            Messages::Native(end) => end.control.lock().end_mut(end.side).leave_queue(),
        }
    }

    pub(crate) fn mark_closed(&mut self) {
        if let Messages::Native(end) = &self.messages {
            let mut pair = end.control.lock();
            let side = pair.end_mut(end.side);
            side.closed = true;
            debug_assert!(!side.watched, "a retired end is still watched (W2)");
            side.reader = false;
            side.writers = 0;
            let ids = side.calls.take();
            pair.wake_closed(end.side);
            drop(pair);
            drop(ids);
        } else {
            let [a, b, c, d] = &mut self.legacy_waiters;
            WaitList::wake_all_many(&mut [a, b, c, d]);
        }
    }

    /// How many registrations there are here.
    #[cfg(feature = "thread-hooks")]
    pub(crate) fn waiting(&self) -> u32 {
        match &self.messages {
            Messages::Legacy(_) => self.legacy_waiters.iter().map(WaitList::len).sum(),
            Messages::Native(end) => end.control.lock().end(end.side).waiting(),
        }
    }

    #[cfg(feature = "test-msg-negative")]
    pub(crate) fn wake(&mut self, interest: Interest) {
        self.with_waiters(interest, WaitList::wake_all);
    }
}

fn waiter_list(waiters: &mut Waiters, interest: Interest) -> &mut WaitList {
    waiters
        .get_mut(interest as usize)
        .unwrap_or_else(|| panic!("each interest has a waiter list"))
}

/// The endpoint `id` names, if it is a live one.
pub(crate) fn endpoint(arena: &ObjectArena, id: ObjectId) -> Option<&Endpoint> {
    arena.get(id).ok()?.as_channel().ok()
}

/// The endpoint `id` names, to change it, if it is a live one.
pub(crate) fn endpoint_mut(arena: &mut ObjectArena, id: ObjectId) -> Option<&mut Endpoint> {
    arena.get_mut(id).ok()?.as_channel_mut().ok()
}

/// Whether the peer can still send a message.
#[cfg(feature = "test-jobs-root")]
pub(crate) fn peer_has_writer(arena: &ObjectArena, end: &Endpoint) -> bool {
    match &end.messages {
        Messages::Legacy(_) => endpoint(arena, end.peer()).is_some(),
        Messages::Native(end) => end.control.lock().end(end.side.other()).writers != 0,
    }
}

/// Whether the peer can still receive a message.
pub(crate) fn peer_has_reader(arena: &ObjectArena, end: &Endpoint) -> bool {
    match &end.messages {
        Messages::Legacy(_) => endpoint(arena, end.peer()).is_some(),
        Messages::Native(end) => end.control.lock().end(end.side.other()).reader,
    }
}

pub(crate) fn readable(arena: &ObjectArena, endpoint: &Endpoint) -> bool {
    match &endpoint.messages {
        Messages::Legacy(record) => {
            !record.queue.is_empty() || self::endpoint(arena, endpoint.peer).is_none()
        }
        Messages::Native(end) => {
            let pair = end.control.lock();
            pair.end(end.side).queue.len() != 0 || pair.end(end.side.other()).writers == 0
        }
    }
}

pub(crate) fn writable(arena: &ObjectArena, endpoint: &Endpoint) -> bool {
    match &endpoint.messages {
        Messages::Legacy(_) => self::endpoint(arena, endpoint.peer)
            .is_none_or(|peer| peer.queue().is_ok_and(|queue| !queue.is_full())),
        Messages::Native(end) => {
            let pair = end.control.lock();
            let peer = pair.end(end.side.other());
            !peer.reader || peer.queue.len() < QUEUE_MESSAGES
        }
    }
}

/// Copying an endpoint can never make a second reader.
pub(crate) fn check_channel_copy(
    arena: &ObjectArena,
    id: ObjectId,
    rights: Rights,
) -> Result<(), AxiomError> {
    if rights.contains(Rights::READ) && endpoint(arena, id).is_some_and(Endpoint::is_native) {
        return Err(AxiomError::AccessDenied);
    }

    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferencePlace {
    Table,
    Queue,
}

/// Accounts for a copied writer and its queue reference in the same hold.
pub(crate) fn add_copy(
    arena: &mut ObjectArena,
    (id, rights): (ObjectId, Rights),
    place: ReferencePlace,
) {
    let queued = place == ReferencePlace::Queue;
    if !queued && !rights.contains(Rights::WRITE) {
        return;
    }
    let Some(endpoint) = endpoint_mut(arena, id) else {
        return;
    };
    match &mut endpoint.messages {
        Messages::Legacy(_) if queued => endpoint.queued_in += 1,
        Messages::Legacy(_) => {}
        Messages::Native(end) => {
            let mut pair = end.control.lock();
            let end = pair.end_mut(end.side);
            end.writers += u32::from(rights.contains(Rights::WRITE));
            if queued {
                end.enter_queue();
            }
        }
    }
}

pub(crate) fn remove_rights(
    arena: &mut ObjectArena,
    (id, rights, place): (ObjectId, Rights, ReferencePlace),
    completion: Option<ObjectId>,
) -> Option<DetachedQueue> {
    let queued = place == ReferencePlace::Queue;
    if rights == Rights::NONE && !queued {
        return None;
    }
    let last = arena.references(id) == Ok(1);
    let endpoint = endpoint_mut(arena, id)?;
    let Ok(owner) = endpoint.pair_owner() else {
        if queued {
            endpoint.leave_queue();
        }
        return None;
    };
    let peer = endpoint.peer;
    let mut pair = owner.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.ticket();
    if queued {
        pair.here_mut().leave_queue();
    }
    let queue = pair.lose_rights((id, peer), (rights, completion));
    if last {
        pair.here_mut().closed = true;
    }
    let lost = pair.last_rights_lost(rights);
    pair.wake_loss(lost);
    #[cfg(feature = "test-smp-ipc")]
    pair.check_commit(ticket);
    drop(pair);
    signal_loss(arena, peer, lost);
    queue
}

pub(crate) fn withdraw_at_end(arena: &ObjectArena, id: ObjectId, counts: (u32, u32)) {
    if let Some(Endpoint {
        messages: Messages::Native(end),
        ..
    }) = endpoint(arena, id)
    {
        end.control.withdraw(end.side, counts);
        #[cfg(feature = "test-delegate-smp")]
        if counts != (0, 0) {
            crate::tests::delegate_smp::endpoint_rights_lost(id);
        }
    }
}

pub(crate) fn finish_withdrawal(arena: &ObjectArena, id: ObjectId) {
    if let Some(Endpoint {
        messages: Messages::Native(end),
        ..
    }) = endpoint(arena, id)
    {
        end.control.finish_withdrawal();
    }
}

#[cfg(debug_assertions)]
pub(crate) fn assert_withdrawal_held(arena: &ObjectArena, id: ObjectId) {
    if let Some(Endpoint {
        messages: Messages::Native(end),
        ..
    }) = endpoint(arena, id)
    {
        assert!(
            end.control.is_held_here(),
            "native pair was not held during withdrawal walk two"
        );
    }
}

#[cfg(debug_assertions)]
pub(crate) fn assert_withdrawal_free(arena: &ObjectArena, id: ObjectId) {
    if let Some(Endpoint {
        messages: Messages::Native(end),
        ..
    }) = endpoint(arena, id)
    {
        assert!(
            !end.control.is_held_here(),
            "native pair stayed held after withdrawal walk three"
        );
    }
}

/// Does what the loss of the `rights` of one handle to the new channel end `id`
/// asks for: tells those who watch for it, and detaches the queue if the handle had
/// `READ`.
///
/// A new channel end has at most one handle with `READ`. [`check_channel_copy`] refuses a
/// second one, and a move takes the right along. So the queue belongs to whoever
/// closes that handle. That the end has no reader does not say so: other handles to
/// it can close between withdrawal and this call.
#[must_use = "the messages still have to be released"]
pub(crate) fn finish_loss(
    arena: &mut ObjectArena,
    (id, rights): (ObjectId, Rights),
    completion: Option<ObjectId>,
) -> Option<DetachedQueue> {
    let endpoint = endpoint(arena, id)?;
    let peer = endpoint.peer;
    let mut pair = endpoint.lock_native()?;
    let lost = pair.last_rights_lost(rights);
    pair.wake_loss(lost);
    drop(pair);
    signal_loss(arena, peer, lost);
    if !rights.contains(Rights::READ) {
        return None;
    }

    take_unread(arena, id, completion)
}

/// Publishes a move's loss after its enclosing syscall has committed.
/// A lost `WRITE` was the last writer in the move's Pair hold.
pub(crate) fn tell_loss(arena: &mut ObjectArena, id: ObjectId, lost: Rights) {
    let Some(endpoint) = endpoint(arena, id) else {
        return;
    };
    let peer = endpoint.peer;
    let Some(mut pair) = endpoint.lock_native() else {
        return;
    };
    pair.wake_loss(lost);
    drop(pair);
    signal_loss(arena, peer, lost);
}

pub(crate) fn signal_loss(arena: &mut ObjectArena, peer: ObjectId, lost: Rights) {
    // One call, because each walks all entries that watch the peer.
    let conditions = match (lost.contains(Rights::READ), lost.contains(Rights::WRITE)) {
        (true, true) => Conditions::WRITABLE | Conditions::CLOSED | Conditions::READABLE,
        (true, false) => Conditions::WRITABLE | Conditions::CLOSED,
        (false, true) => Conditions::READABLE,
        (false, false) => return,
    };
    objects::wait_set::signal(arena, peer, conditions);
}

/// How many of `transfers` carry an endpoint.
pub(crate) fn count_endpoints(transfers: &[Transfer]) -> u16 {
    let is_endpoint = |transfer: &Transfer| u16::from(transfer.kind == ObjectKind::Channel);
    transfers.iter().map(is_endpoint).sum()
}

/// Detaches the queue of a new channel end, for [`finish_loss`]. The endpoints in it
/// count as queued until their references are released.
fn take_unread(
    arena: &mut ObjectArena,
    id: ObjectId,
    completion: Option<ObjectId>,
) -> Option<DetachedQueue> {
    let endpoint = endpoint_mut(arena, id)?;
    let Messages::Native(end) = &mut endpoint.messages else {
        return None;
    };
    let mut pair = end.control.lock();
    let side = pair.end_mut(end.side);
    detach_unread(side, (id, endpoint.peer), completion)
}

fn detach_unread(
    side: &mut pair::End,
    home: (ObjectId, ObjectId),
    completion: Option<ObjectId>,
) -> Option<DetachedQueue> {
    if side.queue.len() == 0 {
        return None;
    }
    // Replies that wait for their delivery still count as held here.
    let carried = side.queue.iter().map(NativeMessage::endpoints).sum();
    side.remove_holds(carried);
    side.queue.take(completion, Some(home))
}

/// Creates a connected pair and inserts both endpoints into `handles` with
/// the full endpoint rights. Fails with nothing created or inserted.
pub(crate) fn open_pair(
    arena: &mut ObjectArena,
    handles: &mut objects::ProcessHandles,
    limits: Option<Limits>,
) -> Result<(Handle, Handle), AxiomError> {
    open_with_rights(arena, handles, (limits, [ENDPOINT_RIGHTS; 2]))
}

fn open_with_rights(
    arena: &mut ObjectArena,
    handles: &mut objects::ProcessHandles,
    (limits, rights): (Option<Limits>, [Rights; 2]),
) -> Result<(Handle, Handle), AxiomError> {
    if !arena.has_free_slots(2) {
        return Err(AxiomError::OutOfMemory);
    }
    handles.check_room(2)?;
    let job = handles.job();
    let [first_queue, second_queue] = arena.ensure_slots(2, |arena| {
        let [first, second] = Messages::pair(arena, job, (limits, rights))?;
        if let Err(error) = handles.ensure(arena, 2) {
            first.discard(arena);
            second.discard(arena);
            return Err(error);
        }
        Ok([first, second])
    })?;
    let [first_slot, second_slot] = arena.reserve_pair(job);
    let first = arena.fill_reserved(
        first_slot,
        Object::Channel(Endpoint::new(ObjectId::from_raw(0), first_queue)),
    );
    let second = arena.fill_reserved(
        second_slot,
        Object::Channel(Endpoint::new(first, second_queue)),
    );
    if let Some(endpoint) = endpoint_mut(arena, first) {
        endpoint.peer = second;
    }
    let [left, right] = rights.map(|rights| Access::new(ObjectKind::Channel, rights));

    // Neither endpoint was ever shared: dropping them here frees only their
    // (empty) queues.
    let first_handle = match handles.insert(left, first) {
        Ok(handle) => handle,
        Err(error) => {
            drop_reference(arena, first);
            drop_reference(arena, second);
            return Err(error);
        }
    };
    match handles.insert(right, second) {
        Ok(second_handle) => Ok((first_handle, second_handle)),
        Err(error) => {
            undo_insert(handles, first_handle);
            drop_reference(arena, first);
            drop_reference(arena, second);
            Err(error)
        }
    }
}

/// Wakes waiters on the removed endpoint and its peer, then returns its queue.
pub(crate) fn finalize(
    mut endpoint: Endpoint,
    completion: Option<ObjectId>,
) -> Option<DetachedQueue> {
    objects::with_objects(|arena, _| {
        if let Messages::Native(end) = &endpoint.messages {
            end.control.lock().end_mut(end.side).wake_all();
        } else {
            let [a, b, c, d] = &mut endpoint.legacy_waiters;
            WaitList::wake_all_many(&mut [a, b, c, d]);
        }
        let all = Conditions::READABLE | Conditions::WRITABLE | Conditions::CLOSED;
        changed(arena, endpoint.peer, all);
        match endpoint.messages {
            Messages::Legacy(queue) => Some(DetachedQueue::legacy(queue, completion)),
            Messages::Native(end) => {
                // Every native end has at most one reader handle, and losing
                // READ detaches unread messages in `take_unread` before the
                // last reference can retire the endpoint.
                assert_eq!(
                    end.control.lock().end(end.side).queue.len(),
                    0,
                    "a retiring native end already detached its unread queue"
                );
                Pair::release(end.control, arena);
                None
            }
        }
    })
}

/// The kernel keeps a write-only connect handle. The other end has
/// the only reader and is moved into the service before it runs.
pub(crate) fn service_pair(bytes: u32) -> Result<(Handle, Handle), AxiomError> {
    let writer = Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER;
    let reader = Rights::READ | Rights::WRITE;
    let limits = Limits { bytes, handles: 1 };
    objects::with_objects(|arena, handles| {
        open_with_rights(arena, handles, (Some(limits), [writer, reader]))
    })
}

/// A legacy pair in the kernel's table for delegation to test programs.
#[cfg(feature = "qemu-test")]
pub(crate) fn kernel_pair() -> Result<(Handle, Handle), AxiomError> {
    objects::with_objects(|arena, handles| open_pair(arena, handles, None))
}
