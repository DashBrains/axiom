//! Channel syscalls and readiness waits.
//!
//! Each validates in the usual order (U6): handles through the caller's own
//! table (slot, generation, kind, rights), then counts and lengths, then
//! user memory, and only then changes anything. A refused `send` queues
//! nothing and takes no reference; a refused `receive` leaves the message
//! queued and the caller's table as it was. Grant and wait records are
//! copied once, and every later check uses that copy.

use abi::channel::{FOREVER, MAX_BYTES, MAX_HANDLES, MAX_WAIT, WaitCondition, WaitEntry};
use abi::process::Grant;
use abi::version::Version;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::user_memory::{
    CheckedBuffer, PagesPresent, Read, Record, Round, Stop, UserBuffer, Write, complete, copy_in,
};
use super::{check_granted_rights, user_handle, with_own_handles};
use crate::devices;
use crate::ipc::{self, Interest, Message, Transfer};
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::{
    Object, ObjectArena, ProcessHandles, arena_error, drop_reference, undo_insert,
};
use crate::process::{self, check_can_leave, copied_rights};
use crate::scheduler::{Block, clock};

/// Bytes a handle takes in user memory.
const HANDLE_SIZE: usize = 4;

/// `channel()`: both handles in one value, the first in the low half.
pub(super) fn channel(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        let (first, second) = ipc::open_pair(arena, handles, None)?;
        Ok(u64::from(first.to_raw()) | (u64::from(second.to_raw()) << 32))
    })
}

/// The transfers that carry an endpoint.
pub(super) fn endpoints(transfers: &[Transfer]) -> impl Iterator<Item = &Transfer> {
    transfers
        .iter()
        .filter(|transfer| transfer.kind == ObjectKind::Channel)
}

/// How many endpoints `transfers` carry.
pub(super) fn carried_endpoints(transfers: &[Transfer]) -> Result<u16, AxiomError> {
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
) -> Result<u64, CallError> {
    let endpoint = user_handle(endpoint)?;
    let sender = Access::new(ObjectKind::Channel, Rights::WRITE);
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(endpoint, sender)?;
        arena.get(id).map_err(arena_error)?.as_channel()?.queue()?;
        Ok(())
    })?;
    let length = usize::try_from(length)
        .ok()
        .filter(|&length| length <= MAX_BYTES)
        .ok_or(AxiomError::InvalidArgument)?;
    let count = usize::try_from(grant_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    let message = UserBuffer::<Read>::new_unless_empty(pointer, length as u64)?;
    let grant_records =
        UserBuffer::<Read>::new_unless_empty(grants_pointer, (count * Grant::SIZE) as u64)?;

    let mut records = [0u8; MAX_HANDLES * Grant::SIZE];
    let copied = Record {
        source: grant_records,
        destination: &mut records,
        deadline: NEVER,
    };
    copy_in(caller, copied, |handles| {
        handles.get(endpoint, sender).map(|_| ())
    })?;
    let mut grants = [None; MAX_HANDLES];
    let (records, _) = records.as_chunks::<{ Grant::SIZE }>();
    for (record, grant) in records.iter().zip(grants.iter_mut()).take(count) {
        *grant = Some(Grant::decode(record).ok_or(AxiomError::InvalidArgument)?);
    }
    check_granted_rights(caller, grants.iter().flatten().map(|grant| grant.rights))?;

    let mut buffer = [0u8; MAX_BYTES];
    complete(caller, |round| {
        let Round {
            arena,
            handles,
            memory,
            ..
        } = round;
        let id = handles.get(endpoint, sender)?;
        let message = memory.check(arena, &message)?;
        let transfers =
            resolve_transfers(arena, handles, process::version(arena, caller)?, &grants)?;
        let transfers = transfers.get(..count).ok_or(AxiomError::InvalidArgument)?;
        let peer = arena.get(id).map_err(arena_error)?.as_channel()?.peer();
        check_room(arena, peer, transfers)?;
        let present = memory.ready()?;

        let bytes = message.read_to(&present, &mut buffer)?;
        retain_all(arena, transfers)?;
        Ok(enqueue(arena, peer, Outgoing { bytes, transfers })?)
    })
}

/// The handles a `send` grants, checked against the sender's table: each
/// must hold `DUPLICATE`, `TRANSFER`, and every granted right. Takes no reference.
#[expect(
    clippy::too_many_arguments,
    reason = "legacy grants need the source table, channel rules and caller version"
)]
fn resolve_transfers(
    arena: &ObjectArena,
    handles: &ProcessHandles,
    version: Version,
    grants: &[Option<Grant>; MAX_HANDLES],
) -> Result<[Transfer; MAX_HANDLES], AxiomError> {
    let mut transfers = [Transfer::default(); MAX_HANDLES];
    for (grant, transfer) in grants.iter().flatten().zip(transfers.iter_mut()) {
        let (kind, held, object) = handles.resolve(grant.handle)?;
        if !held.contains(Rights::DUPLICATE | Rights::TRANSFER | grant.rights) {
            return Err(AxiomError::AccessDenied);
        }
        ipc::check_copy(arena, object, grant.rights)?;
        check_can_leave(kind)?;
        *transfer = Transfer {
            id: object,
            kind,
            rights: copied_rights(version, held, grant.rights),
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
    if queue_owner.queue()?.is_full() {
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
    peer.queue_mut()?
        .push(bytes, transfers)
        .map_err(|_| AxiomError::Busy)?;
    peer.add_holds(carried);
    peer.wake(Interest::Message);

    for transfer in transfers {
        ipc::add_copy(arena, transfer.id, transfer.rights);
    }
    for transfer in endpoints(transfers) {
        if let Some(sent) = ipc::endpoint_mut(arena, transfer.id) {
            sent.enter_queue();
        }
    }
    Ok(0)
}

/// `receive(endpoint, pointer, length, handles, handle_count)`: waits for a
/// message, then takes the first one and moves its handles into the caller's
/// table, all or nothing. Returns the byte count in the low half and the
/// handle count in the high half.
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
) -> Result<u64, CallError> {
    let endpoint = user_handle(endpoint)?;
    let receiver = Access::new(ObjectKind::Channel, Rights::READ);
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(endpoint, receiver)?;
        arena.get(id).map_err(arena_error)?.as_channel()?.queue()?;
        Ok(())
    })?;
    let count = usize::try_from(handle_count)
        .ok()
        .filter(|&count| count <= MAX_HANDLES)
        .ok_or(AxiomError::InvalidArgument)?;
    let byte_buffer = UserBuffer::<Write>::new_unless_empty(pointer, length)?;
    let handle_buffer =
        UserBuffer::<Write>::new_unless_empty(handles_pointer, (count * HANDLE_SIZE) as u64)?;

    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            memory,
        } = round;
        let id = handles.get(endpoint, receiver)?;
        let bytes_out = memory.check(arena, &byte_buffer)?;
        let handles_out = memory.check(arena, &handle_buffer)?;
        let Some(message) = front(arena, id)? else {
            memory.settled()?;
            wait.register(arena, (id, Event::Channel(Interest::Message)));
            return Err(Stop::Event(Block::Message { deadline: FOREVER }));
        };
        if message.bytes().len() > bytes_out.len() || message.handles().len() > count {
            return Err(AxiomError::InvalidArgument.into());
        }
        if message.handles().len() > free_slots(handles) {
            return Err(AxiomError::OutOfMemory.into());
        }
        let present = memory.ready()?;

        let received = insert_received::<MAX_HANDLES>(handles, message.handles())?;
        take_front(arena, id, &message)?;
        // The bytes come first, so the handles win where the buffers overlap.
        bytes_out.write_from(&present, message.bytes())?;
        let received = received.iter().take(message.handles().len());
        write_handles(&handles_out, &present, received)?;
        Ok(message.bytes().len() as u64 | ((message.handles().len() as u64) << 32))
    })
}

/// The first message queued on the endpoint `id`, or `None` if one can still
/// come.
///
/// # Errors
///
/// `PeerClosed` if no message is queued and none can come.
fn front(arena: &ObjectArena, id: ObjectId) -> Result<Option<Message>, AxiomError> {
    let endpoint = arena.get(id).map_err(arena_error)?.as_channel()?;
    if let Some(message) = endpoint.queue()?.front() {
        return Ok(Some(*message));
    }
    if ipc::endpoint(arena, endpoint.peer()).is_none() {
        return Err(AxiomError::PeerClosed);
    }

    Ok(None)
}

/// Removes `message`, the first one queued on the endpoint `id`, and marks
/// the endpoints among its handles as no longer queued.
fn take_front(arena: &mut ObjectArena, id: ObjectId, message: &Message) -> Result<(), AxiomError> {
    let carried = carried_endpoints(message.handles())?;
    if let Some(endpoint) = ipc::endpoint_mut(arena, id) {
        endpoint.queue_mut()?.pop();
        endpoint.remove_holds(carried);
        endpoint.wake(Interest::Room);
    }
    for transfer in endpoints(message.handles()) {
        if let Some(moved) = ipc::endpoint_mut(arena, transfer.id) {
            moved.leave_queue();
        }
    }
    Ok(())
}

/// How many more handles fit in `handles`.
pub(super) fn free_slots(handles: &ProcessHandles) -> usize {
    handles.free_slots()
}

/// Writes the raw values of `handles` to the caller's handle buffer.
fn write_handles<'a>(
    destination: &CheckedBuffer<'_, Write>,
    present: &PagesPresent<'_>,
    handles: impl ExactSizeIterator<Item = &'a Handle>,
) -> Result<(), AxiomError> {
    let mut encoded = [0u8; MAX_HANDLES * HANDLE_SIZE];
    let length = handles.len() * HANDLE_SIZE;
    let (slots, _) = encoded.as_chunks_mut::<HANDLE_SIZE>();
    for (handle, slot) in handles.zip(slots.iter_mut()) {
        *slot = handle.to_raw().to_le_bytes();
    }
    let encoded = encoded.get(..length).ok_or(AxiomError::InvalidArgument)?;

    destination.write_from(present, encoded)
}

/// Inserts the message's handles into the caller's table, moving the
/// references the message owns. All or nothing.
pub(super) fn insert_received<const N: usize>(
    handles: &mut ProcessHandles,
    transfers: &[Transfer],
) -> Result<[Handle; N], AxiomError> {
    let mut received = [Handle::from_raw(0); N];
    if transfers.len() > N {
        return Err(AxiomError::InvalidArgument);
    }
    for (index, transfer) in transfers.iter().enumerate() {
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

/// The objects behind the handles of a `wait_any`.
///
/// # Errors
///
/// The first handle that is stale, that names neither an endpoint nor the
/// network device, or that lacks `READ`.
fn waited_objects(
    handles: &ProcessHandles,
    set: &[Handle],
) -> Result<[ObjectId; MAX_WAIT], AxiomError> {
    let mut ids = [ObjectId::from_raw(0); MAX_WAIT];
    for (&handle, id) in set.iter().zip(ids.iter_mut()) {
        let (kind, _, _) = handles.resolve(handle)?;
        if kind != ObjectKind::Channel && kind != ObjectKind::NetDevice {
            return Err(AxiomError::WrongKind);
        }
        *id = handles.get(handle, Access::new(kind, Rights::READ))?;
    }

    Ok(ids)
}

/// Whether `wait_any` reports `object`: a message or a frame is there, or no
/// message can come.
fn is_ready(arena: &ObjectArena, object: &Object) -> Result<bool, AxiomError> {
    match object {
        Object::Channel(endpoint) => {
            Ok(endpoint.has_message() || !ipc::peer_has_writer(arena, endpoint))
        }
        // A polled device: `NET` comes after `OBJECTS`.
        Object::NetDevice => Ok(devices::net::ready()),
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::Process(_)
        | Object::Thread(_)
        | Object::AddressSpace(_)
        | Object::Memory(_)
        | Object::File(_)
        | Object::Directory(_)
        | Object::DevicesRoot
        | Object::Device(_) => Err(AxiomError::WrongKind),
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
) -> Result<u64, CallError> {
    let count = usize::try_from(count)
        .ok()
        .filter(|count| (1..=MAX_WAIT).contains(count))
        .ok_or(AxiomError::InvalidArgument)?;
    let source = UserBuffer::<Read>::new(pointer, (count * HANDLE_SIZE) as u64)?;
    let deadline = match timeout {
        FOREVER => FOREVER,
        ticks => clock::ticks().saturating_add(ticks),
    };

    let mut raw = [0u8; MAX_WAIT * HANDLE_SIZE];
    let copied = Record {
        source,
        destination: &mut raw,
        deadline,
    };
    // No argument is a handle. The handles in the array are checked below.
    copy_in(caller, copied, |_| Ok(()))?;
    let mut set = [Handle::from_raw(0); MAX_WAIT];
    let (words, _) = raw.as_chunks::<HANDLE_SIZE>();
    for (word, handle) in words.iter().zip(set.iter_mut()) {
        *handle = Handle::from_raw(u32::from_le_bytes(*word));
    }
    let set = set.get(..count).ok_or(AxiomError::InvalidArgument)?;

    // Every round checks every handle before it looks for a ready one.
    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            ..
        } = round;
        let ids = waited_objects(handles, set)?;
        let ids = ids.get(..count).ok_or(AxiomError::InvalidArgument)?;
        let mut polls_device = false;
        for (index, &id) in ids.iter().enumerate() {
            let object = arena.get(id).map_err(arena_error)?;
            if is_ready(arena, object)? {
                return Ok(index as u64);
            }
            polls_device |= matches!(object, Object::NetDevice);
        }
        let now = clock::ticks();
        if deadline != FOREVER && now >= deadline {
            return Err(AxiomError::TimedOut.into());
        }

        for &id in ids {
            wait.register(arena, (id, Event::Channel(Interest::Message)));
        }
        // The device has no interrupt to wake a waiter, so the thread looks
        // again after `POLL_TICKS`. That time never ends the call.
        let next_look = if polls_device {
            deadline.min(now.saturating_add(devices::net::POLL_TICKS))
        } else {
            deadline
        };
        Err(Stop::Event(Block::Message {
            deadline: next_look,
        }))
    })
}

/// A channel and the condition to check. The queue checked for room belongs
/// to its peer, while the queue checked for a message belongs to this end.
#[derive(Clone, Copy)]
struct Watch {
    end: ObjectId,
    peer: ObjectId,
    interest: Interest,
}

impl Watch {
    fn queue(self) -> ObjectId {
        match self.interest {
            Interest::Message => self.end,
            Interest::Room | Interest::ReaderLoss | Interest::CallPeer => self.peer,
        }
    }

    fn ready(self, arena: &ObjectArena) -> bool {
        let Some(peer) = ipc::endpoint(arena, self.peer) else {
            return true;
        };

        match self.interest {
            Interest::Message => {
                !peer.has_writer()
                    || ipc::endpoint(arena, self.end).is_some_and(|end| end.has_message())
            }
            Interest::Room => peer.has_room(),
            Interest::ReaderLoss => !peer.has_reader(),
            Interest::CallPeer => !peer.has_reader() || !peer.has_writer(),
        }
    }
}

/// `channel_wait(entries, count, timeout)`. Input is copied once. Every
/// pass validates all entries, even when the first entry is ready.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn channel_wait(
    caller: ObjectId,
    pointer: u64,
    count: u64,
    timeout: u64,
) -> Result<u64, CallError> {
    let deadline = if timeout == FOREVER {
        FOREVER
    } else {
        clock::ticks().saturating_add(timeout)
    };
    let count = usize::try_from(count)
        .ok()
        .filter(|count| (1..=MAX_WAIT).contains(count))
        .ok_or(AxiomError::InvalidArgument)?;
    let source = UserBuffer::<Read>::new(pointer, (count * WaitEntry::SIZE) as u64)?;

    let mut raw = [0u8; MAX_WAIT * WaitEntry::SIZE];
    copy_in(
        caller,
        Record {
            source,
            destination: &mut raw,
            deadline,
        },
        |_| Ok(()),
    )?;

    let mut entries = [(0, WaitCondition::Receive); MAX_WAIT];
    let entries = entries
        .get_mut(..count)
        .ok_or(AxiomError::InvalidArgument)?;
    let (records, _) = raw.as_chunks::<{ WaitEntry::SIZE }>();
    for (slot, record) in entries.iter_mut().zip(records) {
        let entry = WaitEntry::decode(record);
        let condition = entry.readiness().ok_or(AxiomError::InvalidArgument)?;
        *slot = (entry.endpoint, condition);
    }
    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            ..
        } = round;
        let watches = resolve_watches(arena, handles, entries)?;
        let watches = watches.iter().flatten();
        if let Some(index) = watches.clone().position(|watch| watch.ready(arena)) {
            return Ok(index as u64);
        }
        if deadline != FOREVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }

        for watch in watches {
            wait.register(arena, (watch.queue(), Event::Channel(watch.interest)));
        }
        Err(Stop::Event(Block::Message { deadline }))
    })
}

/// What each entry of a `channel_wait` watches, in order.
///
/// # Errors
///
/// The first entry whose handle is refused, and then `Unsupported` if an
/// entry asks an old channel for the loss of its reader.
fn resolve_watches(
    arena: &ObjectArena,
    handles: &ProcessHandles,
    entries: &[(u64, WaitCondition)],
) -> Result<[Option<Watch>; MAX_WAIT], AxiomError> {
    let mut watches = [None; MAX_WAIT];
    let mut unsupported = false;
    for (&(raw, condition), watch) in entries.iter().zip(watches.iter_mut()) {
        let right = match condition {
            WaitCondition::Receive => Rights::READ,
            WaitCondition::Send | WaitCondition::PeerHasNoReader => Rights::WRITE,
        };
        let end = handles.get(user_handle(raw)?, Access::new(ObjectKind::Channel, right))?;
        let endpoint = arena.get(end).map_err(arena_error)?.as_channel()?;
        let interest = match condition {
            WaitCondition::Receive => Interest::Message,
            WaitCondition::Send => Interest::Room,
            WaitCondition::PeerHasNoReader => {
                if !endpoint.is_native() {
                    unsupported = true;
                    continue;
                }
                Interest::ReaderLoss
            }
        };

        *watch = Some(Watch {
            end,
            peer: endpoint.peer(),
            interest,
        });
    }
    if unsupported {
        return Err(AxiomError::Unsupported);
    }

    Ok(watches)
}
