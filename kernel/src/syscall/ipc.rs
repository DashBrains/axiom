//! Channel syscalls: `channel`, `send`, `receive`, and `wait_any`.
//!
//! Each validates in the usual order (U6): handles through the caller's own
//! table (slot, generation, kind, rights), then counts and lengths, then
//! user memory, and only then changes anything. A refused `send` queues
//! nothing and takes no reference; a refused `receive` leaves the message
//! queued and the caller's table as it was.

use abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT};
use abi::process::Grant;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{Read, UserSlice, Write};
use super::{user_handle, with_own_handles};
use crate::devices;
use crate::ipc::{self, Message, Transfer};
use crate::objects::{
    Object, ObjectArena, ProcessHandles, arena_error, drop_reference, undo_insert,
};
use crate::scheduler::{self, Block, clock};

/// Bytes a handle takes in user memory.
const HANDLE_SIZE: usize = 4;

/// `channel()`: both handles in one value, the first in the low half.
pub(super) fn channel(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        let (first, second) = ipc::open_pair(arena, handles)?;
        Ok(u64::from(first.to_raw()) | (u64::from(second.to_raw()) << 32))
    })
}

/// The transfers that carry an endpoint.
fn endpoints(transfers: &[Transfer]) -> impl Iterator<Item = &Transfer> {
    transfers
        .iter()
        .filter(|transfer| transfer.kind == ObjectKind::Channel)
}

/// How many endpoints `transfers` carry.
fn carried_endpoints(transfers: &[Transfer]) -> Result<u16, AxiomError> {
    u16::try_from(endpoints(transfers).count()).map_err(|_| AxiomError::InvalidArgument)
}

/// `send(endpoint, pointer, length, grants, grant_count)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn send(
    caller: ObjectId,
    endpoint: u64,
    pointer: u64,
    length: u64,
    grants_pointer: u64,
    grant_count: u64,
) -> Result<u64, AxiomError> {
    let endpoint = user_handle(endpoint)?;
    with_own_handles(caller, |_, handles| {
        handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::WRITE))
    })?;
    let length = usize::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_BYTES)
        .ok_or(AxiomError::InvalidArgument)?;
    let count = usize::try_from(grant_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    let message = UserSlice::<Read>::new_unless_empty(pointer, length as u64)?;
    let grant_records =
        UserSlice::<Read>::new_unless_empty(grants_pointer, (count * Grant::SIZE) as u64)?;

    let mut bytes_buffer = [0u8; MAX_BYTES];
    let bytes = message.read_to(&mut bytes_buffer)?;
    let mut records_buffer = [0u8; MAX_HANDLES * Grant::SIZE];
    let records = grant_records.read_to(&mut records_buffer)?;
    let mut grants = [None; MAX_HANDLES];
    let (records, _) = records.as_chunks::<{ Grant::SIZE }>();
    for (record, grant) in records.iter().zip(grants.iter_mut()) {
        *grant = Some(Grant::decode(record).ok_or(AxiomError::InvalidArgument)?);
    }

    with_own_handles(caller, |arena, handles| {
        let id = handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::WRITE))?;
        let peer = arena.get(id).map_err(arena_error)?.as_channel()?.peer();

        let transfers = resolve_transfers(handles, &grants)?;
        let transfers = transfers.get(..count).ok_or(AxiomError::InvalidArgument)?;
        check_room(arena, peer, transfers)?;
        retain_all(arena, transfers)?;
        enqueue(arena, peer, Outgoing { bytes, transfers })
    })
}

/// The handles a `send` grants, checked against the sender's table: each
/// must hold `DUPLICATE` and every granted right. Takes no reference.
fn resolve_transfers(
    handles: &ProcessHandles,
    grants: &[Option<Grant>; MAX_HANDLES],
) -> Result<[Transfer; MAX_HANDLES], AxiomError> {
    let mut transfers = [Transfer::default(); MAX_HANDLES];
    for (grant, transfer) in grants.iter().flatten().zip(transfers.iter_mut()) {
        let (kind, held, object) = handles.resolve(grant.handle)?;
        if !held.contains(Rights::DUPLICATE) || !held.contains(grant.rights) {
            return Err(AxiomError::AccessDenied);
        }
        *transfer = Transfer {
            id: object,
            kind,
            rights: grant.rights,
        };
    }

    Ok(transfers)
}

/// Checks that `peer`'s queue can take a message carrying `transfers`.
/// Only an endpoint that holds no endpoints can travel, an endpoint cannot
/// sit in its own queue, and an endpoint in a queue takes no endpoints.
fn check_room(
    arena: &ObjectArena,
    peer: ObjectId,
    transfers: &[Transfer],
) -> Result<(), AxiomError> {
    let carried = carried_endpoints(transfers)?;
    let queue_owner = ipc::endpoint(arena, peer).ok_or(AxiomError::PeerClosed)?;
    if queue_owner.queue().is_full() {
        return Err(AxiomError::Busy);
    }
    if carried > 0 && queue_owner.queued_in() > 0 {
        return Err(AxiomError::Busy);
    }

    for transfer in endpoints(transfers) {
        if transfer.id == peer {
            return Err(AxiomError::InvalidArgument);
        }
        let sent = arena.get(transfer.id).map_err(arena_error)?.as_channel()?;
        if sent.holds() > 0 {
            return Err(AxiomError::Busy);
        }
    }

    Ok(())
}

/// Takes a reference for each transfer, all or nothing. Every handle was
/// checked before any reference is taken.
fn retain_all(arena: &mut ObjectArena, transfers: &[Transfer]) -> Result<(), AxiomError> {
    for (taken, transfer) in transfers.iter().enumerate() {
        if let Err(error) = arena.retain(transfer.id) {
            // Give back the references taken so far; each object still has
            // the sender's, so none is destroyed.
            for earlier in transfers.iter().take(taken) {
                drop_reference(arena, earlier.id);
            }
            return Err(arena_error(error));
        }
    }

    Ok(())
}

/// The bytes and handles of a message being sent.
struct Outgoing<'a> {
    bytes: &'a [u8],
    transfers: &'a [Transfer],
}

/// Queues the message on `peer`, now that its room and references are
/// checked, and marks the endpoints among its handles as queued.
fn enqueue(
    arena: &mut ObjectArena,
    peer: ObjectId,
    outgoing: Outgoing<'_>,
) -> Result<u64, AxiomError> {
    let Outgoing { bytes, transfers } = outgoing;
    let carried = carried_endpoints(transfers)?;
    let peer = ipc::endpoint_mut(arena, peer).ok_or(AxiomError::PeerClosed)?;
    // Lengths and room were checked above, so this succeeds.
    peer.queue_mut()
        .push(bytes, transfers)
        .map_err(|_| AxiomError::Busy)?;
    peer.add_holds(carried);
    peer.wake();

    for transfer in endpoints(transfers) {
        if let Some(sent) = ipc::endpoint_mut(arena, transfer.id) {
            sent.enter_queue();
        }
    }
    Ok(0)
}

/// A `receive` in progress: the endpoint, the waiting thread's slot, and the
/// user buffers it fills.
struct Receive {
    endpoint: Handle,
    slot: usize,
    bytes: UserSlice<Write>,
    handles: UserSlice<Write>,
}

/// `receive(endpoint, pointer, length, handles, handle_count)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn receive(
    caller: ObjectId,
    endpoint: u64,
    pointer: u64,
    length: u64,
    handles_pointer: u64,
    handle_count: u64,
) -> Result<u64, AxiomError> {
    let endpoint = user_handle(endpoint)?;
    with_own_handles(caller, |_, handles| {
        handles.get(endpoint, Access::new(ObjectKind::Channel, Rights::READ))
    })?;
    let count = usize::try_from(handle_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    let receive = Receive {
        endpoint,
        slot: scheduler::current_slot(),
        bytes: UserSlice::new_unless_empty(pointer, length)?,
        handles: UserSlice::new_unless_empty(handles_pointer, (count * HANDLE_SIZE) as u64)?,
    };

    loop {
        let taken = with_own_handles(caller, |arena, handles| receive.take(arena, handles))?;
        match taken {
            Some((message, received)) => return receive.deliver(&message, &received),
            None => scheduler::block_current(Block::Message { deadline: u64::MAX }),
        }
    }
}

impl Receive {
    /// Takes the first queued message and moves its handles into the
    /// caller's table, all or nothing. With no message, registers the
    /// caller as a waiter and returns `None`.
    fn take(
        &self,
        arena: &mut ObjectArena,
        handles: &mut ProcessHandles,
    ) -> Result<Option<(Message, [Handle; MAX_HANDLES])>, AxiomError> {
        let id = handles.get(
            self.endpoint,
            Access::new(ObjectKind::Channel, Rights::READ),
        )?;
        let endpoint = arena.get(id).map_err(arena_error)?.as_channel()?;
        let peer = endpoint.peer();
        let front = endpoint.queue().front().copied();

        let Some(message) = front else {
            if ipc::endpoint(arena, peer).is_none() {
                return Err(AxiomError::PeerClosed);
            }
            scheduler::prepare_message_wait();
            if let Some(endpoint) = ipc::endpoint_mut(arena, id) {
                endpoint.add_waiter(self.slot);
            }
            return Ok(None);
        };
        let handle_capacity = self.handles.len() / HANDLE_SIZE;
        if message.bytes().len() > self.bytes.len() || message.handles().len() > handle_capacity {
            return Err(AxiomError::InvalidArgument);
        }

        let received = insert_received(handles, &message)?;
        let carried = carried_endpoints(message.handles())?;
        if let Some(endpoint) = ipc::endpoint_mut(arena, id) {
            endpoint.queue_mut().pop();
            endpoint.remove_holds(carried);
        }
        for transfer in endpoints(message.handles()) {
            if let Some(moved) = ipc::endpoint_mut(arena, transfer.id) {
                moved.leave_queue();
            }
        }
        Ok(Some((message, received)))
    }

    /// Copies a received message and its new handles to the user buffers.
    /// Returns the byte count in the low half and the handle count in the
    /// high half.
    fn deliver(
        &self,
        message: &Message,
        received: &[Handle; MAX_HANDLES],
    ) -> Result<u64, AxiomError> {
        let bytes = message.bytes();
        let count = message.handles().len();

        let mut encoded = [0u8; MAX_HANDLES * HANDLE_SIZE];
        let (slots, _) = encoded.as_chunks_mut::<HANDLE_SIZE>();
        for (handle, slot) in received.iter().take(count).zip(slots.iter_mut()) {
            *slot = handle.to_raw().to_le_bytes();
        }
        let encoded = encoded
            .get(..count * HANDLE_SIZE)
            .ok_or(AxiomError::InvalidArgument)?;

        self.bytes.write_from(bytes)?;
        self.handles.write_from(encoded)?;
        Ok(bytes.len() as u64 | ((count as u64) << 32))
    }
}

/// Inserts the message's handles into the caller's table, moving the
/// references the message owns. All or nothing.
fn insert_received(
    handles: &mut ProcessHandles,
    message: &Message,
) -> Result<[Handle; MAX_HANDLES], AxiomError> {
    let mut received = [Handle::from_raw(0); MAX_HANDLES];
    for (index, transfer) in message.handles().iter().enumerate() {
        let access = Access::new(transfer.kind, transfer.rights);
        match handles.insert(access, transfer.id) {
            Ok(handle) => {
                if let Some(slot) = received.get_mut(index) {
                    *slot = handle;
                }
            }
            Err(error) => {
                for &handle in received.iter().take(index) {
                    undo_insert(handles, handle);
                }
                return Err(error);
            }
        }
    }

    Ok(received)
}

/// The outcome of one pass over a `wait_any` set.
enum Wait {
    Ready(usize),
    /// Nothing is ready; `polls_device` if the set holds the network
    /// device, which has no interrupt to wake a waiter.
    Pending {
        polls_device: bool,
    },
}

/// The handles of a `wait_any` and the slot of the waiting thread.
struct WaitSet<'a> {
    handles: &'a [Handle],
    slot: usize,
}

impl WaitSet<'_> {
    /// Checks every handle (on every pass, before anything waits), then
    /// returns the first ready entry. When none is ready, registers the
    /// caller as a waiter on each endpoint; otherwise withdraws it.
    fn poll(&self, arena: &mut ObjectArena, handles: &ProcessHandles) -> Result<Wait, AxiomError> {
        let mut ids = [ObjectId::from_raw(0); MAX_WAIT];
        for (&handle, id) in self.handles.iter().zip(ids.iter_mut()) {
            let (kind, _, _) = handles.resolve(handle)?;
            if kind != ObjectKind::Channel && kind != ObjectKind::NetDevice {
                return Err(AxiomError::WrongKind);
            }
            *id = handles.get(handle, Access::new(kind, Rights::READ))?;
        }
        let ids = ids
            .get(..self.handles.len())
            .ok_or(AxiomError::InvalidArgument)?;

        let mut polls_device = false;
        let mut ready = None;
        for (index, &id) in ids.iter().enumerate() {
            let is_ready = match arena.get(id).map_err(arena_error)? {
                Object::Channel(endpoint) => {
                    endpoint.has_message() || ipc::endpoint(arena, endpoint.peer()).is_none()
                }
                // A polled device: `NET` comes after `OBJECTS`.
                Object::NetDevice => {
                    polls_device = true;
                    devices::net::ready()
                }
                Object::Console
                | Object::KernelTask
                | Object::Heap
                | Object::Process(_)
                | Object::Thread(_)
                | Object::AddressSpace(_)
                | Object::File(_)
                | Object::Directory(_) => return Err(AxiomError::WrongKind),
            };
            if is_ready {
                ready = Some(index);
                break;
            }
        }

        if ready.is_none() {
            scheduler::prepare_message_wait();
        }
        for &id in ids {
            let Some(endpoint) = ipc::endpoint_mut(arena, id) else {
                continue;
            };
            match ready {
                Some(_) => endpoint.remove_waiter(self.slot),
                None => endpoint.add_waiter(self.slot),
            }
        }

        match ready {
            Some(index) => Ok(Wait::Ready(index)),
            None => Ok(Wait::Pending { polls_device }),
        }
    }

    /// Withdraws the caller as a waiter from every endpoint in the set.
    fn withdraw(&self, arena: &mut ObjectArena, handles: &ProcessHandles) {
        for &handle in self.handles {
            let Ok((_, _, id)) = handles.resolve(handle) else {
                continue;
            };
            if let Some(endpoint) = ipc::endpoint_mut(arena, id) {
                endpoint.remove_waiter(self.slot);
            }
        }
    }
}

/// `wait_any(handles, count, timeout)`: the index of the first endpoint
/// with a message or without a peer.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn wait_any(
    caller: ObjectId,
    pointer: u64,
    count: u64,
    timeout: u64,
) -> Result<u64, AxiomError> {
    let count = usize::try_from(count)
        .ok()
        .filter(|count| (1..=MAX_WAIT).contains(count))
        .ok_or(AxiomError::InvalidArgument)?;
    let source = UserSlice::<Read>::new(pointer, (count * HANDLE_SIZE) as u64)?;

    let mut raw_buffer = [0u8; MAX_WAIT * HANDLE_SIZE];
    let raw = source.read_to(&mut raw_buffer)?;
    let mut set = [Handle::from_raw(0); MAX_WAIT];
    let (words, _) = raw.as_chunks::<HANDLE_SIZE>();
    for (word, handle) in words.iter().zip(set.iter_mut()) {
        *handle = Handle::from_raw(u32::from_le_bytes(*word));
    }
    let set = WaitSet {
        handles: set.get(..count).ok_or(AxiomError::InvalidArgument)?,
        slot: scheduler::current_slot(),
    };

    let deadline = match timeout {
        FOREVER => FOREVER,
        ticks => clock::ticks().saturating_add(ticks),
    };
    loop {
        let wait = with_own_handles(caller, |arena, handles| set.poll(arena, handles))?;
        let polls_device = match wait {
            Wait::Ready(index) => return Ok(index as u64),
            Wait::Pending { polls_device } => polls_device,
        };

        if deadline != FOREVER && clock::ticks() >= deadline {
            with_own_handles(caller, |arena, handles| {
                set.withdraw(arena, handles);
                Ok(())
            })?;
            return Err(AxiomError::TimedOut);
        }

        // The device has no interrupt to wake a waiter: poll it again after
        // `POLL_TICKS`.
        let wake = if polls_device {
            deadline.min(clock::ticks().saturating_add(devices::net::POLL_TICKS))
        } else {
            deadline
        };
        scheduler::block_current(Block::Message { deadline: wake });
    }
}
