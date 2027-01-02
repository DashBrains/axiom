//! `object_wait`: a wait for conditions of one object (ADR 0061). It is
//! provisional, so only a program built for this ABI version reaches it.
//!
//! The call only says that something is worth a look. It takes no message and
//! no exit, so other threads can wait for the same object.

use abi::clock::tick_of_deadline;
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::Access;
use object_arena::ObjectId;

use super::messages::local;
use super::user_handle;
use super::user_memory::{Round, Stop, complete};
use crate::ipc::{BoundEnd, Endpoint, Interest};
use crate::objects::conditions::{holding, needed, watches_in};
use crate::objects::wait::{self, CallError, NEVER};
use crate::objects::{Object, arena_error};
use crate::scheduler::{self, Block, RunningClaim, clock};

/// `object_wait(handle, conditions, deadline)`: the watched conditions that
/// hold, also if the deadline has passed. A wake says only that something
/// changed, so each round checks everything again.
pub(super) fn wait(caller: ObjectId, args: [u64; 3]) -> Result<u64, CallError> {
    let [handle, conditions, deadline] = args;
    let handle = user_handle(handle)?;
    let conditions = u32::try_from(conditions)
        .ok()
        .and_then(Conditions::from_bits);
    let deadline = tick_of_deadline(deadline);

    if let Some(conditions) = conditions
        && let Some(result) = wait_native(caller, (handle, conditions), deadline)
    {
        return result;
    }

    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            identity,
            ..
        } = round;
        let (_, held, id) = handles.resolve(handle)?;
        let conditions = conditions.ok_or(AxiomError::InvalidArgument)?;
        let object = arena.get(id).map_err(arena_error)?;
        let block = block(object, deadline)?;
        let channel = object.as_channel().ok();
        let native = channel
            .filter(|end| end.is_native())
            .map(|_: &Endpoint| {
                handles.native(
                    arena,
                    (handle, Access::new(ObjectKind::Channel, Rights::NONE)),
                )
            })
            .transpose()?
            .map(|(_, end)| end);
        let mut pair = native.as_ref().map(BoundEnd::lock);
        let watches = watches_in(arena, (id, conditions), pair.as_ref())?;
        if !held.contains(needed(conditions)) {
            return Err(AxiomError::AccessDenied.into());
        }
        if id == identity.thread {
            return Err(AxiomError::InvalidArgument.into());
        }

        if let Some((found, _)) = holding(&watches) {
            return Ok(found.bits().into());
        }
        if deadline != NEVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }

        if let (Some(end), Some(pair)) = (channel, pair.as_mut()) {
            let [own, peer] = channel_interests(conditions);
            if let Some(event) = own {
                wait.register_channel((id, event), pair.here_mut().waiters(event));
            }
            if let Some(event) = peer {
                wait.register_channel((end.peer(), event), pair.peer_mut().waiters(event));
            }
        } else {
            drop(pair);
            for place in watches.iter().flatten().filter_map(|watch| watch.place) {
                wait.register(arena, place);
            }
        }
        Err(Stop::Event(block))
    })
}

fn channel_interests(conditions: Conditions) -> [Option<Interest>; 2] {
    let own = conditions
        .contains(Conditions::READABLE)
        .then_some(Interest::Message);
    // Reader loss makes the peer writable too, so one peer link covers both.
    let peer = if conditions.contains(Conditions::WRITABLE) {
        Some(Interest::Room)
    } else {
        conditions
            .contains(Conditions::CLOSED)
            .then_some(Interest::ReaderLoss)
    };
    [own, peer]
}

type Links = [Option<(ObjectId, Interest)>; 2];

enum NativeRound {
    Ready(u32),
    Expired,
    Park,
}

#[inline(never)]
fn wait_native(
    caller: ObjectId,
    (handle, conditions): (Handle, Conditions),
    deadline: u64,
) -> Option<Result<u64, CallError>> {
    let supported = Conditions::READABLE | Conditions::WRITABLE | Conditions::CLOSED;
    if !supported.contains(conditions) {
        return None;
    }
    let access = Access::new(ObjectKind::Channel, needed(conditions));
    let interests = channel_interests(conditions);
    let mut links = [None; 2];
    loop {
        let Some(round) = native_round(
            (caller, (handle, access)),
            (conditions, deadline, interests),
            &mut links,
        ) else {
            if links.iter().any(Option::is_some) {
                wait::withdraw_channels(links);
            }
            return None;
        };
        #[cfg(feature = "user-page-hooks")]
        crate::tests::hooks::after_round();
        match round {
            NativeRound::Ready(found) => return Some(Ok(found.into())),
            NativeRound::Expired => return Some(Err(AxiomError::TimedOut.into())),
            NativeRound::Park => scheduler::park(Block::Message { deadline }),
        }
    }
}

#[inline(never)]
fn native_round(
    (caller, access): (ObjectId, (Handle, Access)),
    (conditions, deadline, interests): (Conditions, u64, [Option<Interest>; 2]),
    links: &mut Links,
) -> Option<NativeRound> {
    let claim = RunningClaim::current();
    let running = claim.matching(caller)?;
    let state = running.process.lock();
    let (id, end) = state.handles.native_cached(access).ok()??;
    let mut pair = end.lock();
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.ticket();
    let place = scheduler::current_place();
    let [old_own, old_peer] = core::mem::take(links);
    if let Some((_, event)) = old_own {
        pair.here_mut().waiters(event).remove(place, 0);
    }
    if let Some((_, event)) = old_peer {
        pair.peer_mut().waiters(event).remove(place, 1);
    }

    local::admit(&state, || pair.here().watched || pair.peer().watched).ok()?;
    let mut found = 0;
    for condition in conditions.iter() {
        if pair.condition_holds(condition)? {
            found |= condition.bits();
        }
    }
    if found != 0 {
        return Some(NativeRound::Ready(found));
    }
    if deadline != NEVER && clock::ticks() >= deadline {
        return Some(NativeRound::Expired);
    }

    scheduler::clear_wake_only();
    let thread = running.identity.thread;
    let [own, peer] = interests;
    if let Some(event) = own {
        pair.here_mut().waiters(event).push_back((place, 0, thread));
    }
    if let Some(event) = peer {
        pair.peer_mut().waiters(event).push_back((place, 1, thread));
    }
    *links = [
        own.map(|event| (id, event)),
        peer.map(|event| (end.peer, event)),
    ];
    #[cfg(feature = "test-smp-ipc")]
    pair.check_commit(ticket);
    Some(NativeRound::Park)
}

/// How a thread parks that waits for `object`.
///
/// # Errors
///
/// `WrongKind` for an object without conditions. The network device is polled,
/// so it has none here. An interrupt has a call of its own, which also acknowledges.
fn block(object: &Object, deadline: u64) -> Result<Block, AxiomError> {
    match object {
        Object::Channel(_) => Ok(Block::Message { deadline }),
        Object::Process(_) => Ok(Block::Process { deadline }),
        Object::Thread(_) => Ok(Block::Thread { deadline }),
        Object::FaultPort(_) => Ok(Block::FaultPort { deadline }),
        Object::Device(_) => Ok(Block::Device { deadline }),
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::AddressSpace(_)
        | Object::Memory(_)
        | Object::File(_)
        | Object::Directory(_)
        | Object::NetDevice(_)
        | Object::Job(_)
        | Object::WaitSet(_)
        | Object::MediatedPorts
        | Object::DevicesRoot
        | Object::Interrupt(_) => Err(AxiomError::WrongKind),
    }
}
