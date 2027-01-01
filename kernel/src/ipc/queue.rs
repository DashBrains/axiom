//! Backing for live and detached channel queues.

use abi::AxiomError;
use abi::channel::QUEUE_MESSAGES;
use alloc::boxed::Box;
use object_arena::ObjectId;

use super::{Message, MessageQueue, NativeMessage, Payload};
use crate::memory::heap;
use crate::objects::jobs::{Charge, Charged};
use crate::objects::{self, HandleRef, ObjectArena};
use crate::scheduler;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Call(ObjectId),
    KernelCall,
    Reaper,
}

/// The driver and the process teardown whose last-close links it must preserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseContext {
    owner: Owner,
    completion: Option<ObjectId>,
}

impl ReleaseContext {
    pub(crate) fn current(completion: Option<ObjectId>) -> Self {
        let owner = if completion.is_some() {
            Owner::Reaper
        } else if scheduler::is_kernel_thread() {
            Owner::KernelCall
        } else {
            Owner::Call(scheduler::current_thread())
        };
        Self { owner, completion }
    }
}

struct Work {
    context: ReleaseContext,
    next: Option<DetachedQueue>,
}

/// The charge and the work link occupy memory reserved at channel creation.
pub(super) struct Record<Q> {
    pub(super) queue: Q,
    charge: Charge,
    work: Option<Work>,
}

impl<Q> Record<Q> {
    fn allocate(
        arena: &mut ObjectArena,
        external_bytes: usize,
        make_queue: impl FnOnce() -> Result<Q, AxiomError>,
    ) -> Result<Box<Self>, AxiomError> {
        let stage = arena.stage(size_of::<Self>() + external_bytes, || {
            let backing = heap::allocate_uninit()?;
            Ok::<_, AxiomError>((backing, make_queue()?))
        })?;
        let Charged {
            value: (backing, queue),
            charge,
        } = stage.commit(arena);
        Ok(Box::write(
            backing,
            Self {
                queue,
                charge,
                work: None,
            },
        ))
    }

    pub(super) fn free_in(self: Box<Self>, arena: &mut ObjectArena) {
        arena.give_back(self.deallocate());
    }

    #[expect(
        clippy::boxed_local,
        reason = "the allocation must be freed before refund"
    )]
    fn deallocate(self: Box<Self>) -> Charge {
        let Self {
            queue,
            charge,
            work,
        } = *self;
        assert!(work.is_none(), "a freed queue still owns detached work");
        drop(queue);
        charge
    }
}

impl Record<MessageQueue> {
    pub(super) fn legacy(arena: &mut ObjectArena) -> Result<Box<Self>, AxiomError> {
        let slots = QUEUE_MESSAGES * size_of::<Message>();
        Self::allocate(arena, slots, || {
            let queue = heap::provision(|| MessageQueue::new(QUEUE_MESSAGES))
                .map_err(|_| AxiomError::OutOfMemory)?;
            assert_eq!(queue.backing_bytes(), slots, "legacy queue charge");
            Ok(queue)
        })
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn backing_bytes(&self) -> usize {
        size_of::<Self>() + self.queue.backing_bytes()
    }
}

pub(crate) struct NativeQueue(Option<Box<Record<NativeMessages>>>);

impl NativeQueue {
    pub(super) fn allocate(arena: &mut ObjectArena) -> Result<Self, AxiomError> {
        Record::allocate(arena, 0, || Ok(NativeMessages::new())).map(|record| Self(Some(record)))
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

    pub(super) fn take(&mut self, context: ReleaseContext) -> Option<DetachedQueue> {
        self.0
            .take()
            .map(|record| DetachedQueue::new(Backing::Native(record), context))
    }

    pub(super) fn discard(self, arena: &mut ObjectArena) {
        if let Some(record) = self.0 {
            assert_eq!(record.queue.len, 0, "unshared channel queue is empty");
            record.free_in(arena);
        }
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn backing_bytes(&self) -> usize {
        usize::from(self.0.is_some()) * size_of::<Record<NativeMessages>>()
    }
}

struct NativeMessages {
    slots: [Option<NativeMessage>; QUEUE_MESSAGES],
    head: usize,
    len: usize,
}

impl NativeMessages {
    fn new() -> Self {
        Self {
            slots: [const { None }; QUEUE_MESSAGES],
            head: 0,
            len: 0,
        }
    }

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
pub(crate) struct DetachedQueue(Backing);

enum Backing {
    Native(Box<Record<NativeMessages>>),
    Legacy(Box<Record<MessageQueue>>),
}

impl DetachedQueue {
    pub(super) fn legacy(record: Box<Record<MessageQueue>>, context: ReleaseContext) -> Self {
        Self::new(Backing::Legacy(record), context)
    }

    fn new(backing: Backing, context: ReleaseContext) -> Self {
        let mut queue = Self(backing);
        *queue.work() = Some(Work {
            context,
            next: None,
        });
        queue
    }

    pub(crate) fn link(&mut self, next: Option<Self>) {
        if let Backing::Native(record) = &mut self.0 {
            // Return the message bytes before closing any carried handle.
            for message in record.queue.slots.iter_mut().flatten() {
                drop(core::mem::replace(&mut message.payload, Payload::EMPTY));
            }
        }
        let work = self
            .work()
            .as_mut()
            .unwrap_or_else(|| panic!("the detached queue needs an owner"));
        debug_assert!(work.next.is_none(), "linking a queue twice");
        work.next = next;
    }

    fn work(&mut self) -> &mut Option<Work> {
        match &mut self.0 {
            Backing::Native(record) => &mut record.work,
            Backing::Legacy(record) => &mut record.work,
        }
    }

    pub(crate) fn pop(&mut self, driver: ReleaseContext) -> Option<(HandleRef, Option<ObjectId>)> {
        let context = self
            .work()
            .as_ref()
            .unwrap_or_else(|| panic!("the detached queue needs an owner"))
            .context;
        debug_assert_eq!(context, driver);
        let reference = match &mut self.0 {
            Backing::Native(record) => record.queue.pop_reference(),
            Backing::Legacy(record) => record
                .queue
                .pop_back_handle()
                .map(|entry| entry.queued_reference()),
        }?;
        Some((reference, context.completion))
    }

    pub(crate) fn free(mut self) -> Option<Self> {
        let next = self.work().take().and_then(|work| work.next);
        let charge = match self.0 {
            Backing::Native(record) => record.deallocate(),
            Backing::Legacy(record) => record.deallocate(),
        };
        objects::with_objects(|arena, _| arena.give_back(charge));
        next
    }

    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn chain_backing_bytes(&self) -> usize {
        let mut next = Some(self);
        let mut total = 0;
        while let Some(queue) = next {
            let (bytes, work) = match &queue.0 {
                Backing::Native(record) => (size_of_val(record.as_ref()), &record.work),
                Backing::Legacy(record) => (record.backing_bytes(), &record.work),
            };
            total += bytes;
            next = work.as_ref().and_then(|work| work.next.as_ref());
        }
        total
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
}
