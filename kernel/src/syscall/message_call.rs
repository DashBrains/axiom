//! Request commit, arrival wait and delivery for channel calls.

use abi::channel::{
    CallRequest, FOREVER, HandleTransfer, MESSAGE_BYTES, MESSAGE_HANDLES, MessageInfo,
    ReceivedHandle,
};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use alloc::boxed::Box;
use handle_table::Access;
use object_arena::ObjectId;

use super::messages::{
    Request, Route, SendEffects, Sender, Transfers, check_cycles, check_room, copied_ids, enqueue,
    move_or_copy, native_end, peer_reader, read_requests, resolve_transfers, retain_copies,
};
use super::user_memory::{Read, Round, Stop, UserBuffer, Write, complete_before};
use super::{user_handle, with_own_handles};
use crate::ipc::{
    self, Interest, NativeMessage, Payload,
    calls::{self, Call, Entries, Phase},
};
use crate::objects::{self, ObjectArena, ProcessHandles, arena_error, drop_reference};
use crate::scheduler::{self, Block, clock};

const ACCESS: Access = Access::new(ObjectKind::Channel, Rights::READ.union(Rights::WRITE));

pub(super) fn call(caller: ObjectId, args: [u64; 3]) -> Result<u64, AxiomError> {
    let [raw, pointer, timeout] = args;
    let deadline = if timeout == FOREVER {
        FOREVER
    } else {
        clock::ticks().saturating_add(timeout)
    };
    let handle = user_handle(raw)?;
    let (thread, reply) = begin(caller, handle, (pointer, timeout, deadline))?;
    finish_call(caller, thread, (deadline, &reply))
}

#[inline(never)]
fn begin(
    caller: ObjectId,
    handle: Handle,
    timing: (u64, u64, u64),
) -> Result<(ObjectId, Outputs), AxiomError> {
    let mut effects = SendEffects::new();
    let started = start(caller, handle, (timing, &mut effects))?;
    effects.release();
    Ok(started)
}

#[inline(never)]
fn start(
    caller: ObjectId,
    handle: Handle,
    ((pointer, timeout, deadline), effects): ((u64, u64, u64), &mut SendEffects),
) -> Result<(ObjectId, Outputs), AxiomError> {
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let (request, requests, reply) = prepare(
        (caller, handle),
        (pointer, timeout, deadline),
        &mut requests,
    )?;

    let input = Input {
        handle,
        deadline,
        request,
        requests,
        reply: &reply,
    };
    let thread = complete_before(caller, deadline, |round| {
        request_round(round, caller, (&input, effects))
    })?;
    Ok((thread, reply))
}

#[inline(never)]
fn finish_call(
    caller: ObjectId,
    thread: ObjectId,
    (deadline, output): (u64, &Outputs),
) -> Result<u64, AxiomError> {
    let result = wait_for_reply(caller, thread).and_then(|()| {
        let mut delivery = |round: &mut Round<'_>| deliver(round, thread, output);
        match complete_before(caller, deadline, &mut delivery) {
            // The reply already arrived. A woken page wait can time out
            // before the caller runs, so check once more (S6).
            Err(AxiomError::TimedOut) => complete_before(caller, deadline, delivery),
            result => result,
        }
    });
    finish(caller, thread);
    result.map(|()| 0).map_err(|_| AxiomError::OutcomeUnknown)
}

#[inline(never)]
fn prepare(
    (caller, handle): (ObjectId, Handle),
    (pointer, timeout, deadline): (u64, u64, u64),
    requests: &mut [Request; MESSAGE_HANDLES],
) -> Result<(UserBuffer<Read>, &[Request], Outputs), AxiomError> {
    let (_, limits) = with_own_handles(caller, |arena, handles| {
        native_end(arena, handles, (handle, ACCESS))
    })?;
    if timeout == 0 {
        return Err(AxiomError::InvalidArgument);
    }

    let shape = read_shape(caller, handle, (pointer, deadline))?;
    let (request, reply) = buffers(shape, limits)?;
    let requests = requests
        .get_mut(..shape.request_count as usize)
        .ok_or(AxiomError::InvalidArgument)?;
    read_requests(
        caller,
        (handle, ACCESS),
        (request.records, requests, deadline),
    )?;

    Ok((request.bytes, requests, reply))
}

#[inline(never)]
fn read_shape(
    caller: ObjectId,
    handle: Handle,
    (pointer, deadline): (u64, u64),
) -> Result<CallRequest, AxiomError> {
    let source = UserBuffer::<Read>::new(pointer, CallRequest::SIZE as u64)?;
    let mut raw = [0; CallRequest::SIZE];
    complete_before(caller, deadline, |round| {
        native_end(round.arena, round.handles, (handle, ACCESS))?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;
        source.read_to(&present, &mut raw)?;
        Ok(())
    })?;
    Ok(CallRequest::decode(&raw))
}

struct Inputs {
    bytes: UserBuffer<Read>,
    records: UserBuffer<Read>,
}

struct Outputs {
    bytes: UserBuffer<Write>,
    records: UserBuffer<Write>,
    info: UserBuffer<Write>,
    capacity: usize,
}

fn buffers(shape: CallRequest, limits: ipc::Limits) -> Result<(Inputs, Outputs), AxiomError> {
    if shape.flags != 0
        || shape.reserved != 0
        || shape.request_length < 2
        || shape.request_length > limits.bytes
        || shape.request_count > limits.handles
    {
        return Err(AxiomError::InvalidArgument);
    }

    let capacity = shape.reply_count.min(limits.handles);
    let length = shape.reply_capacity.min(limits.bytes);
    let bytes = if length == 0 {
        UserBuffer::<Write>::empty()
    } else {
        UserBuffer::<Write>::with_limit(shape.reply_bytes, length.into(), MESSAGE_BYTES as u64)?
    };
    let records = UserBuffer::<Write>::new_unless_empty(
        shape.reply_handles,
        u64::from(capacity) * ReceivedHandle::SIZE as u64,
    )?;
    let info = UserBuffer::<Write>::new(shape.info, MessageInfo::SIZE as u64)?;
    if bytes.overlaps(&records) || bytes.overlaps(&info) || records.overlaps(&info) {
        return Err(AxiomError::InvalidArgument);
    }

    Ok((
        Inputs {
            bytes: UserBuffer::<Read>::with_limit(
                shape.request_bytes,
                shape.request_length.into(),
                limits.bytes.into(),
            )?,
            records: UserBuffer::<Read>::new_unless_empty(
                shape.request_handles,
                u64::from(shape.request_count) * HandleTransfer::SIZE as u64,
            )?,
        },
        Outputs {
            bytes,
            records,
            info,
            capacity: capacity as usize,
        },
    ))
}

struct Input<'a> {
    handle: Handle,
    deadline: u64,
    request: UserBuffer<Read>,
    requests: &'a [Request],
    reply: &'a Outputs,
}

#[inline(never)]
fn request_round(
    round: &mut Round<'_>,
    caller: ObjectId,
    (input, effects): (&Input<'_>, &mut SendEffects),
) -> Result<ObjectId, Stop> {
    let (end, _) = native_end(round.arena, round.handles, (input.handle, ACCESS))?;
    let request = round.memory.check(round.arena, &input.request)?;
    let reply = input.reply;
    round.memory.validate_deferred(round.arena, &reply.bytes)?;
    round
        .memory
        .validate_deferred(round.arena, &reply.records)?;
    round.memory.validate_deferred(round.arena, &reply.info)?;

    let route = Route::new(round.arena, end)?;
    let mut transfers = Transfers::empty();
    resolve_transfers(round, route, (input.requests, &mut transfers))?;
    let carried = transfers.carried(input.requests.len());
    let peer = peer_reader(round.arena, route.peer)?;
    if !peer.has_writer() {
        return Err(AxiomError::PeerClosed.into());
    }
    check_room(peer)?;
    check_cycles(round.arena, peer, carried)?;
    let here = round.arena.get(end).map_err(arena_error)?.as_channel()?;
    if here.calls().is_some_and(Entries::is_full) {
        return Err(AxiomError::TooManyCalls.into());
    }
    if round.handles.free_slots() < reply.capacity {
        return Err(AxiomError::OutOfMemory.into());
    }
    let present = round.memory.ready()?;

    let new_entries = if here.calls().is_none() {
        Some(Entries::allocate()?)
    } else {
        None
    };
    let process = round.arena.get(caller).map_err(arena_error)?.as_process()?;
    let thread = process.thread;
    let sender = Sender::read(round.arena, caller)?;
    let mut payload = Payload::allocate(request.len())?;
    request.read_part(&present, (0, payload.as_mut_slice()));
    let Some((prefix, _)) = payload.as_mut_slice().split_first_chunk_mut::<2>() else {
        panic!("validated call request lacks its ID");
    };
    let mut owner = reserve_reply(caller, input, (route, *prefix))?;
    let [call] = owner.as_mut();
    round.arena.retain(end).map_err(arena_error)?;
    if let Err(error) = retain_copies(round.arena, input.requests, carried) {
        drop_reference(round.arena, end);
        return Err(error.into());
    }

    if call.expired() {
        for copied in copied_ids(input.requests, carried) {
            drop_reference(round.arena, copied);
        }
        drop_reference(round.arena, end);
        return Err(AxiomError::TimedOut.into());
    }

    let Some(slots) = call.slots.get_mut(..call.capacity) else {
        panic!("validated reply slots exceed the limit");
    };
    assert!(
        round.handles.reserve(slots).is_ok(),
        "validated reply slots did not fit"
    );
    let Some(here) = ipc::endpoint_mut(round.arena, end) else {
        panic!("validated call endpoint disappeared");
    };
    if let Some(entries) = new_entries {
        here.install_calls(entries);
    }
    let Some(entries) = here.calls_mut() else {
        panic!("validated call table disappeared");
    };
    call.id = entries.register(thread);
    *prefix = call.id.to_le_bytes();

    let Ok(thread_object) = round
        .arena
        .get_mut(thread)
        .map_err(arena_error)
        .and_then(objects::Object::as_thread_mut)
    else {
        panic!("committing call lost its thread");
    };
    assert!(thread_object.call.is_none(), "thread already owns a call");
    thread_object.call = Some(owner);

    move_or_copy(
        (round.arena, round.handles),
        input.requests,
        (&transfers, effects),
    );
    enqueue(
        round.arena,
        route.peer,
        NativeMessage {
            payload,
            transfers: transfers.entries,
            count: input.requests.len(),
            sender_label: sender.label,
        },
    );
    sender.wake_moves(input.requests);
    register(round.arena, route.peer);
    Ok(thread)
}

#[inline(never)]
fn reserve_reply(
    caller: ObjectId,
    input: &Input<'_>,
    (route, original): (Route, [u8; 2]),
) -> Result<Box<[Call; 1]>, AxiomError> {
    calls::allocate_one(Call {
        caller,
        handle: input.handle,
        end: route.sender,
        peer: route.peer,
        deadline: input.deadline,
        id: 0,
        original,
        payload: Payload::allocate(input.reply.bytes.len())?,
        slots: [None; MESSAGE_HANDLES],
        capacity: input.reply.capacity,
        phase: Phase::Waiting,
    })
}

fn register(arena: &mut ObjectArena, peer: ObjectId) {
    scheduler::prepare_message_wait();
    if let Some(end) = ipc::endpoint_mut(arena, peer) {
        end.add_waiter(Interest::CallPeer, scheduler::current_slot());
    }
}

#[inline(never)]
fn wait_for_reply(caller: ObjectId, thread: ObjectId) -> Result<(), AxiomError> {
    loop {
        let deadline = with_own_handles(caller, |arena, handles| poll(arena, handles, thread))?;
        let Some(deadline) = deadline else {
            return Ok(());
        };
        #[cfg(feature = "test-msg-call")]
        crate::tests::hooks::after_round();
        scheduler::block_current(Block::Message { deadline });
    }
}

fn poll(
    arena: &mut ObjectArena,
    handles: &ProcessHandles,
    thread: ObjectId,
) -> Result<Option<u64>, AxiomError> {
    let peer = calls::get(arena, thread).peer;
    if let Some(end) = ipc::endpoint_mut(arena, peer) {
        end.remove_waiter(Interest::CallPeer, scheduler::current_slot());
    }
    let call = calls::get(arena, thread);
    match call.phase {
        Phase::Arrived(_) => return Ok(None),
        Phase::Failed => return Err(AxiomError::OutcomeUnknown),
        Phase::Waiting => {}
        Phase::Delivered => panic!("delivered call waited for a reply"),
    }
    if !call.handle_live(handles) || !call.peer_open(arena) || call.expired() {
        return Err(AxiomError::OutcomeUnknown);
    }

    let deadline = call.deadline;
    register(arena, peer);
    Ok(Some(deadline))
}

#[inline(never)]
fn deliver(round: &mut Round<'_>, thread: ObjectId, output: &Outputs) -> Result<(), Stop> {
    let bytes = round.memory.check(round.arena, &output.bytes)?;
    let records = round.memory.check(round.arena, &output.records)?;
    let info = round.memory.check(round.arena, &output.info)?;
    let present = round.memory.ready()?;

    let call = calls::get_mut(round.arena, thread);
    let Phase::Arrived(reply) = &call.phase else {
        panic!("delivery has no reply");
    };
    let Some(payload) = call.payload.as_slice().get(..reply.len) else {
        panic!("reply exceeds its reserved buffer");
    };
    let header = MessageInfo {
        byte_count: u32::try_from(reply.len).map_err(|_| AxiomError::InvalidArgument)?,
        handle_count: u32::try_from(reply.count).map_err(|_| AxiomError::InvalidArgument)?,
        sender_label: reply.label,
        reserved: [0; 2],
    }
    .encode();
    let mut encoded = [0; MESSAGE_HANDLES * ReceivedHandle::SIZE];
    let Some(encoded) = encoded.get_mut(..reply.count * ReceivedHandle::SIZE) else {
        panic!("reply exceeds its reserved handles");
    };

    let (words, _) = encoded.as_chunks_mut::<{ ReceivedHandle::SIZE }>();
    for ((word, transfer), reserved) in words.iter_mut().zip(reply.handles()).zip(&mut call.slots) {
        let Some(token) = reserved.take() else {
            panic!("reply lost its reserved slot")
        };
        let handle = round.handles.fill_reserved(
            token,
            (Access::new(transfer.kind, transfer.rights), transfer.id),
        );
        *word = ReceivedHandle {
            handle: handle.to_raw().into(),
            kind: transfer.kind as u32,
            rights: transfer.rights.bits().into(),
        }
        .encode();
    }
    bytes.write_validated(&present, payload);
    records.write_validated(&present, encoded);
    info.write_validated(&present, &header);

    let end = call.end;
    let Phase::Arrived(reply) = core::mem::replace(&mut call.phase, Phase::Delivered) else {
        panic!("delivered reply disappeared");
    };
    calls::leave_reply(round.arena, end, &reply);
    Ok(())
}

#[inline(never)]
fn finish(caller: ObjectId, thread: ObjectId) {
    let result = with_own_handles(caller, |arena, handles| {
        Ok(calls::take(arena, thread, handles))
    });
    let Ok(Some(owner)) = result else {
        panic!("finishing thread lost its call")
    };
    let [call] = owner.as_ref();
    objects::release_refs(call.references());
}
