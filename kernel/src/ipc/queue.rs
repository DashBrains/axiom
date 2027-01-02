//! Backing for live and detached channel queues.

use abi::AxiomError;
use abi::channel::QUEUE_MESSAGES;
use alloc::boxed::Box;
use core::mem::MaybeUninit;
use object_arena::ObjectId;

use super::{Message, MessageQueue, NativeMessage, Payload};
use crate::memory::heap;
use crate::objects::jobs::{Charge, Charged, JobId};
use crate::objects::{HandleRef, ObjectArena};

struct Work {
    completion: Option<ObjectId>,
    next: Option<DetachedQueue>,
}

/// The charge and the work link occupy memory reserved at channel creation.
pub(super) struct Record<Q> {
    pub(super) queue: Q,
    charge: Option<Charge>,
    work: Option<Work>,
    #[cfg(feature = "job-recount")]
    recount_slot: usize,
}

impl<Q> Record<Q> {
    fn allocate(
        arena: &mut ObjectArena,
        (job, external_bytes): (JobId, usize),
        initialize: impl FnOnce(Box<MaybeUninit<Self>>) -> Result<Box<Self>, AxiomError>,
    ) -> Result<Box<Self>, AxiomError> {
        #[cfg(feature = "job-recount")]
        let recount_slot = arena.queue_recount.reserve()?;
        let stage = match arena.stage_in((job, size_of::<Self>() + external_bytes), || {
            initialize(heap::allocate_uninit()?)
        }) {
            Ok(stage) => stage,
            Err(error) => {
                #[cfg(feature = "job-recount")]
                arena.queue_recount.free(recount_slot);
                return Err(error);
            }
        };
        let Charged { mut value, charge } = stage.commit(arena);
        value.charge = Some(charge);
        #[cfg(feature = "job-recount")]
        {
            value.recount_slot = recount_slot;
        }
        Ok(value)
    }

    pub(super) fn free_in(mut self: Box<Self>, arena: &mut ObjectArena) {
        #[cfg(feature = "job-recount")]
        arena.queue_recount.free(self.recount_slot);
        let charge = self
            .charge
            .take()
            .unwrap_or_else(|| panic!("queue backing already refunded"));
        drop(self);
        arena.give_back(charge);
    }
}

impl<Q> Drop for Record<Q> {
    fn drop(&mut self) {
        assert!(
            self.work.is_none(),
            "a queue was dropped with detached work"
        );
    }
}

impl Record<MessageQueue> {
    pub(super) fn legacy(arena: &mut ObjectArena, job: JobId) -> Result<Box<Self>, AxiomError> {
        let slots = QUEUE_MESSAGES * size_of::<Message>();
        Self::allocate(arena, (job, slots), |backing| {
            let queue = heap::provision(slots, || MessageQueue::new(QUEUE_MESSAGES))
                .map_err(|_| AxiomError::OutOfMemory)?;
            assert_eq!(queue.backing_bytes(), slots, "legacy queue charge");
            Ok(Box::write(
                backing,
                Self {
                    queue,
                    charge: None,
                    work: None,
                    #[cfg(feature = "job-recount")]
                    recount_slot: usize::MAX,
                },
            ))
        })
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn backing_bytes(&self) -> usize {
        size_of::<Self>() + self.queue.backing_bytes()
    }
}

pub(crate) struct NativeQueue(Option<Box<Record<NativeMessages>>>);

impl NativeQueue {
    pub(super) const fn empty() -> Self {
        Self(None)
    }

    pub(super) fn allocate(arena: &mut ObjectArena, job: JobId) -> Result<Self, AxiomError> {
        Record::allocate(arena, (job, 0), |backing| Ok(Self::initialize(backing)))
            .map(|record| Self(Some(record)))
    }

    fn initialize(
        mut backing: Box<MaybeUninit<Record<NativeMessages>>>,
    ) -> Box<Record<NativeMessages>> {
        let record = backing.as_mut_ptr();
        // SAFETY: the box owns storage for the whole record, and a raw reference
        // to a field reads nothing.
        let charge = unsafe { &raw mut (*record).charge };
        // SAFETY: as above.
        let work = unsafe { &raw mut (*record).work };
        // SAFETY: as above.
        let head = unsafe { &raw mut (*record).queue.head };
        // SAFETY: as above.
        let len = unsafe { &raw mut (*record).queue.len };
        // SAFETY: as above.
        let home = unsafe { &raw mut (*record).queue.home };
        // SAFETY: the field is aligned, in the box, and not initialized yet.
        unsafe { charge.write(None) };
        // SAFETY: as above.
        unsafe { work.write(None) };
        // SAFETY: as above.
        unsafe { head.write(0) };
        // SAFETY: as above.
        unsafe { len.write(0) };
        // SAFETY: as above.
        unsafe { home.write(None) };

        // SAFETY: the array is part of the allocation and this points at its first slot.
        let slots = unsafe { (&raw mut (*record).queue.slots).cast::<Option<NativeMessage>>() };
        for index in 0..QUEUE_MESSAGES {
            // SAFETY: each offset is a distinct uninitialized slot of that array.
            unsafe { slots.wrapping_add(index).write(None) };
        }

        #[cfg(feature = "job-recount")]
        {
            // SAFETY: the raw reference only names the field in the box.
            let slot = unsafe { &raw mut (*record).recount_slot };
            // SAFETY: the aligned field is still uninitialized.
            unsafe { slot.write(usize::MAX) };
        }

        // SAFETY: every field and array element has been initialized once.
        unsafe { backing.assume_init() }
    }

    pub(crate) fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |record| record.queue.len)
    }

    pub(crate) fn front(&self) -> Option<&NativeMessage> {
        let queue = &self.0.as_ref()?.queue;
        queue.slots.get(queue.head)?.as_ref()
    }

    pub(crate) fn push_back(&mut self, message: NativeMessage) {
        let queue = &mut self
            .0
            .as_mut()
            .unwrap_or_else(|| panic!("a reader must own a queue"))
            .queue;
        assert!(queue.len < QUEUE_MESSAGES, "message did not have room");
        let tail = (queue.head + queue.len) % QUEUE_MESSAGES;
        let slot = queue
            .slots
            .get_mut(tail)
            .unwrap_or_else(|| panic!("message queue tail is within the ring"));
        *slot = Some(message);
        queue.len += 1;
    }

    pub(crate) fn pop_front(&mut self) -> Option<NativeMessage> {
        let queue = &mut self.0.as_mut()?.queue;
        let message = queue.slots.get_mut(queue.head)?.take()?;
        queue.head = (queue.head + 1) % QUEUE_MESSAGES;
        queue.len -= 1;
        Some(message)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &NativeMessage> {
        self.0
            .iter()
            .flat_map(|record| record.queue.slots.iter().flatten())
    }

    pub(super) fn take(
        &mut self,
        completion: Option<ObjectId>,
        home: Option<(ObjectId, ObjectId)>,
    ) -> Option<DetachedQueue> {
        let mut record = self.0.take()?;
        record.queue.home = home;
        Some(DetachedQueue::new(Backing::Native(record), completion))
    }

    pub(super) fn discard(self, arena: &mut ObjectArena) {
        if let Some(record) = self.0 {
            assert_eq!(record.queue.len, 0, "unshared channel queue is empty");
            record.free_in(arena);
        }
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn backing_bytes(&self) -> usize {
        usize::from(self.0.is_some()) * size_of::<Record<NativeMessages>>()
    }
}

struct NativeMessages {
    slots: [Option<NativeMessage>; QUEUE_MESSAGES],
    head: usize,
    len: usize,
    home: Option<(ObjectId, ObjectId)>,
}

impl NativeMessages {
    fn pop_reference(&mut self) -> Option<HandleRef> {
        while self.len != 0 {
            let index = (self.head + self.len - 1) % QUEUE_MESSAGES;
            let slot = self.slots.get_mut(index)?;
            let message = slot.as_mut()?;
            if let Some(index) = message.count.checked_sub(1) {
                message.count = index;
                return message
                    .transfers
                    .get(index)
                    .map(|entry| entry.queued_reference());
            }
            *slot = None;
            self.len -= 1;
        }
        None
    }
}

/// A queue that no longer belongs to the arena entry that created it.
/// Both variants own their backing, payer token, and remaining references.
#[must_use = "detached work must be drained and refunded"]
pub(crate) struct DetachedQueue(Backing);

enum Backing {
    Native(Box<Record<NativeMessages>>),
    Legacy(Box<Record<MessageQueue>>),
}

/// Payloads leave the queue under OBJECTS and are freed before its next reference.
pub(crate) struct QueuePayloads {
    payloads: [Payload; QUEUE_MESSAGES],
    // The refund guard drops after the payloads, in field order.
    #[cfg(feature = "job-recount")]
    refund: Option<super::recount::Detached>,
}

impl QueuePayloads {
    pub(crate) const EMPTY: Self = Self {
        payloads: [const { Payload::EMPTY }; QUEUE_MESSAGES],
        #[cfg(feature = "job-recount")]
        refund: None,
    };

    pub(crate) fn has_payload(&self) -> bool {
        self.payloads
            .iter()
            .any(|payload| !payload.as_slice().is_empty())
    }
}

impl DetachedQueue {
    pub(crate) fn payer(&self) -> JobId {
        let charge = match &self.0 {
            Backing::Native(record) => &record.charge,
            Backing::Legacy(record) => &record.charge,
        };
        charge
            .as_ref()
            .unwrap_or_else(|| panic!("detached queue has no charge"))
            .payer()
    }

    pub(super) fn legacy(record: Box<Record<MessageQueue>>, completion: Option<ObjectId>) -> Self {
        Self::new(Backing::Legacy(record), completion)
    }

    fn new(backing: Backing, completion: Option<ObjectId>) -> Self {
        let mut queue = Self(backing);
        *queue.work() = Some(Work {
            completion,
            next: None,
        });
        queue
    }

    /// Publishes backing in the hold that removed it from the endpoint.
    pub(crate) fn publish(_arena: &mut ObjectArena, queue: Option<Self>) -> Option<Self> {
        #[cfg(feature = "job-recount")]
        if let Some(queue) = &queue {
            let (slot, fixed, payload) = match &queue.0 {
                Backing::Native(record) => (
                    record.recount_slot,
                    size_of_val(record.as_ref()),
                    record
                        .queue
                        .slots
                        .iter()
                        .flatten()
                        .map(|message| message.payload.backing_bytes())
                        .sum(),
                ),
                Backing::Legacy(record) => (record.recount_slot, record.backing_bytes(), 0),
            };
            _arena
                .queue_recount
                .detach(slot, (queue.payer(), fixed, payload));
        }
        queue
    }

    pub(crate) fn link(
        &mut self,
        _arena: &mut ObjectArena,
        (next, batch): (Option<Self>, &mut QueuePayloads),
    ) -> bool {
        let carries = match &mut self.0 {
            Backing::Native(record) => {
                #[cfg(feature = "job-recount")]
                {
                    batch.refund = Some(super::recount::Detached::new());
                    _arena.queue_recount.clear_payload(record.recount_slot);
                }
                for (payload, message) in batch
                    .payloads
                    .iter_mut()
                    .zip(record.queue.slots.iter_mut().flatten())
                {
                    *payload = core::mem::replace(&mut message.payload, Payload::EMPTY);
                }
                record
                    .queue
                    .slots
                    .iter()
                    .flatten()
                    .any(|message| message.count != 0)
            }
            Backing::Legacy(record) => record.queue.queued_handles() != 0,
        };
        let work = self
            .work()
            .as_mut()
            .unwrap_or_else(|| panic!("the queue has no detached work"));
        debug_assert!(work.next.is_none(), "linking a queue twice");
        work.next = next;
        carries
    }

    /// Appends a later detachment from this marked thread's current syscall.
    pub(crate) fn append(&mut self, later: Self) {
        let mut queue = self;
        loop {
            let next = &mut queue
                .work()
                .as_mut()
                .unwrap_or_else(|| panic!("detached work"))
                .next;
            match next {
                Some(next) => queue = next,
                None => {
                    *next = Some(later);
                    break;
                }
            }
        }
    }

    fn work(&mut self) -> &mut Option<Work> {
        match &mut self.0 {
            Backing::Native(record) => &mut record.work,
            Backing::Legacy(record) => &mut record.work,
        }
    }

    pub(crate) fn pop(&mut self) -> Option<(HandleRef, Option<ObjectId>)> {
        let completion = self
            .work()
            .as_ref()
            .unwrap_or_else(|| panic!("the queue has no detached work"))
            .completion;
        let reference = match &mut self.0 {
            Backing::Native(record) => record.queue.pop_reference(),
            Backing::Legacy(record) => record
                .queue
                .pop_back_handle()
                .map(|entry| entry.queued_reference()),
        }?;
        Some((reference, completion))
    }

    pub(crate) fn free(mut self, arena: &mut ObjectArena) -> Option<Self> {
        let empty = match &self.0 {
            Backing::Native(record) => record.queue.len == 0,
            Backing::Legacy(record) => record.queue.is_empty(),
        };
        assert!(empty, "a freed queue still contains messages");
        let next = self.work().take().and_then(|work| work.next);
        match self.0 {
            Backing::Native(mut record) => {
                if let Some(home) = record.queue.home.take() {
                    #[cfg(feature = "job-recount")]
                    let slot = record.recount_slot;
                    let Some(spare) = restore(arena, home, record) else {
                        #[cfg(feature = "job-recount")]
                        arena.queue_recount.restore(slot);
                        return next;
                    };
                    record = spare;
                }
                record.free_in(arena);
            }
            Backing::Legacy(record) => record.free_in(arena),
        }
        next
    }

    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn chain_backing_bytes(&self) -> usize {
        let mut next = Some(self);
        let mut fixed = 0;
        while let Some(queue) = next {
            let (bytes, work) = match &queue.0 {
                Backing::Native(record) => (size_of_val(record.as_ref()), &record.work),
                Backing::Legacy(record) => (record.backing_bytes(), &record.work),
            };
            fixed += bytes;
            next = work.as_ref().and_then(|work| work.next.as_ref());
        }
        fixed
    }

    #[cfg(feature = "test-smp-holds")]
    pub(crate) fn references(&self) -> usize {
        match &self.0 {
            Backing::Native(record) => record
                .queue
                .slots
                .iter()
                .flatten()
                .map(|message| message.count)
                .sum(),
            Backing::Legacy(record) => record.queue.queued_handles(),
        }
    }

    #[cfg(feature = "test-smp-holds")]
    pub(crate) fn chain_references(&self) -> usize {
        let work = match &self.0 {
            Backing::Native(record) => &record.work,
            Backing::Legacy(record) => &record.work,
        };
        self.references()
            + work
                .as_ref()
                .and_then(|work| work.next.as_ref())
                .map_or(0, Self::chain_references)
    }
}

/// A surviving end keeps both fixed rings, even after one side stops receiving.
fn restore(
    arena: &ObjectArena,
    (id, peer): (ObjectId, ObjectId),
    record: Box<Record<NativeMessages>>,
) -> Option<Box<Record<NativeMessages>>> {
    let Some(end) = super::endpoint(arena, id).or_else(|| super::endpoint(arena, peer)) else {
        return Some(record);
    };
    let super::Messages::Native(owner) = &end.messages else {
        panic!("the saved generation names a native pair");
    };
    let side = if end.peer == id {
        owner.side.other()
    } else {
        owner.side
    };
    let mut pair = owner.control.lock();
    let queue = &mut pair.end_mut(side).queue.0;
    assert!(queue.is_none(), "a detached ring was already returned");
    *queue = Some(record);
    None
}
