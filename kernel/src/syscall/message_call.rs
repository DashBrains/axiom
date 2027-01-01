//! Request commit, arrival wait and delivery for channel calls.

use abi::channel::{
    CallRequest, HandleTransfer, MESSAGE_BYTES, MESSAGE_HANDLES, MessageInfo, ReceivedHandle,
};
use abi::clock::tick_of_deadline;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::messages::{
    Request, Route, SendEffects, Transfers, check_cycles, check_room, copied_ids, enqueue,
    move_or_copy, native_end, peer_reader, read_requests, resolve_transfers, retain_copies,
    wake_moves,
};
use super::user_memory::{Read, Round, Stop, UserBuffer, Write, complete_before};
use super::{user_handle, with_own_handles};
use crate::ipc::{
    self, Interest, NativeMessage, Payload,
    calls::{self, Call, Entries, Phase},
};
use crate::objects::jobs::{IpcCharge, IpcPayer, IpcRecord, IpcUsage};
use crate::objects::wait::{CallError, Event};
use crate::objects::{self, arena_error, drop_reference};
use crate::process::with_handle_state;
use crate::scheduler::Block;

const ACCESS: Access = Access::new(ObjectKind::Channel, Rights::READ.union(Rights::WRITE));

/// `channel_call(endpoint, request, deadline)`. A deadline that has passed ends
/// the call as one that passes during it does: `TimedOut` without an effect,
/// after every refusal that does not need an absent page.
pub(super) fn call(caller: ObjectId, args: [u64; 3]) -> Result<u64, CallError> {
    let [raw, pointer, deadline] = args;
    let deadline = tick_of_deadline(deadline);
    let handle = user_handle(raw)?;
    let (thread, reply) = begin(caller, handle, (pointer, deadline))?;
    finish_call(caller, thread, (deadline, &reply))
}

#[inline(never)]
fn begin(
    caller: ObjectId,
    handle: Handle,
    call: (u64, u64),
) -> Result<(ObjectId, Outputs), CallError> {
    let mut effects = SendEffects::new();
    let started = start(caller, handle, (call, &mut effects))?;
    effects.release();
    Ok(started)
}

#[inline(never)]
fn start(
    caller: ObjectId,
    handle: Handle,
    ((pointer, deadline), effects): ((u64, u64), &mut SendEffects),
) -> Result<(ObjectId, Outputs), CallError> {
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let (request, requests, reply) = prepare((caller, handle), (pointer, deadline), &mut requests)?;

    let input = Input {
        handle,
        caller,
        deadline,
        request,
        requests,
        reply: &reply,
    };
    let thread = complete_before(caller, deadline, |round| {
        request_round(round, (&input, effects))
    })?;
    Ok((thread, reply))
}

/// Everything after the request is queued. The call belongs to the thread until
/// [`finish`] takes it back, which also happens if the thread has to stop.
#[inline(never)]
fn finish_call(
    caller: ObjectId,
    thread: ObjectId,
    (deadline, output): (u64, &Outputs),
) -> Result<u64, CallError> {
    let delivered = complete_before(caller, deadline, |round| reply_round(round, thread, output));
    finish(caller, thread);

    match delivered {
        Ok(()) => Ok(0),
        Err(CallError::Failed(_)) => Err(AxiomError::OutcomeUnknown.into()),
        Err(CallError::Ended) => Err(CallError::Ended),
    }
}

#[inline(never)]
fn prepare(
    (caller, handle): (ObjectId, Handle),
    (pointer, deadline): (u64, u64),
    requests: &mut [Request; MESSAGE_HANDLES],
) -> Result<(UserBuffer<Read>, &[Request], Outputs), CallError> {
    let (_, limits) = with_own_handles(caller, |arena, handles| {
        native_end(arena, handles, (handle, ACCESS))
    })?;

    let shape = read_shape(caller, handle, (pointer, deadline))?;
    let (request, reply) = buffers(shape, limits)?;
    let requests = requests
        .get_mut(..shape.request_count as usize)
        .ok_or(AxiomError::InvalidArgument)?;
    read_requests(
        caller,
        (request.records, requests, deadline),
        |arena, handles| native_end(arena, handles, (handle, ACCESS)).map(|_| ()),
    )?;

    Ok((request.bytes, requests, reply))
}

#[inline(never)]
fn read_shape(
    caller: ObjectId,
    handle: Handle,
    (pointer, deadline): (u64, u64),
) -> Result<CallRequest, CallError> {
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
    caller: ObjectId,
    deadline: u64,
    request: UserBuffer<Read>,
    requests: &'a [Request],
    reply: &'a Outputs,
}

#[inline(never)]
fn request_round(
    round: &mut Round<'_>,
    (input, effects): (&Input<'_>, &mut SendEffects),
) -> Result<ObjectId, Stop> {
    let caller = input.caller;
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
    let needs_entries = here.calls().is_none();
    round.memory.settled()?;
    let needs_growth = reply.capacity > round.handles.free_slots();
    if needs_growth {
        round.handles.check_room(reply.capacity)?;
    }
    // `OutOfMemory` comes before `TimedOut`. A passed deadline ends the call below,
    // after the allocations.
    let present = round.memory.ready_past_deadline()?;
    let thread = round.identity.thread;
    let channel = IpcPayer::of(round.arena, end);
    let destination = IpcPayer::of(round.arena, route.peer);
    let caller_job = IpcPayer::of(round.arena, thread);
    let table = if needs_entries {
        IpcUsage::record::<Entries>()
    } else {
        IpcUsage::default()
    };
    let mut reply_usage = Payload::usage(reply.bytes.len())?;
    reply_usage.records = size_of::<Call>();
    let [entry_charge, request_charge, reply_charge] = IpcCharge::reserve([
        (channel, table),
        (destination, Payload::usage(request.len())?),
        (caller_job, reply_usage),
    ])?;

    let new_entries = if needs_entries {
        Some(Entries::allocate(entry_charge)?)
    } else {
        None
    };
    let label = round.identity.label;
    let mut payload = Payload::allocate_reserved(request.len(), request_charge)?;
    request.read_part(&present, (0, payload.as_mut_slice()));
    let Some((prefix, _)) = payload.as_mut_slice().split_first_chunk_mut::<2>() else {
        panic!("validated call request lacks its ID");
    };
    let mut owner = allocate_reply(input, (route, *prefix), reply_charge)?;
    if needs_growth {
        round.handles.ensure(round.arena, reply.capacity)?;
    }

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

    let cleanup = round.local.reply_slots(thread);
    assert!(cleanup.is_none(), "thread already registered call cleanup");
    let tokens = cleanup.insert([None; MESSAGE_HANDLES]);
    let Some(slots) = tokens.get_mut(..call.capacity) else {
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
    assert!(thread_object.reply.is_none(), "thread already owns a reply");
    thread_object.reply = Some(owner);

    move_or_copy(
        (round.arena, round.handles, (caller, round.local)),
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
            sender_label: label,
        },
    );
    wake_moves(round, caller, input.requests);
    #[cfg(any(feature = "test-ipc", feature = "test-netd", feature = "test-services"))]
    crate::tests::after_call_commit(round.arena, caller, thread);
    Ok(thread)
}

#[inline(never)]
fn allocate_reply(
    input: &Input<'_>,
    (route, original): (Route, [u8; 2]),
    charge: IpcCharge,
) -> Result<IpcRecord<Call>, AxiomError> {
    let payload = Payload::allocate_buffer(input.reply.bytes.len(), &charge)?;
    IpcRecord::allocate(
        Call {
            handle: input.handle,
            revoked: false,
            end: route.sender,
            peer: route.peer,
            deadline: input.deadline,
            id: 0,
            original,
            payload,
            capacity: input.reply.capacity,
            phase: Phase::Waiting,
        },
        charge,
    )
}

/// Waits for the reply and delivers it, in one hold if its pages are there. From
/// here on only the record of the call and its deadline count.
#[inline(never)]
fn reply_round(round: &mut Round<'_>, thread: ObjectId, output: &Outputs) -> Result<(), Stop> {
    let call = calls::get(round.arena, thread);
    match call.phase {
        Phase::Arrived(_) => return deliver(round, thread, output),
        Phase::Failed => return Err(AxiomError::OutcomeUnknown.into()),
        Phase::Waiting => {}
        Phase::Delivered => panic!("delivered call waited for a reply"),
    }
    if call.revoked || !call.peer_open(round.arena) || call.expired() {
        return Err(AxiomError::OutcomeUnknown.into());
    }

    // The reply wakes this thread itself, because it finds the call by its entry.
    let (peer, deadline) = (call.peer, call.deadline);
    round
        .wait
        .register(round.arena, (peer, Event::Channel(Interest::CallPeer)));
    Err(Stop::Event(Block::Message { deadline }))
}

#[inline(never)]
fn deliver(round: &mut Round<'_>, thread: ObjectId, output: &Outputs) -> Result<(), Stop> {
    let bytes = round.memory.check(round.arena, &output.bytes)?;
    let records = round.memory.check(round.arena, &output.records)?;
    let info = round.memory.check(round.arena, &output.info)?;
    // The reply arrived in time, so the deadline ends only a wait for a page.
    let present = round.memory.ready_past_deadline()?;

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
    let slots = round
        .local
        .reply_slots(thread)
        .as_mut()
        .unwrap_or_else(|| panic!("delivery lost its reservation"));
    for ((word, transfer), reserved) in words.iter_mut().zip(reply.handles()).zip(slots) {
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

/// Takes the call back. A thread that is marked does this too, because nobody does it for
/// a stopped one.
#[inline(never)]
fn finish(caller: ObjectId, thread: ObjectId) {
    let taken = objects::with_objects(|arena, _| {
        with_handle_state(arena, caller, |arena, state| {
            Ok::<_, AxiomError>(calls::take(arena, thread, state))
        })
    });
    let Ok(Some(owner)) = taken else {
        panic!("finishing thread lost its call")
    };
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Release);
    let mut references = [None; 1 + MESSAGE_HANDLES];
    {
        let [call] = owner.as_ref();
        for (place, reference) in references.iter_mut().zip(call.references()) {
            *place = Some(reference);
        }
    }
    // A release can take long. The reply buffer and its charge do not wait for it.
    drop(owner);

    for reference in references.into_iter().flatten() {
        objects::release_handle(reference);
    }
}
