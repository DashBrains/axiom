//! Native byte-only rounds under the caller's Process, Space, and Pair.

use abi::channel::{MessageInfo, QUEUE_MESSAGES};
use abi::{AxiomError, Handle};
use handle_table::Access;
use object_arena::ObjectId;

use super::{RECEIVE, ReceiveBuffers, SEND, payload_buffer};
use crate::ipc::{BoundEnd, Interest, LockedEnd, NativeMessage, Payload, calls};
use crate::objects::HandleState;
use crate::scheduler::RunningClaim;
use crate::syscall::user_memory::UserMemory;

#[derive(Clone, Copy)]
pub(crate) enum Fallback {
    Claim,
    Binding,
    Handles,
    Pages,
    Watched,
    Reply,
    Refused,
    Allocation,
    Marked,
}

impl From<AxiomError> for Fallback {
    fn from(_: AxiomError) -> Self {
        Self::Refused
    }
}

#[cfg(feature = "test-smp-ipc")]
mod counts {
    use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use super::Fallback;

    pub(super) static SENDS: AtomicUsize = AtomicUsize::new(0);
    pub(super) static RECEIVES: AtomicUsize = AtomicUsize::new(0);
    static REASONS: [AtomicUsize; Fallback::Marked as usize + 1] =
        [const { AtomicUsize::new(0) }; Fallback::Marked as usize + 1];

    pub(super) fn record(operation: &AtomicUsize, result: Result<(), Fallback>) {
        match result {
            Ok(()) => operation.fetch_add(1, Relaxed),
            Err(reason) => reason_counter(reason).fetch_add(1, Relaxed),
        };
    }

    fn reason_counter(reason: Fallback) -> &'static AtomicUsize {
        REASONS
            .get(reason as usize)
            .unwrap_or_else(|| panic!("local fallback counter"))
    }

    pub(crate) fn commits() -> (usize, usize) {
        (SENDS.load(Relaxed), RECEIVES.load(Relaxed))
    }

    pub(crate) fn fallbacks(reason: Fallback) -> usize {
        reason_counter(reason).load(Relaxed)
    }
}

#[cfg(feature = "test-smp-ipc")]
pub(crate) use counts::{commits, fallbacks};

pub(super) fn send((caller, handle): (ObjectId, Handle), bytes: (u64, u64), count: u64) -> bool {
    let result = if count == 0 {
        run(caller, (handle, SEND), |round| send_round(round, bytes))
    } else {
        Err(Fallback::Handles)
    };
    #[cfg(feature = "test-smp-ipc")]
    counts::record(&counts::SENDS, result);
    finish(result)
}

pub(super) fn receive(caller: ObjectId, handle: Handle, args: [u64; 5]) -> bool {
    let result = run(caller, (handle, RECEIVE), |round| {
        receive_round(round, args)
    });
    #[cfg(feature = "test-smp-ipc")]
    counts::record(&counts::RECEIVES, result);
    finish(result)
}

/// Whether the round committed. Every guard is gone here, so the test hooks can
/// count it like a global round.
fn finish(result: Result<(), Fallback>) -> bool {
    #[cfg(feature = "user-page-hooks")]
    if result.is_ok() {
        crate::tests::hooks::after_round();
    }
    result.is_ok()
}

struct LocalRound<'a> {
    state: &'a HandleState,
    end: BoundEnd<'a>,
    memory: UserMemory<'a>,
    label: u64,
}

#[inline(never)]
fn run<T>(
    caller: ObjectId,
    access: (Handle, Access),
    work: impl FnOnce(&LocalRound<'_>) -> Result<T, Fallback>,
) -> Result<(), Fallback> {
    let claim = RunningClaim::current();
    let running = claim.matching(caller).ok_or(Fallback::Claim)?;
    #[cfg(debug_assertions)]
    assert!(!crate::objects::is_held_here(), "local IPC entered OBJECTS");
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::before_competing_lock();
    #[cfg(feature = "job-recount")]
    let _active = crate::ipc::recount::Activity::enter();
    #[cfg(feature = "test-user-copy")]
    let _hidden = crate::tests::user_copy::HiddenUserHalf::new(running.identity.root.root());

    let state = running.process.lock();
    if state.ended {
        return Err(Fallback::Marked);
    }
    let end = state
        .handles
        .native_cached(access)?
        .ok_or(Fallback::Binding)?;
    let round = LocalRound {
        state: &state,
        end,
        memory: UserMemory::local(running.identity.space, running.space),
        label: running.identity.label,
    };
    let detached = work(&round)?;
    drop(state);
    drop(detached);
    Ok(())
}

impl LocalRound<'_> {
    // The claim pins the process and its space through stop. Close, move and
    // end take Process before changing the binding or closing admission.
    // The live binding retains Pair, so Pair::release cannot free this loan.
    // Unmap, protect and space end take Space before changing copy access.
    // Peer loss and watcher insertion take Pair before changing admission.
    // A direct mark before the Acquire check denies this effect. A later mark
    // stops the next round. All these checks run with the effect owners held.
    fn lock_pair(&self) -> Result<LockedEnd<'_>, Fallback> {
        let pair = self.end.lock();
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::before_local_admission();
        self.state.admit().map_err(|_| Fallback::Marked)?;
        if pair.here().watched || pair.peer().watched {
            return Err(Fallback::Watched);
        }
        Ok(pair)
    }
}

fn send_round(round: &LocalRound<'_>, bytes: (u64, u64)) -> Result<(), Fallback> {
    let buffer = payload_buffer(bytes, round.end.limits)?;
    let space = round.memory.lock_local();
    space.check_live()?;
    let payload = space.check(&buffer)?;
    let present = round.memory.pages_present().ok_or(Fallback::Pages)?;
    let allocate = || Payload::allocate_local(payload.len()).map_err(|_| Fallback::Allocation);
    // Longer input can select a reply. Classify it before staging any charge.
    let draft = (payload.len() < 2).then(allocate).transpose()?;
    let mut pair = round.lock_pair()?;

    let copy = space.copy_space(&present);
    let may_reply = pair.send_may_reply(payload.len())?;
    let mut prefix = [0; 2];
    if may_reply {
        payload.read_part_in(&copy, (0, &mut prefix));
        if u16::from_le_bytes(prefix) >= calls::FIRST_ID {
            return Err(Fallback::Reply);
        }
    }
    if may_reply && pair.peer().queue.len() == QUEUE_MESSAGES {
        return Err(Fallback::Refused);
    }

    let mut draft = match draft {
        Some(draft) => draft,
        None => allocate()?,
    };
    let bytes = draft.as_mut_slice();
    let (offset, rest) = if may_reply {
        let Some((first, rest)) = bytes.split_first_chunk_mut::<2>() else {
            panic!("classified prefix fits the draft");
        };
        *first = prefix;
        (2, rest)
    } else {
        (0, bytes)
    };
    payload.read_part_in(&copy, (offset, rest));
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::pair_commit();
    pair.peer_mut().push(NativeMessage {
        payload: draft,
        transfers: Default::default(),
        count: 0,
        sender_label: round.label,
    });
    Ok(())
}

fn receive_round(round: &LocalRound<'_>, args: [u64; 5]) -> Result<Payload, Fallback> {
    let buffers = ReceiveBuffers::new(args, round.end.limits)?;
    if !buffers.handles.is_empty() {
        return Err(Fallback::Handles);
    }

    let space = round.memory.lock_local();
    let bytes = space.check(&buffers.bytes)?;
    let info = space.check(&buffers.info)?;
    let present = round.memory.pages_present().ok_or(Fallback::Pages)?;
    let mut pair = round.lock_pair()?;
    let (length, count, sender_label) = pair.front_dimensions()?;
    if count != 0 {
        return Err(Fallback::Handles);
    }
    if length > bytes.len() {
        return Err(Fallback::Refused);
    }

    let copy = space.copy_space(&present);
    let header = MessageInfo {
        byte_count: u32::try_from(length).map_err(|_| Fallback::Refused)?,
        sender_label,
        ..MessageInfo::default()
    };
    let message = pair
        .pop_message()
        .unwrap_or_else(|| panic!("validated front disappeared"));
    bytes.write_part_in(&copy, (0, message.payload.as_slice()));
    info.write_part_in(&copy, (0, &header.encode()));
    pair.here_mut().wake(Interest::Room);
    Ok(message.payload)
}
