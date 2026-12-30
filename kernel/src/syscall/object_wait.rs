//! `object_wait`: a wait for conditions of one object (ADR 0061). It is
//! provisional, so only a program built for this ABI version reaches it.
//!
//! The call only says that something is worth a look. It takes no message and
//! no exit, so other threads can wait for the same object.

use abi::clock::tick_of_deadline;
use abi::conditions::Conditions;
use abi::{AxiomError, Rights};
use object_arena::ObjectId;

use super::user_handle;
use super::user_memory::{Round, Stop, complete};
use crate::ipc::{self, Endpoint, Interest};
use crate::objects::wait::{CallError, Event, NEVER};
use crate::objects::{Object, ObjectArena, ThreadLife, arena_error, device};
use crate::process;
use crate::scheduler::{self, Block, clock};

/// One condition of an object, as it is in this hold.
#[derive(Clone, Copy)]
struct Watch {
    condition: Conditions,
    holds: bool,
    /// Where every change that can make the condition true wakes the thread.
    place: (ObjectId, Event),
}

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

    complete(caller, |round| {
        let Round {
            arena,
            handles,
            wait,
            ..
        } = round;
        let (_, held, id) = handles.resolve(handle)?;
        let conditions = conditions.ok_or(AxiomError::InvalidArgument)?;
        let block = block(arena.get(id).map_err(arena_error)?, deadline)?;
        let watches = watches(arena, id, conditions)?;
        if !held.contains(needed(conditions)) {
            return Err(AxiomError::AccessDenied.into());
        }
        if id == scheduler::current_thread() {
            return Err(AxiomError::InvalidArgument.into());
        }

        let watches = watches.iter().flatten();
        let holding = watches.clone().filter(|watch| watch.holds);
        let found = holding
            .map(|watch| watch.condition)
            .reduce(Conditions::union);
        if let Some(found) = found {
            return Ok(found.bits().into());
        }
        if deadline != NEVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }

        for watch in watches {
            wait.register(arena, watch.place);
        }
        Err(Stop::Event(block))
    })
}

/// How a thread parks that waits for `object`.
///
/// # Errors
///
/// `WrongKind` for an object without conditions. The network device is polled,
/// so it has none here.
fn block(object: &Object, deadline: u64) -> Result<Block, AxiomError> {
    match object {
        Object::Channel(_) => Ok(Block::Message { deadline }),
        Object::Process(_) => Ok(Block::Process { deadline }),
        Object::Thread(_) => Ok(Block::Thread { deadline }),
        Object::Device(_) => Ok(Block::Device { deadline }),
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::AddressSpace(_)
        | Object::Memory(_)
        | Object::File(_)
        | Object::Directory(_)
        | Object::NetDevice
        | Object::DevicesRoot => Err(AxiomError::WrongKind),
    }
}

/// The rights that a wait for `conditions` needs.
fn needed(conditions: Conditions) -> Rights {
    const RIGHTS: [(Conditions, Rights); Conditions::EACH.len()] = [
        (Conditions::READABLE, Rights::READ),
        (Conditions::WRITABLE, Rights::WRITE),
        (Conditions::CLOSED, Rights::WRITE),
        (Conditions::SETTLED, Rights::READ),
    ];

    RIGHTS
        .into_iter()
        .filter(|&(condition, _)| conditions.contains(condition))
        .map(|(_, right)| right)
        .fold(Rights::NONE, Rights::union)
}

/// Looks at each of the `conditions` of the object `id`.
///
/// # Errors
///
/// `Unsupported` if the object does not have one of them.
fn watches(
    arena: &ObjectArena,
    id: ObjectId,
    conditions: Conditions,
) -> Result<[Option<Watch>; Conditions::EACH.len()], AxiomError> {
    let mut watches = [None; Conditions::EACH.len()];
    for (condition, watch) in conditions.iter().zip(watches.iter_mut()) {
        *watch = Some(look(arena, id, condition)?);
    }
    Ok(watches)
}

/// Looks at one condition of the object `id`.
///
/// # Errors
///
/// `Unsupported` if the object does not have it.
fn look(arena: &ObjectArena, id: ObjectId, condition: Conditions) -> Result<Watch, AxiomError> {
    let (holds, place) = match (arena.get(id).map_err(arena_error)?, condition) {
        (Object::Channel(end), Conditions::READABLE) => (
            end.has_message() || !ipc::peer_has_writer(arena, end),
            (id, Event::Channel(Interest::Message)),
        ),
        // The queue for what this end sends is at the other end.
        (Object::Channel(end), Conditions::WRITABLE) => (
            ipc::endpoint(arena, end.peer()).is_none_or(Endpoint::has_room),
            (end.peer(), Event::Channel(Interest::Room)),
        ),
        // An old channel has no single reader that could be lost.
        (Object::Channel(end), Conditions::CLOSED) if end.is_native() => (
            !ipc::peer_has_reader(arena, end),
            (end.peer(), Event::Channel(Interest::ReaderLoss)),
        ),
        (Object::Process(_), Conditions::SETTLED) => {
            (process::is_settled(arena, id), (id, Event::Process))
        }
        (Object::Thread(thread), Conditions::SETTLED) => {
            let [thread] = thread.as_ref();
            (
                matches!(thread.state, ThreadLife::Stopped(_)),
                (id, Event::Thread),
            )
        }
        (Object::Device(_), Conditions::SETTLED) => {
            (device::is_settled(arena, id)?, (id, Event::Device))
        }
        _ => return Err(AxiomError::Unsupported),
    };

    Ok(Watch {
        condition,
        holds,
        place,
    })
}
