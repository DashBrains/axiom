//! Commits a byte-only request and its first wait under the local owners.

use abi::Handle;
use abi::channel::{CallRequest, MESSAGE_HANDLES};
use object_arena::ObjectId;

use super::{ACCESS, DraftSource, Input, Outputs, RequestDraft, buffers, stage_request};
use crate::ipc::{Interest, NativeMessage, Transfer, calls};
use crate::objects::{CallCleanup, MemberIndex};
use crate::scheduler::{self, Block, RunningClaim};
use crate::syscall::{
    messages::{
        Route,
        local::{self, Fallback},
    },
    user_memory::{Read, UserBuffer, UserMemory},
};

#[inline(never)]
pub(super) fn start(
    (caller, handle): (ObjectId, Handle),
    (pointer, deadline, output): (u64, u64, &mut Option<Outputs>),
) -> Result<((MemberIndex, ObjectId), Block), Fallback> {
    #[cfg(any(feature = "test-ipc", feature = "test-netd", feature = "test-services"))]
    if crate::tests::call_commit_needs_arena(caller) {
        return Err(Fallback::Claim);
    }
    let claim = RunningClaim::current();
    let running = claim.matching(caller).ok_or(Fallback::Claim)?;
    #[cfg(debug_assertions)]
    assert!(
        !crate::objects::is_held_here(),
        "local call start entered OBJECTS"
    );
    #[cfg(feature = "job-recount")]
    let _activity = crate::ipc::recount::Activity::enter();
    #[cfg(feature = "test-user-copy")]
    let _hidden = crate::tests::user_copy::HiddenUserHalf::new(running.identity.root.root());

    let mut state = running.process.lock();
    if state.ended {
        return Err(Fallback::Marked);
    }
    let (end, bound) = state
        .handles
        .native_cached((handle, ACCESS))?
        .ok_or(Fallback::Binding)?;
    let binding = (handle, end);
    if !state.handles.has_idle_reference(binding) {
        return Err(Fallback::Binding);
    }
    let memory = UserMemory::local(running.identity.space, running.space);
    let space = memory.lock_local();
    let descriptor = UserBuffer::<Read>::new(pointer, CallRequest::SIZE as u64)?;
    let descriptor = space.check(&descriptor)?;
    let present = memory.pages_present().ok_or(Fallback::Pages)?;
    let mut raw = [0; CallRequest::SIZE];
    descriptor.read_part_in(&space.copy_space(&present), (0, &mut raw));
    let shape = CallRequest::decode(&raw);
    let (request, reply) = buffers(shape, bound.limits)?;
    if shape.request_count != 0 || reply.capacity != 0 {
        return Err(Fallback::Handles);
    }
    let route = Route {
        sender: end,
        peer: bound.peer,
    };
    let owner = bound.pin_local();
    let request_bytes = space.check(&request.bytes)?;
    space.validate_deferred(&reply.bytes)?;
    space.validate_deferred(&reply.info)?;
    let present = memory.pages_present().ok_or(Fallback::Pages)?;

    let mut pair = owner.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.ticket();
    local::admit(&state, || pair.here().watched || pair.peer().watched)?;
    let full = pair.call_table_full()?;
    if full == Some(true) {
        return Err(Fallback::Refused);
    }
    let copy = space.copy_space(&present);
    let place = scheduler::current_place();
    let thread = running.identity.thread;
    let input = Input {
        handle,
        caller,
        deadline,
        request: request.bytes,
        requests: &[],
        reply: &reply,
    };
    let RequestDraft {
        entries,
        mut payload,
        record,
    } = stage_request(
        DraftSource::Mapped(place, pair.payer().clone(), state.local.ipc_payer().clone()),
        (&owner, route, full.is_none()),
        (&input, &request_bytes, &copy),
    )
    .map_err(|_| Fallback::Allocation)?;
    if calls::expired(deadline) {
        return Err(Fallback::Refused);
    }
    state.admit().map_err(|_| Fallback::Marked)?;
    let Some(prefix) = payload.as_mut_slice().first_chunk_mut::<2>() else {
        panic!("validated call request lacks its ID");
    };

    let member = (running.identity.member_index, thread);
    state.handles.lend_idle_reference(binding, thread);
    let cleanup = state
        .local
        .reply_cleanup_at(member)
        .unwrap_or_else(|| panic!("a call lost its process membership"));
    assert!(cleanup.is_none(), "thread already registered call cleanup");
    let cleanup = cleanup.insert(CallCleanup {
        call: record,
        slots: [None; MESSAGE_HANDLES],
    });
    let id = calls::publish(&mut pair, (&mut cleanup.call, entries));
    *prefix = id.to_le_bytes();
    scheduler::clear_wake_only();
    pair.peer_mut()
        .waiters(Interest::CallPeer)
        .push_back((place, 0, thread));
    pair.peer_mut().push(NativeMessage {
        payload,
        transfers: [Transfer::default(); MESSAGE_HANDLES],
        count: 0,
        sender_label: running.identity.label,
    });
    #[cfg(feature = "test-smp-ipc")]
    pair.check_commit(ticket);
    *output = Some(reply);
    Ok((member, Block::Message { deadline }))
}
