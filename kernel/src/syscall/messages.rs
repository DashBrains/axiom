//! Nonblocking operations on channels with one reader per endpoint.

use abi::channel::{
    ChannelPair, HandleInfo, HandleTransfer, MAX_BYTES, MAX_HANDLES, MESSAGE_BYTES,
    MESSAGE_HANDLES, MessageInfo, PEER_HAS_NO_READER, QUEUE_MESSAGES, ReceivedHandle,
    TransferOperation,
};
use abi::{AxiomError, Handle, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::ipc::{carried_endpoints, endpoints, free_slots, insert_received};
use super::user_memory::{Read, Round, UserBuffer, Write, complete};
use super::{user_handle, with_own_handles};
use crate::ipc::{self, Interest, Limits, NativeMessage, NativeQueue, Payload, Transfer};
use crate::objects::{self, Object, ObjectArena, ProcessHandles, arena_error, drop_reference};
use crate::{process, scheduler};

const SEND: Access = Access::new(abi::ObjectKind::Channel, Rights::WRITE);
const RECEIVE: Access = Access::new(abi::ObjectKind::Channel, Rights::READ);

#[expect(
    clippy::too_many_arguments,
    reason = "the syscall arguments and caller"
)]
pub(super) fn create(
    caller: ObjectId,
    bytes: u64,
    handles: u64,
    pair: u64,
) -> Result<u64, AxiomError> {
    if bytes == 0 || bytes > MESSAGE_BYTES as u64 || handles > MESSAGE_HANDLES as u64 {
        return Err(AxiomError::InvalidArgument);
    }
    let limits = Limits {
        bytes: u32::try_from(bytes).map_err(|_| AxiomError::InvalidArgument)?,
        handles: u32::try_from(handles).map_err(|_| AxiomError::InvalidArgument)?,
    };
    let pair = UserBuffer::<Write>::new(pair, ChannelPair::SIZE as u64)?;

    complete(caller, |round| {
        let pair = round.memory.check(round.arena, &pair)?;
        if free_slots(round.handles) < 2 || !round.arena.has_free_slots(2) {
            return Err(AxiomError::OutOfMemory.into());
        }
        let present = round.memory.ready()?;

        let (first, second) = ipc::open_pair(round.arena, round.handles, Some(limits))?;
        let record = ChannelPair {
            first: u64::from(first.to_raw()),
            second: u64::from(second.to_raw()),
        };
        pair.write_validated(&present, &record.encode());
        Ok(0)
    })
}

/// Checks the argument handle before any buffers or transfer records.
fn native_end(
    arena: &ObjectArena,
    handles: &ProcessHandles,
    (handle, access): (Handle, Access),
) -> Result<(ObjectId, Limits), AxiomError> {
    let id = handles.get(handle, access)?;
    let end = arena.get(id).map_err(arena_error)?.as_channel()?;
    Ok((id, end.limits().ok_or(AxiomError::Unsupported)?))
}

#[derive(Clone, Copy)]
struct Request {
    raw: u64,
    operation: TransferOperation,
    rights: Rights,
}

impl Request {
    const EMPTY: Self = Self {
        raw: 0,
        operation: TransferOperation::Move,
        rights: Rights::NONE,
    };

    fn decode(bytes: &[u8; HandleTransfer::SIZE]) -> Result<Self, AxiomError> {
        let record = HandleTransfer::decode(bytes);
        let operation =
            TransferOperation::from_raw(record.operation).ok_or(AxiomError::InvalidArgument)?;
        let rights = u16::try_from(record.rights)
            .ok()
            .and_then(Rights::from_bits)
            .ok_or(AxiomError::InvalidArgument)?;
        Ok(Self {
            raw: record.handle,
            operation,
            rights,
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Source {
    handle: Option<Handle>,
    held: Rights,
}

#[expect(
    clippy::too_many_arguments,
    reason = "the syscall arguments and caller"
)]
pub(super) fn send(
    caller: ObjectId,
    raw: u64,
    bytes: u64,
    length: u64,
    transfers: u64,
    count: u64,
) -> Result<u64, AxiomError> {
    let handle = user_handle(raw)?;
    let (_, limits) = with_own_handles(caller, |arena, handles| {
        native_end(arena, handles, (handle, SEND))
    })?;
    if count > u64::from(limits.handles) {
        return Err(AxiomError::InvalidArgument);
    }
    let payload = if length == 0 {
        UserBuffer::<Read>::empty()
    } else {
        UserBuffer::<Read>::with_limit(bytes, length, u64::from(limits.bytes))?
    };
    let records =
        UserBuffer::<Read>::new_unless_empty(transfers, count * HandleTransfer::SIZE as u64)?;
    let count = usize::try_from(count).map_err(|_| AxiomError::InvalidArgument)?;
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let requests = requests
        .get_mut(..count)
        .ok_or(AxiomError::InvalidArgument)?;
    read_requests(caller, handle, (records, requests))?;

    let mut dropped = [const { None }; MESSAGE_HANDLES];
    let outgoing = SendInput {
        handle,
        payload,
        requests,
    };
    complete(caller, |round| {
        send_round(round, caller, (&outgoing, &mut dropped))
    })?;

    release_dropped(&mut dropped);
    Ok(0)
}

#[inline(never)]
fn read_requests(
    caller: ObjectId,
    handle: Handle,
    (records, requests): (UserBuffer<Read>, &mut [Request]),
) -> Result<(), AxiomError> {
    if requests.is_empty() {
        return Ok(());
    }

    let mut raw_records = [0; MESSAGE_HANDLES * HandleTransfer::SIZE];
    complete(caller, |round| {
        native_end(round.arena, round.handles, (handle, SEND))?;
        let records = round.memory.check(round.arena, &records)?;
        let present = round.memory.ready()?;
        records.read_to(&present, &mut raw_records)?;
        Ok(())
    })?;

    let (words, _) = raw_records.as_chunks::<{ HandleTransfer::SIZE }>();
    for (request, word) in requests.iter_mut().zip(words) {
        *request = Request::decode(word)?;
    }
    Ok(())
}

struct SendInput<'a> {
    handle: Handle,
    payload: UserBuffer<Read>,
    requests: &'a [Request],
}

#[inline(never)]
fn send_round(
    round: &mut Round<'_>,
    caller: ObjectId,
    (outgoing, dropped): (&SendInput<'_>, &mut [Option<NativeQueue>; MESSAGE_HANDLES]),
) -> Result<(), super::user_memory::Stop> {
    let (id, _) = native_end(round.arena, round.handles, (outgoing.handle, SEND))?;
    let payload = round.memory.check(round.arena, &outgoing.payload)?;
    let peer = round
        .arena
        .get(id)
        .map_err(arena_error)?
        .as_channel()?
        .peer();
    let requests = outgoing.requests;
    let transfers = resolve_transfers(round, Route { sender: id, peer }, requests)?;
    let carried = transfers
        .entries
        .get(..requests.len())
        .ok_or(AxiomError::InvalidArgument)?;
    let carried_count = check_destination(round.arena, peer, carried)?;
    let present = round.memory.ready()?;

    let sender = round.arena.get(caller).map_err(arena_error)?.as_process()?;
    let label = sender.label;
    let root = process::address_space(round.arena, caller)?.root();
    let slot = sender.kernel_stack;
    let mut allocated = Payload::allocate(payload.len())?;
    payload.read_to(&present, allocated.as_mut_slice())?;
    retain_copies(round.arena, requests, carried)?;

    move_or_copy(round, requests, (&transfers, dropped));
    let Some(destination) = ipc::endpoint_mut(round.arena, peer) else {
        panic!("validated message destination disappeared");
    };
    let Ok(queue) = destination.native_queue_mut() else {
        panic!("validated message destination changed kind");
    };
    queue.push_back(NativeMessage {
        payload: allocated,
        transfers: transfers.entries,
        count: requests.len(),
        sender_label: label,
    });
    destination.add_holds(carried_count);
    destination.wake(Interest::Message);
    if requests.iter().any(|request| !request.operation.is_copy()) {
        scheduler::wake_page_waiters(root);
        scheduler::wake_message_waiters(1 << slot);
    }
    Ok(())
}

#[inline(never)]
fn release_dropped(dropped: &mut [Option<NativeQueue>; MESSAGE_HANDLES]) {
    for queue in dropped.iter_mut().filter_map(Option::take) {
        objects::release_queue(queue);
    }
}

struct Route {
    sender: ObjectId,
    peer: ObjectId,
}

struct Transfers {
    entries: [Transfer; MESSAGE_HANDLES],
    sources: [Source; MESSAGE_HANDLES],
}

/// Runs each row across the whole array before checking the next one.
fn resolve_transfers(
    round: &Round<'_>,
    route: Route,
    requests: &[Request],
) -> Result<Transfers, AxiomError> {
    let Round { arena, handles, .. } = round;
    let Route { sender, peer } = route;
    for (index, request) in requests.iter().enumerate() {
        if requests
            .iter()
            .take(index)
            .any(|earlier| earlier.raw == request.raw)
        {
            return Err(AxiomError::InvalidArgument);
        }
    }

    let mut transfers = [Transfer::default(); MESSAGE_HANDLES];
    let mut sources = [Source::default(); MESSAGE_HANDLES];
    let carried = transfers
        .get_mut(..requests.len())
        .ok_or(AxiomError::InvalidArgument)?;
    for ((request, transfer), source) in requests.iter().zip(carried.iter_mut()).zip(&mut sources) {
        let handle = user_handle(request.raw)?;
        let (kind, held, id) = handles.resolve(handle)?;
        *transfer = Transfer {
            id,
            kind,
            rights: request.rights,
        };
        *source = Source {
            handle: Some(handle),
            held,
        };
    }

    if carried
        .iter()
        .any(|transfer| transfer.id == sender || transfer.id == peer)
    {
        return Err(AxiomError::InvalidArgument);
    }
    for ((request, transfer), source) in requests.iter().zip(carried.iter()).zip(&sources) {
        let mut required = Rights::TRANSFER | request.rights;
        if request.operation.is_copy() {
            required = required | Rights::DUPLICATE;
            ipc::check_copy(arena, transfer.id, request.rights)?;
        }
        if !source.held.contains(required) {
            return Err(AxiomError::AccessDenied);
        }
    }
    for (request, transfer) in requests.iter().zip(carried.iter()) {
        process::check_can_leave(transfer.kind)?;
        let object = arena.get(transfer.id).map_err(arena_error)?;
        if matches!(object, Object::Heap)
            || ipc::endpoint(arena, transfer.id).is_some_and(|end| !end.is_native())
            || (request.operation.is_lent()
                && (request.rights.contains(Rights::EXECUTE) || object.as_memory().is_err()))
        {
            return Err(AxiomError::Unsupported);
        }
    }
    Ok(Transfers {
        entries: transfers,
        sources,
    })
}

fn check_destination(
    arena: &ObjectArena,
    peer: ObjectId,
    transfers: &[Transfer],
) -> Result<u16, AxiomError> {
    let end = ipc::endpoint(arena, peer)
        .filter(|end| end.has_reader())
        .ok_or(AxiomError::PeerClosed)?;
    if end.native_queue()?.len() == QUEUE_MESSAGES {
        return Err(AxiomError::Busy);
    }

    let count = carried_endpoints(transfers)?;
    if (count != 0 && end.queued_in() != 0)
        || endpoints(transfers)
            .any(|transfer| ipc::endpoint(arena, transfer.id).is_some_and(|end| end.holds() != 0))
    {
        return Err(AxiomError::TransferBlocked);
    }

    Ok(count)
}

fn retain_copies(
    arena: &mut ObjectArena,
    requests: &[Request],
    transfers: &[Transfer],
) -> Result<(), AxiomError> {
    let copies = || {
        requests
            .iter()
            .zip(transfers)
            .filter_map(|(request, transfer)| request.operation.is_copy().then_some(transfer.id))
    };
    for (index, id) in copies().enumerate() {
        if let Err(error) = arena.retain(id) {
            for earlier in copies().take(index) {
                drop_reference(arena, earlier);
            }
            return Err(arena_error(error));
        }
    }

    Ok(())
}

/// This is the send's commit. All references and slots have already been
/// checked or reserved. A move keeps its original reference.
fn move_or_copy(
    round: &mut Round<'_>,
    requests: &[Request],
    (transfers, dropped): (&Transfers, &mut [Option<NativeQueue>; MESSAGE_HANDLES]),
) {
    let Round { arena, handles, .. } = round;
    let entries = requests
        .iter()
        .zip(&transfers.entries)
        .zip(&transfers.sources);
    for (((request, transfer), source), dropped) in entries.zip(dropped) {
        if request.operation.is_copy() {
            ipc::add_copy(arena, transfer.id, transfer.rights);
        } else {
            let Some(handle) = source.handle else {
                panic!("unresolved move source")
            };
            if handles.close(handle).is_err() {
                panic!("validated move source disappeared");
            }
            let lost = source.held.difference(transfer.rights);
            *dropped = ipc::remove_rights(arena, transfer.id, lost);
        }

        if let Some(end) = ipc::endpoint_mut(arena, transfer.id) {
            end.enter_queue();
        }
    }
}

pub(super) fn receive(caller: ObjectId, args: [u64; 6]) -> Result<u64, AxiomError> {
    let [raw, bytes, length, handles, count, info] = args;
    let handle = user_handle(raw)?;
    let (_, limits) = with_own_handles(caller, |arena, handles| {
        native_end(arena, handles, (handle, RECEIVE))
    })?;
    let length = u32::try_from(length)
        .map_err(|_| AxiomError::InvalidArgument)?
        .min(limits.bytes);
    let count = u32::try_from(count)
        .map_err(|_| AxiomError::InvalidArgument)?
        .min(limits.handles);
    let bytes = if length == 0 {
        UserBuffer::<Write>::empty()
    } else {
        UserBuffer::<Write>::with_limit(bytes, u64::from(length), MESSAGE_BYTES as u64)?
    };
    let handles = UserBuffer::<Write>::new_unless_empty(
        handles,
        u64::from(count) * ReceivedHandle::SIZE as u64,
    )?;
    let info = UserBuffer::<Write>::new(info, MessageInfo::SIZE as u64)?;
    if bytes.overlaps(&handles) || bytes.overlaps(&info) || handles.overlaps(&info) {
        return Err(AxiomError::InvalidArgument);
    }

    complete(caller, |round| {
        let (id, _) = native_end(round.arena, round.handles, (handle, RECEIVE))?;
        let bytes = round.memory.check(round.arena, &bytes)?;
        let handles = round.memory.check(round.arena, &handles)?;
        let info = round.memory.check(round.arena, &info)?;
        let end = round.arena.get(id).map_err(arena_error)?.as_channel()?;
        let Some(message) = end.native_queue()?.front() else {
            let error = if ipc::peer_has_writer(round.arena, end) {
                AxiomError::Busy
            } else {
                AxiomError::PeerClosed
            };
            return Err(error.into());
        };
        let payload = message.payload.as_slice();
        let transfers = message.handles();
        if payload.len() > bytes.len() || transfers.len() > count as usize {
            return Err(AxiomError::BufferTooSmall.into());
        }
        if transfers.len() > free_slots(round.handles) {
            return Err(AxiomError::OutOfMemory.into());
        }
        let carried = carried_endpoints(transfers)?;
        let present = round.memory.ready()?;

        let header = MessageInfo {
            byte_count: u32::try_from(payload.len()).map_err(|_| AxiomError::InvalidArgument)?,
            handle_count: u32::try_from(transfers.len())
                .map_err(|_| AxiomError::InvalidArgument)?,
            sender_label: message.sender_label,
            reserved: [0; 2],
        }
        .encode();
        let mut encoded = [0; MESSAGE_HANDLES * ReceivedHandle::SIZE];
        let encoded = encoded
            .get_mut(..transfers.len() * ReceivedHandle::SIZE)
            .ok_or(AxiomError::InvalidArgument)?;

        let Ok(received) = insert_received::<MESSAGE_HANDLES>(round.handles, transfers) else {
            panic!("validated receive handles did not fit");
        };
        let (records, _) = encoded.as_chunks_mut::<{ ReceivedHandle::SIZE }>();
        for ((record, transfer), received) in records.iter_mut().zip(transfers).zip(received) {
            *record = ReceivedHandle {
                handle: u64::from(received.to_raw()),
                kind: transfer.kind as u32,
                rights: u32::from(transfer.rights.bits()),
            }
            .encode();
        }
        bytes.write_validated(&present, payload);
        handles.write_validated(&present, encoded);
        info.write_validated(&present, &header);

        let Some(end) = ipc::endpoint_mut(round.arena, id) else {
            panic!("validated receive endpoint disappeared");
        };
        let Ok(queue) = end.native_queue_mut() else {
            panic!("validated receive endpoint changed kind");
        };
        let Some(message) = queue.pop_front() else {
            panic!("validated receive message disappeared");
        };
        end.remove_holds(carried);
        end.wake(Interest::Room);
        for transfer in endpoints(message.handles()) {
            if let Some(end) = ipc::endpoint_mut(round.arena, transfer.id) {
                end.leave_queue();
            }
        }
        Ok(0)
    })
}

pub(super) fn handle_info(caller: ObjectId, raw: u64, pointer: u64) -> Result<u64, AxiomError> {
    let handle = user_handle(raw)?;
    let destination = UserBuffer::<Write>::new(pointer, HandleInfo::SIZE as u64)?;

    complete(caller, |round| {
        let (kind, rights, id) = round.handles.resolve(handle)?;
        let object = round.arena.get(id).map_err(arena_error)?;
        let destination = round.memory.check(round.arena, &destination)?;

        let mut info = HandleInfo {
            kind: kind as u32,
            rights: u32::from(rights.bits()),
            ..HandleInfo::default()
        };
        match object {
            Object::Process(process) => info.label = process.label,
            Object::Thread(thread) => info.label = thread.label,
            Object::Channel(end) => {
                let limits = end.limits().unwrap_or(Limits {
                    bytes: u32::try_from(MAX_BYTES).map_err(|_| AxiomError::InvalidArgument)?,
                    handles: u32::try_from(MAX_HANDLES).map_err(|_| AxiomError::InvalidArgument)?,
                });
                info.max_bytes = limits.bytes;
                info.max_handles = limits.handles;
                if end.is_native()
                    && !ipc::endpoint(round.arena, end.peer())
                        .is_some_and(ipc::Endpoint::has_reader)
                {
                    info.flags = PEER_HAS_NO_READER;
                }
            }
            Object::Console
            | Object::KernelTask
            | Object::Heap
            | Object::AddressSpace(_)
            | Object::Memory(_)
            | Object::File(_)
            | Object::Directory(_)
            | Object::NetDevice => {}
        }

        let present = round.memory.ready()?;
        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}
