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
    self, HandleRef, Object, ObjectArena, ProcessHandles, ProcessLocal, TakeHandle, arena_error,
    drop_reference, wait_set::signal,
};
use crate::process;

mod local;
#[cfg(feature = "test-smp-ipc")]
pub(crate) use local::{
    Fallback as LocalFallback, commits as local_commits, fallbacks as local_fallbacks,
};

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
    if local::send((caller, handle), (bytes, length), count) {
        return Ok(0);
    }
    send_global((caller, handle), (bytes, length), (transfers, count))
}

fn payload_buffer(
    (bytes, length): (u64, u64),
    limits: Limits,
) -> Result<UserBuffer<Read>, AxiomError> {
    if length == 0 {
        Ok(UserBuffer::empty())
    } else {
        UserBuffer::with_limit(bytes, length, u64::from(limits.bytes))
    }
}

#[inline(never)]
fn send_global(
    (caller, handle): (ObjectId, Handle),
    bytes: (u64, u64),
    (transfers, count): (u64, u64),
) -> Result<u64, CallError> {
    if count != 0 {
        let limits = with_own_handles(caller, |arena, handles| {
            handles
                .native(arena, (handle, SEND))
                .map(|(_, end)| end.limits)
        })?;
        if count > u64::from(limits.handles) {
            return Err(AxiomError::InvalidArgument.into());
        }
        // Payload shape precedes reading the transfer descriptors.
        payload_buffer(bytes, limits)?;
    }
    let records =
        UserBuffer::<Read>::new_unless_empty(transfers, count * HandleTransfer::SIZE as u64)?;
    let count = usize::try_from(count).map_err(|_| AxiomError::InvalidArgument)?;
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let requests = requests
        .get_mut(..count)
        .ok_or(AxiomError::InvalidArgument)?;
    read_requests(caller, (records, requests, NEVER), |arena, handles| {
        handles.native(arena, (handle, SEND)).map(|_| ())
    })?;

    let mut effects = SendEffects::EMPTY;
    let mut discarded = [None; MESSAGE_HANDLES];
    let outgoing = SendInput {
        handle,
        bytes,
        requests,
    };
    complete(caller, |round| {
        send_round(round, caller, (&outgoing, &mut effects, &mut discarded))
    })?;

    effects.release();
    for reference in discarded.into_iter().flatten() {
        objects::release_handle(reference);
    }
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
    bytes: (u64, u64),
    requests: &'a [Request],
}

#[inline(never)]
fn send_round(
    round: &mut Round<'_>,
    caller: ObjectId,
    (outgoing, effects, discarded): (
        &SendInput<'_>,
        &mut SendEffects,
        &mut [Option<HandleRef>; MESSAGE_HANDLES],
    ),
) -> Result<(), super::user_memory::Stop> {
    let (id, end) = round.handles.native(round.arena, (outgoing.handle, SEND))?;
    let buffer = payload_buffer(outgoing.bytes, end.limits)?;
    let space = round.memory.lock_space(round.arena)?;
    let payload = space.check(&buffer)?;
    let route = Route {
        sender: id,
        peer: end.peer,
    };
    let requests = outgoing.requests;
    let mut transfers = Transfers::empty();
    resolve_transfers(round, route, (requests, &mut transfers))?;
    let carried = transfers.carried(requests.len());
    ipc::endpoint(round.arena, route.peer).ok_or(AxiomError::PeerClosed)?;
    let owner = end.pin(round.arena, id);
    let mut pair = owner.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.ticket();

    // Once IDs are enabled, the prefix decides whether queue room matters.
    // Copy it just once, including for ordinary messages in that state.
    let may_reply = pair.send_may_reply(payload.len())?;
    let prefix = may_reply.then(|| space.read_prefix(&buffer)).transpose()?;
    let reply_id = prefix
        .map(u16::from_le_bytes)
        .filter(|&id| id >= calls::FIRST_ID);
    let mut reply = reply_id.map(|id| {
        let thread = pair
            .peer()
            .calls
            .as_deref()
            .and_then(|[entries]| entries.thread(id));
        match thread {
            Some(thread) => {
                let call = calls::reply_mut_in(round.arena, thread, &pair);
                if call.expired_at(calls::arrival_ticks())
                    || !pair.here().is_open()
                    || call.revoked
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

    if may_reply && reply.is_none() && pair.peer().queue.len() == QUEUE_MESSAGES {
        return Err(AxiomError::Busy.into());
    }
    if !matches!(reply, Some(ReplyRoute::Discard { .. })) {
        check_cycles(round.arena, pair.peer().queued_in(), carried)?;
    }
    let copy = space.copy_space(&round.memory.ready()?);
    let label = round.identity.label;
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
            payload.read_part_in(&copy, (2, rest));
        } else {
            payload.read_part_in(&copy, (0, allocated.as_mut_slice()));
        }
    }
    if let Some(ReplyRoute::Deliver { id, thread }) = reply {
        let call = calls::reply_mut_in(round.arena, thread, &pair);
        let original = call.original;
        let Some(output) = call.payload.as_mut_slice().get_mut(..payload.len()) else {
            panic!("classified reply exceeds its reservation");
        };
        let Some((first, rest)) = output.split_first_chunk_mut::<2>() else {
            panic!("classified reply lacks its prefix");
        };
        *first = original;
        payload.read_part_in(&copy, (2, rest));
        // Copying the payload can span a tick. Check again before commit.
        if call.expired() {
            reply = Some(ReplyRoute::Discard {
                id,
                thread: Some(thread),
            });
        }
    }
    let length = payload.len();
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::pair_commit();

    move_or_copy(
        (round.arena, round.handles, (caller, round.local)),
        requests,
        (
            &transfers,
            effects,
            !matches!(reply, Some(ReplyRoute::Discard { .. })),
        ),
    );
    let recipient = match (reply, ordinary) {
        (None, Some(payload)) => {
            pair.peer_mut().push(NativeMessage {
                payload,
                transfers: transfers.entries,
                count: requests.len(),
                sender_label: label,
            });
            None
        }
        (Some(ReplyRoute::Deliver { id, thread }), None) => {
            pair.peer_mut().add_holds(ipc::count_endpoints(carried));
            let phase = calls::Phase::Arrived(calls::Reply {
                len: length,
                count: requests.len(),
                label,
                transfers: transfers.entries,
            });
            calls::receive(round.arena, &mut pair, (id, Some((thread, phase))));
            Some(thread)
        }
        (Some(ReplyRoute::Discard { id, thread }), None) => {
            for (slot, transfer) in discarded.iter_mut().zip(carried) {
                *slot = Some(transfer.reference());
            }
            calls::receive(
                round.arena,
                &mut pair,
                (id, thread.map(|thread| (thread, calls::Phase::Failed))),
            );
            thread
        }
        _ => panic!("send route and payload reservation disagree"),
    };
    #[cfg(feature = "test-smp-ipc")]
    pair.check_commit(ticket);
    drop(pair);
    drop(space);
    wake_moves(round, caller, (requests, &transfers, effects));
    #[cfg(feature = "test-smp-holds")]
    if matches!(reply, Some(ReplyRoute::Deliver { .. })) {
        crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Reply);
    }
    if let Some(thread) = recipient {
        calls::wake(round.arena, thread);
    } else if reply.is_none() {
        signal(round.arena, route.peer, Conditions::READABLE);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ReplyRoute {
    Deliver { id: u16, thread: ObjectId },
    Discard { id: u16, thread: Option<ObjectId> },
}

/// Lets the other threads of `caller` look again after a commit that took
/// handles out of its table.
pub(super) fn wake_moves(
    round: &mut Round<'_>,
    caller: ObjectId,
    (requests, transfers, effects): (&[Request], &Transfers, &SendEffects),
) {
    let mut moved = false;
    for ((request, transfer), lost) in requests.iter().zip(&transfers.entries).zip(effects.lost) {
        if !request.operation.is_copy() {
            moved = true;
            if lost != Rights::NONE {
                ipc::tell_loss(round.arena, transfer.id, lost);
            }
        }
    }
    if moved {
        process::handles_changed(round.arena, caller, (round.handles, round.local));
    }
}

#[must_use = "the send effects must release any detached queues and references"]
pub(super) struct SendEffects {
    queues: [Option<DetachedQueue>; MESSAGE_HANDLES],
    lost: [Rights; MESSAGE_HANDLES],
}

impl SendEffects {
    pub(super) const EMPTY: Self = Self {
        queues: [const { None }; MESSAGE_HANDLES],
        lost: [Rights::NONE; MESSAGE_HANDLES],
    };

    #[inline(never)]
    pub(super) fn release(&mut self) {
        for queue in self.queues.iter_mut().filter_map(Option::take) {
            objects::release_queue(queue);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Route {
    pub sender: ObjectId,
    pub peer: ObjectId,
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

pub(super) fn check_cycles(
    arena: &ObjectArena,
    queued_in: u32,
    transfers: &[Transfer],
) -> Result<(), AxiomError> {
    let mut carried = endpoints(transfers).peekable();
    if (carried.peek().is_some() && queued_in != 0)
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
    (arena, handles, owner): (
        &mut ObjectArena,
        &mut ProcessHandles,
        (ObjectId, &ProcessLocal),
    ),
    requests: &[Request],
    (transfers, effects, queued): (&Transfers, &mut SendEffects, bool),
) {
    let entries = requests
        .iter()
        .zip(&transfers.entries)
        .zip(&transfers.sources);
    let handoffs = effects.queues.iter_mut().zip(&mut effects.lost);
    for (((request, transfer), source), (dropped, lost)) in entries.zip(handoffs) {
        if request.operation.is_copy() {
            let place = if queued {
                ipc::ReferencePlace::Queue
            } else {
                ipc::ReferencePlace::Table
            };
            ipc::add_copy(arena, (transfer.id, transfer.rights), place);
        } else {
            let Some(handle) = source.handle else {
                panic!("unresolved move source")
            };
            let (_, queue, withdrawn) = objects::take_handle(
                arena,
                handles,
                (
                    handle,
                    Some(owner),
                    TakeHandle::Transfer {
                        rights: transfer.rights,
                        queued,
                    },
                ),
            )
            .unwrap_or_else(|_| panic!("validated move source disappeared"));
            *dropped = queue;
            *lost = withdrawn;
        }
    }
}

pub(super) fn receive(
    caller: ObjectId,
    [raw, bytes, length, handles, count, info]: [u64; 6],
) -> Result<u64, CallError> {
    let handle = user_handle(raw)?;
    let args = [bytes, length, handles, count, info];
    if local::receive(caller, handle, args) {
        return Ok(0);
    }
    receive_global(caller, handle, args)
}

struct ReceiveBuffers {
    bytes: UserBuffer<Write>,
    handles: UserBuffer<Write>,
    info: UserBuffer<Write>,
}

impl ReceiveBuffers {
    fn new(
        [bytes, length, handles, count, info]: [u64; 5],
        limits: Limits,
    ) -> Result<Self, AxiomError> {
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
        Ok(Self {
            bytes,
            handles,
            info,
        })
    }
}

#[inline(never)]
fn receive_global(caller: ObjectId, handle: Handle, args: [u64; 5]) -> Result<u64, CallError> {
    let limits = with_own_handles(caller, |arena, handles| {
        handles
            .native(arena, (handle, RECEIVE))
            .map(|(_, end)| end.limits)
    })?;
    let ReceiveBuffers {
        bytes,
        handles,
        info,
    } = ReceiveBuffers::new(args, limits)?;
    let count = handles.len() / ReceivedHandle::SIZE;
    complete(caller, |round| {
        let (id, end) = round.handles.native(round.arena, (handle, RECEIVE))?;
        let space = round.memory.lock_space(round.arena)?;
        let bytes = space.check(&bytes)?;
        let handles = space.check(&handles)?;
        let info = space.check(&info)?;
        let sender = end.peer;
        let owner = end.pin(round.arena, id);
        let mut pair = owner.lock();
        #[cfg(feature = "test-smp-ipc")]
        let ticket = pair.ticket();
        let (length, needed, sender_label) = pair.front_dimensions()?;
        if length > bytes.len() || needed > count {
            return Err(AxiomError::BufferTooSmall.into());
        }
        round.memory.settled()?;
        let needs_growth = needed > round.handles.free_slots();
        if needs_growth {
            round.handles.check_room(needed)?;
        }
        let copy = space.copy_space(&round.memory.ready()?);

        let header = MessageInfo {
            byte_count: u32::try_from(length).map_err(|_| AxiomError::InvalidArgument)?,
            handle_count: u32::try_from(needed).map_err(|_| AxiomError::InvalidArgument)?,
            sender_label,
            reserved: [0; 2],
        }
        .encode();
        let mut encoded = [0; MESSAGE_HANDLES * ReceivedHandle::SIZE];
        let encoded = encoded
            .get_mut(..needed * ReceivedHandle::SIZE)
            .ok_or(AxiomError::InvalidArgument)?;

        if needs_growth {
            round.handles.ensure(round.arena, needed)?;
        }
        let Some(message) = pair.pop_message() else {
            panic!("validated message disappeared");
        };
        let payload = message.payload.as_slice();
        let transfers = message.handles();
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
        bytes.write_part_in(&copy, (0, payload));
        handles.write_part_in(&copy, (0, encoded));
        info.write_part_in(&copy, (0, &header));
        for transfer in endpoints(transfers) {
            if let Some(end) = ipc::endpoint_mut(round.arena, transfer.id) {
                end.leave_queue();
            }
        }
        #[cfg(feature = "test-smp-ipc")]
        pair.check_commit(ticket);
        pair.here_mut().wake(ipc::Interest::Room);
        drop(pair);
        drop(space);
        signal(round.arena, sender, Conditions::WRITABLE);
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
