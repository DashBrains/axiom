//! Request commit, arrival wait and delivery for channel calls.

use abi::channel::{
    CallRequest, HandleTransfer, MESSAGE_BYTES, MESSAGE_HANDLES, MessageInfo, ReceivedHandle,
};
use abi::clock::tick_of_deadline;
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::messages::{
    Request, Route, SendEffects, Transfers, check_cycles, copied_ids,
    local::{self, Fallback},
    move_or_copy, read_requests, resolve_transfers, retain_copies, wake_moves,
};
use super::user_memory::{
    CheckedBuffer, CopySpace, Read, Round, Stop, UserBuffer, UserMemory, Write, complete_before,
};
use super::{user_handle, with_own_handles};
use crate::ipc::{
    self, Interest, NativeMessage, PairOwner, Payload,
    calls::{self, Active, Call, Entries, Phase},
};
use crate::memory::heap::Growth;
use crate::objects::jobs::{IpcCharge, IpcPayer, IpcRecord, IpcUsage};
use crate::objects::wait::CallError;
use crate::objects::{
    self, CallCleanup, MemberIndex, ObjectArena, arena_error, drop_reference, wait_set::signal,
};
use crate::process::with_handle_state;
use crate::scheduler::{self, Block, RunningClaim, ThreadPlace};

const ACCESS: Access = Access::new(ObjectKind::Channel, Rights::READ.union(Rights::WRITE));

mod start_local;

/// `channel_call(endpoint, request, deadline)`. A deadline that has passed ends
/// the call as one that passes during it does: `TimedOut` without an effect,
/// after every refusal that does not need an absent page.
pub(super) fn call(caller: ObjectId, args: [u64; 3]) -> Result<u64, CallError> {
    let [raw, pointer, deadline] = args;
    let deadline = tick_of_deadline(deadline);
    let handle = user_handle(raw)?;
    let mut reply = None;
    let local = start_local::start((caller, handle), (pointer, deadline, &mut reply));
    #[cfg(feature = "test-smp-ipc")]
    local::counts::record(&local::counts::STARTS, local.map(|_| ()));
    #[cfg(feature = "test-msg-call")]
    if local.is_ok() {
        crate::tests::record_local_start();
    }
    let (thread, first_park) = match local {
        Ok((thread, block)) => {
            #[cfg(feature = "test-jobs-root")]
            crate::tests::jobs_root::LOCAL_CALL_STARTS
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            (thread, Some(block))
        }
        Err(_) => (
            begin(caller, handle, (pointer, deadline, &mut reply))?,
            None,
        ),
    };
    let Some(reply) = reply.as_ref() else {
        panic!("a committed call has no output buffers");
    };
    finish_call(caller, thread, (deadline, reply, first_park))
}

#[inline(never)]
fn begin(
    caller: ObjectId,
    handle: Handle,
    call: (u64, u64, &mut Option<Outputs>),
) -> Result<(MemberIndex, ObjectId), CallError> {
    let mut effects = SendEffects::EMPTY;
    let member = start(caller, handle, (call, &mut effects))?;
    effects.release();
    Ok(member)
}

#[inline(never)]
fn start(
    caller: ObjectId,
    handle: Handle,
    ((pointer, deadline, reply), effects): ((u64, u64, &mut Option<Outputs>), &mut SendEffects),
) -> Result<(MemberIndex, ObjectId), CallError> {
    let mut requests = [Request::EMPTY; MESSAGE_HANDLES];
    let (request, requests) = prepare(
        (caller, handle),
        (pointer, deadline),
        (&mut requests, reply),
    )?;
    let Some(reply) = reply.as_ref() else {
        panic!("a prepared call has no output buffers");
    };

    let input = Input {
        handle,
        caller,
        deadline,
        request,
        requests,
        reply,
    };
    complete_before(caller, deadline, |round| {
        request_round(round, (&input, effects))
    })
}

/// Everything after the request is queued. The process holds the call for this
/// thread until [`finish`] takes it back, including when the thread has to stop.
#[inline(never)]
fn finish_call(
    caller: ObjectId,
    member: (MemberIndex, ObjectId),
    (deadline, output, first_park): (u64, &Outputs, Option<Block>),
) -> Result<u64, CallError> {
    let continuation = continue_local(caller, member, (output, first_park));
    let delivered = match continuation {
        Ok(()) => Ok(()),
        Err(reason) => {
            #[cfg(feature = "test-smp-ipc")]
            local::counts::record(&local::counts::DELIVERIES, Err(reason));
            #[cfg(not(feature = "test-smp-ipc"))]
            let _ = reason;
            complete_before(caller, deadline, |round| reply_round(round, member, output))
        }
    };
    finish(caller, member, continuation);

    match delivered {
        Ok(()) => Ok(0),
        Err(CallError::Failed(_)) => Err(AxiomError::OutcomeUnknown.into()),
        Err(CallError::Ended) => Err(CallError::Ended),
    }
}

#[inline(never)]
fn prepare<'a>(
    (caller, handle): (ObjectId, Handle),
    (pointer, deadline): (u64, u64),
    (requests, output): (&'a mut [Request; MESSAGE_HANDLES], &mut Option<Outputs>),
) -> Result<(UserBuffer<Read>, &'a [Request]), CallError> {
    let limits = with_own_handles(caller, |arena, handles| {
        handles
            .native(arena, (handle, ACCESS))
            .map(|(_, end)| end.limits)
    })?;

    let shape = read_shape(caller, handle, (pointer, deadline))?;
    let (request, reply) = buffers(shape, limits)?;
    let requests = requests
        .get_mut(..shape.request_count as usize)
        .ok_or(AxiomError::InvalidArgument)?;
    read_requests(
        caller,
        (request.records, requests, deadline),
        |arena, handles| handles.native(arena, (handle, ACCESS)).map(|_| ()),
    )?;

    *output = Some(reply);
    Ok((request.bytes, requests))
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
        round.handles.native(round.arena, (handle, ACCESS))?;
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
) -> Result<(MemberIndex, ObjectId), Stop> {
    let caller = input.caller;
    let (end, binding) = round.handles.native(round.arena, (input.handle, ACCESS))?;
    let space = round.memory.lock_space(round.arena)?;
    let request = space.check(&input.request)?;
    let reply = input.reply;
    space.validate_deferred(&reply.bytes)?;
    space.validate_deferred(&reply.records)?;
    space.validate_deferred(&reply.info)?;

    let route = Route {
        sender: end,
        peer: binding.peer,
    };
    let mut transfers = Transfers::empty();
    resolve_transfers(round, route, (input.requests, &mut transfers))?;
    let carried = transfers.carried(input.requests.len());
    ipc::endpoint(round.arena, route.peer).ok_or(AxiomError::PeerClosed)?;
    let owner = binding.pin(round.arena, end);
    let mut pair = owner.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.ticket();
    let full = pair.call_table_full()?;
    check_cycles(round.arena, pair.peer().queued_in(), carried)?;
    if full == Some(true) {
        return Err(AxiomError::TooManyCalls.into());
    }
    let needs_entries = full.is_none();
    round.memory.settled()?;
    let needs_growth = reply.capacity > round.handles.free_slots();
    if needs_growth {
        round.handles.check_room(reply.capacity)?;
    }
    // `OutOfMemory` comes before `TimedOut`. A passed deadline ends the call below,
    // after the allocations.
    let copy = space.copy_space(&round.memory.ready_past_deadline()?);
    let thread = round.identity.thread;
    let RequestDraft {
        entries,
        mut payload,
        record,
    } = stage_request(
        DraftSource::Arena(round.arena, thread),
        (&owner, route, needs_entries),
        (input, &request, &copy),
    )?;
    let Some(prefix) = payload.as_mut_slice().first_chunk_mut::<2>() else {
        panic!("validated call request lacks its ID");
    };
    if needs_growth {
        round.handles.ensure(round.arena, reply.capacity)?;
    }

    let binding = (input.handle, end);
    let prepare_reference = round.memory.has_running_space();
    let retain = !prepare_reference || !round.handles.has_idle_reference(binding);
    if retain {
        round.arena.retain(end).map_err(arena_error)?;
    }
    if let Err(error) = retain_copies(round.arena, input.requests, carried) {
        if retain {
            drop_reference(round.arena, end);
        }
        return Err(error.into());
    }

    if calls::expired(input.deadline) {
        for copied in copied_ids(input.requests, carried) {
            drop_reference(round.arena, copied);
        }
        if retain {
            drop_reference(round.arena, end);
        }
        return Err(AxiomError::TimedOut.into());
    }

    let member = (round.identity.member_index, thread);
    if prepare_reference {
        round.handles.lend_reference(round.arena, (binding, thread));
    }
    let cleanup = round
        .local
        .reply_cleanup_at(member)
        .unwrap_or_else(|| panic!("a call lost its process membership"));
    assert!(cleanup.is_none(), "thread already registered call cleanup");
    let cleanup = cleanup.insert(CallCleanup {
        call: record,
        slots: [None; MESSAGE_HANDLES],
    });
    let Some(slots) = cleanup.slots.get_mut(..reply.capacity) else {
        panic!("validated reply slots exceed the limit");
    };
    assert!(
        round.handles.reserve(slots).is_ok(),
        "validated reply slots did not fit"
    );
    let id = calls::publish(&mut pair, (&mut cleanup.call, entries));
    *prefix = id.to_le_bytes();

    move_or_copy(
        (round.arena, round.handles, (caller, round.local)),
        input.requests,
        (&transfers, effects, true),
    );
    pair.peer_mut().push(NativeMessage {
        payload,
        transfers: transfers.entries,
        count: input.requests.len(),
        sender_label: round.identity.label,
    });
    #[cfg(feature = "test-smp-ipc")]
    pair.check_commit(ticket);
    drop(pair);
    drop(space);
    wake_moves(round, (input.requests, &transfers, effects));
    signal(round.arena, route.peer, Conditions::READABLE);
    #[cfg(any(feature = "test-ipc", feature = "test-netd", feature = "test-services"))]
    crate::tests::after_call_commit(round.arena, caller, (route.peer, id));
    Ok(member)
}

struct RequestDraft {
    entries: Option<IpcRecord<Entries>>,
    payload: Payload,
    record: Active,
}

enum DraftSource<'a> {
    Arena(&'a ObjectArena, ObjectId),
    Mapped(ThreadPlace, IpcPayer, IpcPayer),
}

#[inline(never)]
fn stage_request(
    source: DraftSource<'_>,
    (owner, route, needs_entries): (&PairOwner, Route, bool),
    (input, request, copy): (&Input<'_>, &CheckedBuffer<'_, Read>, &CopySpace<'_>),
) -> Result<RequestDraft, AxiomError> {
    let table = if needs_entries {
        IpcUsage::record::<Entries>()
    } else {
        IpcUsage::default()
    };
    let mut reply_usage = Payload::usage(input.reply.bytes.len())?;
    reply_usage.records = Active::BYTES;
    let (growth, place, [sender, peer, caller]) = match source {
        DraftSource::Arena(arena, thread) => (
            Growth::Allowed,
            crate::process::thread_ref(arena, thread)?.place,
            [
                IpcPayer::of(arena, route.sender),
                IpcPayer::of(arena, route.peer),
                IpcPayer::of(arena, thread),
            ],
        ),
        DraftSource::Mapped(place, pair_payer, caller_payer) => (
            Growth::MappedOnly,
            place,
            [
                if needs_entries {
                    pair_payer.clone()
                } else {
                    IpcPayer::ROOT
                },
                pair_payer,
                caller_payer,
            ],
        ),
    };
    let [entry_charge, request_charge, reply_charge] = IpcCharge::reserve([
        (sender, table),
        (peer, Payload::usage(request.len())?),
        (caller, reply_usage),
    ])?;
    let entries = if needs_entries {
        Some(Entries::allocate(entry_charge, growth)?)
    } else {
        None
    };
    let mut payload = Payload::allocate_charged(request.len(), (request_charge, growth))?;
    request.read_part_in(copy, (0, payload.as_mut_slice()));
    let Some(original) = payload.as_slice().first_chunk::<2>().copied() else {
        panic!("validated call request lacks its ID");
    };
    let record = allocate_reply(
        owner,
        input,
        (route, original, (place, reply_charge, growth)),
    )?;
    Ok(RequestDraft {
        entries,
        payload,
        record,
    })
}

#[inline(never)]
fn allocate_reply(
    endpoint: &PairOwner,
    input: &Input<'_>,
    (route, original, (place, charge, growth)): (Route, [u8; 2], (ThreadPlace, IpcCharge, Growth)),
) -> Result<Active, AxiomError> {
    let payload = Payload::allocate_buffer(input.reply.bytes.len(), (&charge, growth))?;
    Active::allocate(
        endpoint,
        (charge, growth),
        (
            input.handle,
            place,
            Call {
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
        ),
    )
}

/// On a refusal the same committed call continues globally until it ends.
#[inline(never)]
fn continue_local(
    caller: ObjectId,
    member: (MemberIndex, ObjectId),
    (output, first_park): (&Outputs, Option<Block>),
) -> Result<(), Fallback> {
    if output.capacity != 0 {
        return Err(Fallback::Handles);
    }
    let mut linked = first_park.is_some();
    if let Some(block) = first_park {
        park_local(block);
    }
    while let Some(block) = continue_round((caller, member), output, &mut linked)? {
        park_local(block);
    }
    #[cfg(feature = "test-smp-ipc")]
    local::counts::record(&local::counts::DELIVERIES, Ok(()));
    #[cfg(feature = "user-page-hooks")]
    crate::tests::hooks::after_round();
    Ok(())
}

fn park_local(block: Block) {
    #[cfg(feature = "test-smp-ipc")]
    local::counts::record(&local::counts::PARKS, Ok(()));
    #[cfg(feature = "user-page-hooks")]
    crate::tests::hooks::after_round();
    scheduler::park(block);
}

#[inline(never)]
fn continue_round(
    (caller, member): (ObjectId, (MemberIndex, ObjectId)),
    output: &Outputs,
    linked: &mut bool,
) -> Result<Option<Block>, Fallback> {
    let claim = RunningClaim::current();
    let running = claim.matching(caller).ok_or(Fallback::Claim)?;
    let (_, thread) = member;
    debug_assert_eq!(running.identity.thread, thread);
    #[cfg(feature = "job-recount")]
    let _active = ipc::recount::Activity::enter();
    #[cfg(feature = "test-user-copy")]
    let _hidden = crate::tests::user_copy::HiddenUserHalf::new(running.identity.root.root());

    let state = running.process.lock();
    let memory = UserMemory::local(running.identity.space, running.space);
    let space = memory.lock_local();
    let active = state
        .local
        .active_call_at(member)
        .unwrap_or_else(|| panic!("committed call lost its owner"));
    let mut call = active.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = call.ticket();
    let place = scheduler::current_place();
    if core::mem::take(linked) {
        call.peer_waiters().remove(place, 0);
    }

    local::admit(&state, || call.watched())?;
    space.check_live()?;
    match &call.phase {
        Phase::Waiting if !call.revoked && call.peer_open() && !call.expired() => {
            scheduler::clear_wake_only();
            call.peer_waiters().push_back((place, 0, thread));
            *linked = true;
            #[cfg(feature = "test-smp-ipc")]
            call.check_commit(ticket);
            Ok(Some(Block::Message {
                deadline: call.deadline,
            }))
        }
        Phase::Arrived(reply) if reply.count == 0 => {
            let bytes = space.check(&output.bytes)?;
            let info = space.check(&output.info)?;
            let present = memory.pages_present().ok_or(Fallback::Pages)?;
            let copy = space.copy_space(&present);
            let (payload, header) = reply_bytes(&call, reply);
            bytes.write_part_in(&copy, (0, payload));
            info.write_part_in(&copy, (0, &header));
            let _ = call.deliver();
            #[cfg(feature = "test-smp-ipc")]
            call.check_commit(ticket);
            Ok(None)
        }
        Phase::Arrived(_) => Err(Fallback::Handles),
        Phase::Waiting | Phase::Failed => Err(Fallback::Refused),
        Phase::Delivered => panic!("delivered call waited for a reply"),
    }
}

fn reply_bytes<'a>(call: &'a Call, reply: &calls::Reply) -> (&'a [u8], [u8; MessageInfo::SIZE]) {
    let Some(payload) = call.payload.as_slice().get(..reply.len) else {
        panic!("reply exceeds its reserved buffer");
    };
    let header = MessageInfo {
        byte_count: u32::try_from(reply.len).unwrap_or_else(|_| panic!("reply length fits")),
        handle_count: u32::try_from(reply.count).unwrap_or_else(|_| panic!("reply count fits")),
        sender_label: reply.label,
        reserved: [0; 2],
    };
    (payload, header.encode())
}

/// Waits for the reply and delivers it, in one hold if its pages are there. From
/// here on only the record of the call and its deadline count.
#[inline(never)]
fn reply_round(
    round: &mut Round<'_>,
    member: (MemberIndex, ObjectId),
    output: &Outputs,
) -> Result<(), Stop> {
    let mut call = round
        .local
        .active_call_at(member)
        .unwrap_or_else(|| panic!("committed call lost its owner"))
        .lock();
    match call.phase {
        Phase::Arrived(_) => {
            drop(call);
            return deliver(round, member, output);
        }
        Phase::Failed => return Err(AxiomError::OutcomeUnknown.into()),
        Phase::Waiting => {}
        Phase::Delivered => panic!("delivered call waited for a reply"),
    }
    if call.revoked || !call.peer_open() || call.expired() {
        return Err(AxiomError::OutcomeUnknown.into());
    }

    // The reply wakes this thread itself, because it finds the call by its entry.
    let (peer, deadline) = (call.peer, call.deadline);
    round
        .wait
        .register_channel((peer, Interest::CallPeer), call.peer_waiters());
    Err(Stop::Event(Block::Message { deadline }))
}

#[inline(never)]
fn deliver(
    round: &mut Round<'_>,
    member: (MemberIndex, ObjectId),
    output: &Outputs,
) -> Result<(), Stop> {
    let space = round.memory.lock_space(round.arena)?;
    let bytes = space.check(&output.bytes)?;
    let records = space.check(&output.records)?;
    let info = space.check(&output.info)?;
    // The reply arrived in time, so the deadline ends only a wait for a page.
    let copy = space.copy_space(&round.memory.ready_past_deadline()?);
    let cleanup = round
        .local
        .reply_cleanup_at(member)
        .and_then(Option::as_mut)
        .unwrap_or_else(|| panic!("delivery lost its reservation"));
    let mut call = cleanup.call.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = call.ticket();
    let Phase::Arrived(reply) = &call.phase else {
        panic!("delivery has no reply");
    };
    let (payload, header) = reply_bytes(&call, reply);
    let mut encoded = [0; MESSAGE_HANDLES * ReceivedHandle::SIZE];
    let Some(encoded) = encoded.get_mut(..reply.count * ReceivedHandle::SIZE) else {
        panic!("reply exceeds its reserved handles");
    };

    let (words, _) = encoded.as_chunks_mut::<{ ReceivedHandle::SIZE }>();
    for ((word, transfer), reserved) in words
        .iter_mut()
        .zip(reply.handles())
        .zip(&mut cleanup.slots)
    {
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
    bytes.write_part_in(&copy, (0, payload));
    records.write_part_in(&copy, (0, encoded));
    info.write_part_in(&copy, (0, &header));

    let reply = call.deliver();
    #[cfg(feature = "test-smp-ipc")]
    call.check_commit(ticket);
    drop(call);
    drop(space);
    calls::leave_reply(round.arena, &reply);
    Ok(())
}

/// Takes the call back. A thread that is marked does this too, because nobody does it for
/// a stopped one.
#[inline(never)]
fn finish(caller: ObjectId, member: (MemberIndex, ObjectId), continuation: Result<(), Fallback>) {
    let mut references = [None; 1 + MESSAGE_HANDLES];
    let owner = match continuation {
        Ok(()) => take_local_owner(caller, (member, &mut references)),
        Err(_) => objects::with_objects(|arena, _| {
            with_handle_state(arena, caller, |_, state| {
                Ok::<_, AxiomError>(calls::take(state, (member, &mut references)))
            })
            .ok()
            .flatten()
        }),
    }
    .unwrap_or_else(|| panic!("finishing thread lost its call"));
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Release);
    // The reply backing and its charge leave before the logical references.
    let handle = owner.handle();
    drop(owner);

    let [Some(end), transfers @ ..] = references else {
        panic!("call cleanup has no endpoint reference");
    };
    let returned = RunningClaim::current()
        .matching(caller)
        .is_some_and(|running| {
            running
                .process
                .lock()
                .handles
                .return_reference((handle, end.id()), member.1)
        });
    if !returned {
        objects::release_handle(end);
    }
    for reference in transfers.into_iter().flatten() {
        objects::release_handle(reference);
    }
}

fn take_local_owner(
    caller: ObjectId,
    call: (
        (MemberIndex, ObjectId),
        &mut [Option<objects::HandleRef>; 1 + MESSAGE_HANDLES],
    ),
) -> Option<calls::DetachedCall> {
    let claim = RunningClaim::current();
    let running = claim
        .matching(caller)
        .unwrap_or_else(|| panic!("local cleanup lost its claim"));
    #[cfg(feature = "job-recount")]
    let _activity = ipc::recount::Activity::enter();
    calls::take(&mut running.process.lock(), call)
}
