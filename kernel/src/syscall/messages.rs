//! Nonblocking operations on channels with one reader per endpoint.

use abi::channel::{
    ChannelPair, HandleInfo, HandleTransfer, MAX_BYTES, MAX_HANDLES, MESSAGE_BYTES,
    MESSAGE_HANDLES, MessageInfo, PEER_HAS_NO_READER, QUEUE_MESSAGES, ReceivedHandle,
    TransferOperation,
};
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::ipc::{endpoints, insert_received};
use super::user_memory::{Read, Round, UserBuffer, Write, complete, complete_before};
use super::{user_handle, with_own_handles};
use crate::ipc::{self, DetachedQueue, Limits, NativeMessage, Payload, Transfer, calls};
use crate::objects::jobs::IpcPayer;
use crate::objects::wait::{CallError, NEVER};
use crate::objects::{
    self, HandleRef, Object, ObjectArena, ProcessHandles, arena_error, conditions::changed,
    drop_reference,
};
use crate::process;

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
) -> Result<u64, CallError> {
    if bytes == 0 || bytes > MESSAGE_BYTES as u64 || handles > MESSAGE_HANDLES as u64 {
        return Err(AxiomError::InvalidArgument.into());
    }
    let limits = Limits {
        bytes: u32::try_from(bytes).map_err(|_| AxiomError::InvalidArgument)?,
        handles: u32::try_from(handles).map_err(|_| AxiomError::InvalidArgument)?,
    };
    let pair = UserBuffer::<Write>::new(pair, ChannelPair::SIZE as u64)?;
    #[cfg(feature = "test-limits")]
    crate::tests::limits::race_channel_create();

    complete(caller, |round| {
        let pair = round.memory.check(round.arena, &pair)?;
        round.memory.settled()?;
        if !round.arena.has_free_slots(2) {
            return Err(AxiomError::OutOfMemory.into());
        }
        round.handles.check_room(2)?;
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
pub(super) fn native_end(
    arena: &ObjectArena,
    handles: &ProcessHandles,
    (handle, access): (Handle, Access),
) -> Result<(ObjectId, Limits), AxiomError> {
    let id = handles.get(handle, access)?;
    let end = arena.get(id).map_err(arena_error)?.as_channel()?;
    Ok((id, end.limits().ok_or(AxiomError::Unsupported)?))
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    raw: u64,
    operation: TransferOperation,
    rights: Rights,
}

impl Request {
    pub(super) const EMPTY: Self = Self {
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
) -> Result<u64, CallError> {
    let handle = user_handle(raw)?;
    let (_, limits) = with_own_handles(caller, |arena, handles| {
        native_end(arena, handles, (handle, SEND))
    })?;
    if count > u64::from(limits.handles) {
        return Err(AxiomError::InvalidArgument.into());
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
    read_requests(caller, (records, requests, NEVER), |arena, handles| {
        native_end(arena, handles, (handle, SEND)).map(|_| ())
    })?;

    let mut effects = SendEffects::new();
    let outgoing = SendInput {
        handle,
        payload,
        requests,
    };
    complete(caller, |round| {
        send_round(round, caller, (&outgoing, &mut effects))
    })?;

    effects.release();
    Ok(0)
}

#[inline(never)]
pub(super) fn read_requests(
    caller: ObjectId,
    (records, requests, deadline): (UserBuffer<Read>, &mut [Request], u64),
    check: impl Fn(&ObjectArena, &ProcessHandles) -> Result<(), AxiomError>,
) -> Result<(), CallError> {
    if requests.is_empty() {
        return Ok(());
    }

    let mut raw_records = [0; MESSAGE_HANDLES * HandleTransfer::SIZE];
    complete_before(caller, deadline, |round| {
        check(round.arena, round.handles)?;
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
    (outgoing, effects): (&SendInput<'_>, &mut SendEffects),
) -> Result<(), super::user_memory::Stop> {
    let (id, _) = native_end(round.arena, round.handles, (outgoing.handle, SEND))?;
    let payload = round.memory.check(round.arena, &outgoing.payload)?;
    let route = Route::new(round.arena, id)?;
    let requests = outgoing.requests;
    let mut transfers = Transfers::empty();
    resolve_transfers(round, route, (requests, &mut transfers))?;
    let carried = transfers.carried(requests.len());
    let peer = peer_reader(round.arena, route.peer)?;

    // Once IDs are enabled, the prefix decides whether queue room matters.
    // Copy it just once, including for ordinary messages in that state.
    let prefix = if peer.calls().is_some() && payload.len() >= 2 {
        Some(round.memory.read_prefix(round.arena, &outgoing.payload)?)
    } else {
        None
    };
    let reply_id = prefix
        .map(u16::from_le_bytes)
        .filter(|&id| id >= calls::FIRST_ID);
    let mut reply = reply_id.map(|id| {
        let thread = peer.calls().and_then(|entries| entries.thread(id));
        match thread {
            Some(thread) => {
                let call = calls::get(round.arena, thread);
                if call.expired_at(calls::arrival_ticks())
                    || !call.peer_open(round.arena)
                    || !call_handle_live(round, call, caller)
                    || payload.len() > call.payload.as_slice().len()
                    || carried.len() > call.capacity
                {
                    ReplyRoute::Discard {
                        id,
                        thread: Some(thread),
                    }
                } else {
                    ReplyRoute::Deliver { id, thread }
                }
            }
            None => ReplyRoute::Discard { id, thread: None },
        }
    });

    match reply {
        None => check_room(peer)?,
        Some(ReplyRoute::Deliver { .. } | ReplyRoute::Discard { .. }) => {}
    }
    if !matches!(reply, Some(ReplyRoute::Discard { .. })) {
        check_cycles(round.arena, peer, carried)?;
    }
    let present = round.memory.ready()?;
    let label = sender_label(round.arena, caller)?;
    let mut ordinary = if reply.is_none() {
        let payer = IpcPayer::of(round.arena, route.peer);
        Some(Payload::allocate(payer, payload.len())?)
    } else {
        None
    };
    retain_copies(round.arena, requests, carried)?;

    if let Some(allocated) = &mut ordinary {
        if let Some(prefix) = prefix {
            let Some((first, rest)) = allocated.as_mut_slice().split_first_chunk_mut::<2>() else {
                panic!("classified message lacks its prefix");
            };
            *first = prefix;
            payload.read_part(&present, (2, rest));
        } else {
            payload.read_part(&present, (0, allocated.as_mut_slice()));
        }
    }
    if let Some(ReplyRoute::Deliver { thread, .. }) = reply {
        let call = calls::get_mut(round.arena, thread);
        let Some(output) = call.payload.as_mut_slice().get_mut(..payload.len()) else {
            panic!("classified reply exceeds its reservation");
        };
        let Some((first, rest)) = output.split_first_chunk_mut::<2>() else {
            panic!("classified reply lacks its prefix");
        };
        *first = call.original;
        payload.read_part(&present, (2, rest));
    }
    if let Some(ReplyRoute::Deliver { id, thread }) = reply {
        // Copying the payload can span a tick. Check again before commit.
        if calls::get(round.arena, thread).expired() {
            reply = Some(ReplyRoute::Discard {
                id,
                thread: Some(thread),
            });
        }
    }
    let length = payload.len();

    move_or_copy(
        (round.arena, round.handles, caller),
        requests,
        (&transfers, effects),
    );
    wake_moves(round, caller, requests);
    match (reply, ordinary) {
        (None, Some(payload)) => enqueue(
            round.arena,
            route.peer,
            NativeMessage {
                payload,
                transfers: transfers.entries,
                count: requests.len(),
                sender_label: label,
            },
        ),
        (Some(ReplyRoute::Deliver { id, thread }), None) => {
            drop_entry(round.arena, route.peer, id);
            mark_carried(round.arena, route.peer, carried);
            calls::get_mut(round.arena, thread).phase = calls::Phase::Arrived(calls::Reply {
                len: length,
                count: requests.len(),
                label,
                transfers: transfers.entries,
            });
            #[cfg(feature = "test-smp-holds")]
            crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Reply);
            calls::wake(round.arena, thread);
        }
        (Some(ReplyRoute::Discard { id, thread }), None) => {
            drop_entry(round.arena, route.peer, id);
            effects.discard(carried);
            if let Some(thread) = thread {
                calls::get_mut(round.arena, thread).phase = calls::Phase::Failed;
                calls::wake(round.arena, thread);
            }
        }
        _ => panic!("send route and payload reservation disagree"),
    }
    Ok(())
}

enum ReplyRoute {
    Deliver { id: u16, thread: ObjectId },
    Discard { id: u16, thread: Option<ObjectId> },
}

fn call_handle_live(round: &Round<'_>, call: &calls::Call, sender: ObjectId) -> bool {
    let handles = if call.caller == sender {
        &*round.handles
    } else {
        let Ok(process) = round
            .arena
            .get(call.caller)
            .map_err(arena_error)
            .and_then(Object::as_process)
        else {
            return false;
        };
        &process.handles
    };
    call.handle_live(handles)
}

fn drop_entry(arena: &mut ObjectArena, end: ObjectId, id: u16) {
    let Some(entries) = ipc::endpoint_mut(arena, end).and_then(ipc::Endpoint::calls_mut) else {
        panic!("classified reply lost its call table");
    };
    entries.remove(id);
}

/// The label of the sending process.
pub(super) fn sender_label(arena: &ObjectArena, caller: ObjectId) -> Result<u64, AxiomError> {
    Ok(arena.get(caller).map_err(arena_error)?.as_process()?.label)
}

/// Lets the other threads of `caller` look again after a commit that took
/// handles out of its table.
pub(super) fn wake_moves(round: &mut Round<'_>, caller: ObjectId, requests: &[Request]) {
    if requests.iter().any(|request| !request.operation.is_copy()) {
        process::handles_changed(round.arena, caller, round.handles);
    }
}

pub(super) fn enqueue(arena: &mut ObjectArena, peer: ObjectId, message: NativeMessage) {
    mark_carried(arena, peer, message.handles());
    let Some(destination) = ipc::endpoint_mut(arena, peer) else {
        panic!("validated message destination disappeared");
    };
    let Ok(queue) = destination.native_queue_mut() else {
        panic!("validated message destination changed kind");
    };
    queue.push_back(message);
    changed(arena, peer, Conditions::READABLE);
}

fn mark_carried(arena: &mut ObjectArena, destination: ObjectId, carried: &[Transfer]) {
    let mut count = 0;
    for transfer in endpoints(carried) {
        if let Some(end) = ipc::endpoint_mut(arena, transfer.id) {
            end.enter_queue();
            count += 1;
        }
    }
    if let Some(end) = ipc::endpoint_mut(arena, destination) {
        end.add_holds(count);
    }
}

#[must_use = "the send effects must release any detached queues and references"]
pub(super) struct SendEffects {
    queues: [Option<DetachedQueue>; MESSAGE_HANDLES],
    discarded: [Option<HandleRef>; MESSAGE_HANDLES],
}

impl SendEffects {
    pub(super) fn new() -> Self {
        Self {
            queues: [const { None }; MESSAGE_HANDLES],
            discarded: [None; MESSAGE_HANDLES],
        }
    }

    fn discard(&mut self, transfers: &[Transfer]) {
        for (slot, transfer) in self.discarded.iter_mut().zip(transfers) {
            *slot = Some(transfer.reference());
        }
    }

    #[inline(never)]
    pub(super) fn release(&mut self) {
        for queue in self.queues.iter_mut().filter_map(Option::take) {
            objects::release_queue(queue);
        }
        for reference in self.discarded.iter_mut().filter_map(Option::take) {
            objects::release_handle(reference);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Route {
    pub sender: ObjectId,
    pub peer: ObjectId,
}

impl Route {
    pub(super) fn new(arena: &ObjectArena, sender: ObjectId) -> Result<Self, AxiomError> {
        let peer = arena.get(sender).map_err(arena_error)?.as_channel()?.peer();
        Ok(Self { sender, peer })
    }
}

pub(super) struct Transfers {
    pub entries: [Transfer; MESSAGE_HANDLES],
    sources: [Source; MESSAGE_HANDLES],
}

impl Transfers {
    pub(super) fn empty() -> Self {
        Self {
            entries: [Transfer::default(); MESSAGE_HANDLES],
            sources: [Source::default(); MESSAGE_HANDLES],
        }
    }

    pub(super) fn carried(&self, count: usize) -> &[Transfer] {
        let Some(carried) = self.entries.get(..count) else {
            panic!("validated transfer count does not fit");
        };
        carried
    }
}

pub(super) fn check_distinct(requests: &[Request]) -> Result<(), AxiomError> {
    for (index, request) in requests.iter().enumerate() {
        if requests
            .iter()
            .take(index)
            .any(|earlier| earlier.raw == request.raw)
        {
            return Err(AxiomError::InvalidArgument);
        }
    }
    Ok(())
}

pub(super) fn resolve_transfers(
    round: &Round<'_>,
    route: Route,
    (requests, resolved): (&[Request], &mut Transfers),
) -> Result<(), AxiomError> {
    check_distinct(requests)?;
    resolve_transfer_sources(round, Some(route), (requests, resolved))
}

/// Runs each row across the whole array before checking the next one. An
/// install has no channel route and cannot carry a lent transfer.
pub(super) fn resolve_transfer_sources(
    round: &Round<'_>,
    route: Option<Route>,
    (requests, resolved): (&[Request], &mut Transfers),
) -> Result<(), AxiomError> {
    let Round { arena, handles, .. } = round;
    let Transfers { entries, sources } = resolved;
    let carried = entries
        .get_mut(..requests.len())
        .ok_or(AxiomError::InvalidArgument)?;
    for ((request, transfer), source) in requests
        .iter()
        .zip(carried.iter_mut())
        .zip(sources.iter_mut())
    {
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

    if let Some(Route { sender, peer }) = route
        && carried
            .iter()
            .any(|transfer| transfer.id == sender || transfer.id == peer)
    {
        return Err(AxiomError::InvalidArgument);
    }
    for ((request, transfer), source) in requests.iter().zip(carried.iter()).zip(sources.iter()) {
        let mut required = Rights::TRANSFER | request.rights;
        if request.operation.is_copy() {
            required = required | Rights::DUPLICATE;
            objects::check_copy(arena, transfer.id, request.rights)?;
        }
        if transfer.kind == abi::ObjectKind::FaultPort
            && !request.operation.is_copy()
            && source.held.contains(Rights::READ)
        {
            return Err(AxiomError::AccessDenied);
        }
        if !source.held.contains(required) {
            return Err(AxiomError::AccessDenied);
        }
    }
    for (request, transfer) in requests.iter().zip(carried.iter()) {
        let object = arena.get(transfer.id).map_err(arena_error)?;
        if let Object::Process(process) = object {
            let [process] = process.as_ref();
            if !process.started {
                return Err(AxiomError::Unsupported);
            }
        } else if !matches!(object, Object::AddressSpace(_)) {
            process::check_can_leave(transfer.kind)?;
        }
        if matches!(object, Object::Heap)
            || ipc::endpoint(arena, transfer.id).is_some_and(|end| !end.is_native())
            || (request.operation.is_lent()
                && (route.is_none()
                    || request.rights.contains(Rights::EXECUTE)
                    || object.as_memory().is_err()))
        {
            return Err(AxiomError::Unsupported);
        }
    }
    Ok(())
}

pub(super) fn peer_reader(
    arena: &ObjectArena,
    peer: ObjectId,
) -> Result<&ipc::Endpoint, AxiomError> {
    ipc::endpoint(arena, peer)
        .filter(|end| end.has_reader())
        .ok_or(AxiomError::PeerClosed)
}

pub(super) fn check_room(end: &ipc::Endpoint) -> Result<(), AxiomError> {
    if end.native_queue()?.len() == QUEUE_MESSAGES {
        return Err(AxiomError::Busy);
    }
    Ok(())
}

pub(super) fn check_cycles(
    arena: &ObjectArena,
    end: &ipc::Endpoint,
    transfers: &[Transfer],
) -> Result<(), AxiomError> {
    let mut carried = endpoints(transfers).peekable();
    if (carried.peek().is_some() && end.queued_in() != 0)
        || carried
            .any(|transfer| ipc::endpoint(arena, transfer.id).is_some_and(|end| end.holds() != 0))
    {
        return Err(AxiomError::TransferBlocked);
    }
    Ok(())
}

pub(super) fn retain_copies(
    arena: &mut ObjectArena,
    requests: &[Request],
    transfers: &[Transfer],
) -> Result<(), AxiomError> {
    for (index, id) in copied_ids(requests, transfers).enumerate() {
        if let Err(error) = arena.retain(id) {
            for earlier in copied_ids(requests, transfers).take(index) {
                drop_reference(arena, earlier);
            }
            return Err(arena_error(error));
        }
    }

    Ok(())
}

pub(super) fn copied_ids<'a>(
    requests: &'a [Request],
    transfers: &'a [Transfer],
) -> impl Iterator<Item = ObjectId> + 'a {
    requests
        .iter()
        .zip(transfers)
        .filter_map(|(request, transfer)| request.operation.is_copy().then_some(transfer.id))
}

/// Commits a send or install. All references and slots have already been
/// checked or reserved. A move keeps its original reference. `owner` has the table.
pub(super) fn move_or_copy(
    (arena, handles, owner): (&mut ObjectArena, &mut ProcessHandles, ObjectId),
    requests: &[Request],
    (transfers, effects): (&Transfers, &mut SendEffects),
) {
    let entries = requests
        .iter()
        .zip(&transfers.entries)
        .zip(&transfers.sources);
    for (((request, transfer), source), dropped) in entries.zip(&mut effects.queues) {
        if request.operation.is_copy() {
            ipc::add_copy(arena, transfer.id, transfer.rights);
        } else {
            let Some(handle) = source.handle else {
                panic!("unresolved move source")
            };
            if objects::take_handle(arena, handles, (handle, Some(owner))).is_err() {
                panic!("validated move source disappeared");
            }
            let lost = source.held.difference(transfer.rights);
            *dropped = ipc::remove_rights(arena, (transfer.id, lost), None);
        }
    }
}

pub(super) fn receive(caller: ObjectId, args: [u64; 6]) -> Result<u64, CallError> {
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
        return Err(AxiomError::InvalidArgument.into());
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
        let needed = message.handles().len();
        if message.payload.as_slice().len() > bytes.len() || needed > count as usize {
            return Err(AxiomError::BufferTooSmall.into());
        }
        round.memory.settled()?;
        let needs_growth = needed > round.handles.free_slots();
        if needs_growth {
            round.handles.check_room(needed)?;
        }
        let present = round.memory.ready()?;
        let message = if needs_growth {
            round.handles.ensure(round.arena, needed)?;
            round
                .arena
                .get(id)
                .map_err(arena_error)?
                .as_channel()?
                .native_queue()?
                .front()
                .unwrap_or_else(|| panic!("growth in this hold cannot remove a message"))
        } else {
            message
        };
        let payload = message.payload.as_slice();
        let transfers = message.handles();
        let carried = ipc::count_endpoints(transfers);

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
        let sender = end.peer();
        changed(round.arena, sender, Conditions::WRITABLE);
        for transfer in endpoints(message.handles()) {
            if let Some(end) = ipc::endpoint_mut(round.arena, transfer.id) {
                end.leave_queue();
            }
        }
        Ok(0)
    })
}

pub(super) fn handle_info(caller: ObjectId, raw: u64, pointer: u64) -> Result<u64, CallError> {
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
            Object::Process(process) => {
                let [process] = process.as_ref();
                info.label = process.label;
            }
            Object::Thread(thread) => {
                let [thread] = thread.as_ref();
                info.label = thread.label;
            }
            Object::Channel(end) => {
                let limits = end.limits().unwrap_or(Limits {
                    bytes: u32::try_from(MAX_BYTES).map_err(|_| AxiomError::InvalidArgument)?,
                    handles: u32::try_from(MAX_HANDLES).map_err(|_| AxiomError::InvalidArgument)?,
                });
                info.max_bytes = limits.bytes;
                info.max_handles = limits.handles;
                if end.is_native() && !ipc::peer_has_reader(round.arena, end) {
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
            | Object::NetDevice(_)
            | Object::FaultPort(_)
            | Object::WaitSet(_)
            | Object::MediatedPorts
            | Object::DevicesRoot
            | Object::Device(_)
            | Object::Interrupt(_) => {}
        }

        let present = round.memory.ready()?;
        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}
