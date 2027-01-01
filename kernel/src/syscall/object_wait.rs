//! `object_wait`: a wait for conditions of one object (ADR 0061). It is
//! provisional, so only a program built for this ABI version reaches it.
//!
//! The call only says that something is worth a look. It takes no message and
//! no exit, so other threads can wait for the same object.

use abi::AxiomError;
use abi::clock::tick_of_deadline;
use abi::conditions::Conditions;
use object_arena::ObjectId;

use super::user_handle;
use super::user_memory::{Round, Stop, complete};
use crate::objects::conditions::{holding, needed, watches};
use crate::objects::wait::{CallError, NEVER};
use crate::objects::{Object, arena_error};
use crate::scheduler::{Block, clock};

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
            identity,
            ..
        } = round;
        let (_, held, id) = handles.resolve(handle)?;
        let conditions = conditions.ok_or(AxiomError::InvalidArgument)?;
        let block = block(arena.get(id).map_err(arena_error)?, deadline)?;
        let watches = watches(arena, id, conditions)?;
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

        for place in watches.iter().flatten().filter_map(|watch| watch.place) {
            wait.register(arena, place);
        }
        Err(Stop::Event(block))
    })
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
        | Object::WaitSet(_)
        | Object::MediatedPorts
        | Object::DevicesRoot
        | Object::Interrupt(_) => Err(AxiomError::WrongKind),
    }
}
