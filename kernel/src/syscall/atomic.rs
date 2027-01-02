//! The calls for a word in memory on which threads wait (ADR 0061). They are
//! provisional, so only a program built for this ABI version reaches them. They
//! need no handle: a program can wait where it can read, and wake others where it
//! can write.

use abi::AxiomError;
use abi::atomic::{CHANGED, PRIVATE, WOKEN, WORD_BYTES};
use abi::clock::tick_of_deadline;
use abi::memory::Permissions;
use mapping_table::Usage;
use object_arena::ObjectId;

use super::memory::refused;
use super::user_memory::{Read, Stop, UserBuffer, UserMemory, complete, complete_before};
use crate::objects::wait::{CallError, NEVER};
use crate::objects::word::{self, Key, WordEnd};
use crate::objects::{Object, ObjectArena, arena_error, with_objects};
use crate::scheduler::{Block, clock};

/// Who can meet at a word.
#[derive(Clone, Copy)]
enum Scope {
    /// The threads of one program, by the address.
    Private,
    /// Everyone who has mapped the memory object, by the place in it.
    Object,
}

/// The aligned address of a word, and the scope that the program has
/// stated for it.
#[derive(Clone, Copy)]
struct Word {
    address: u64,
    scope: Scope,
}

impl Word {
    /// # Errors
    ///
    /// `InvalidArgument` for an unknown flag, and for an address that is no
    /// multiple of 4.
    fn new(address: u64, flags: u64) -> Result<Self, AxiomError> {
        let scope = match u32::try_from(flags) {
            Ok(0) => Scope::Object,
            Ok(PRIVATE) => Scope::Private,
            _ => return Err(AxiomError::InvalidArgument),
        };
        if !address.is_multiple_of(WORD_BYTES) {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(Self { address, scope })
    }

    /// The key for a program that needs `access` to the word. A private key needs
    /// no look at the mapping.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the word is not mapped with `access`, or if it is a
    /// register of a device. If its range is changing, the round ends to wait.
    fn key(
        self,
        arena: &ObjectArena,
        (memory, access): (&UserMemory<'_>, Permissions),
    ) -> Result<Key, Stop> {
        let address = self.address;
        if matches!(self.scope, Scope::Private) {
            let space = memory.space();
            return Ok(Key::Private { space, address });
        }

        let state = memory.state_in(arena)?;
        state.check_live()?;
        let region = state
            .mappings()
            .region(address)
            .map_err(|refusal| refused(refusal.into(), memory, memory.space()))?;
        match region.usage {
            Usage::Mapped(mapping) if mapping.permissions.contains(access) => {
                let object = arena.get(mapping.object).map_err(arena_error)?;
                if object.as_memory()?.registers().is_some() {
                    return Err(AxiomError::InvalidArgument.into());
                }
                Ok(Key::Object {
                    object: mapping.object,
                    offset: mapping.offset + (address - region.span.start()),
                })
            }
            Usage::Mapped(_) | Usage::Reserved | Usage::Free => {
                Err(AxiomError::InvalidArgument.into())
            }
        }
    }
}

/// `atomic_wait(address, expected, flags, deadline)`. The load and the
/// registration are in one hold, and so is the search of a wake. So a wake that
/// follows a store finds the thread, or the thread finds the store.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn wait(
    caller: ObjectId,
    address: u64,
    expected: u64,
    flags: u64,
    deadline: u64,
) -> Result<u64, CallError> {
    #[cfg(feature = "test-futex")]
    crate::tests::futex::record_atomic_call();

    let word = Word::new(address, flags)?;
    let expected = u32::try_from(expected).map_err(|_| AxiomError::InvalidArgument)?;
    let buffer = UserBuffer::<Read>::new(address, WORD_BYTES)?;
    let deadline = tick_of_deadline(deadline);

    complete_before(caller, deadline, |round| {
        match round.wait.word_end() {
            Some(WordEnd::Chosen) => return Ok(WOKEN),
            Some(WordEnd::Unmapped) => return Err(AxiomError::InvalidArgument.into()),
            None => {}
        }

        if round.memory.load_word(round.arena, &buffer)? != expected {
            return Ok(CHANGED);
        }
        if deadline != NEVER && clock::ticks() >= deadline {
            return Err(AxiomError::TimedOut.into());
        }

        let key = word.key(round.arena, (&round.memory, Permissions::READ))?;
        let place = (key, round.memory.space(), address);
        round.wait.register_word(round.arena, place);
        Err(Stop::Event(Block::Word { deadline }))
    })
}

/// `atomic_wake(address, count, flags)`. The word itself is not looked at, so its
/// page can be absent. A private wake does not look at the mapping either, so it
/// finds nobody at a register, where no thread can wait.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn wake(
    caller: ObjectId,
    address: u64,
    count: u64,
    flags: u64,
) -> Result<u64, CallError> {
    #[cfg(feature = "test-futex")]
    crate::tests::futex::record_atomic_call();

    let word = Word::new(address, flags)?;
    let count = u32::try_from(count)
        .ok()
        .filter(|&count| count != 0)
        .ok_or(AxiomError::InvalidArgument)?;

    if matches!(word.scope, Scope::Private) {
        let (walk, more) = with_objects(|arena, _| {
            let space = super::caller_identity(arena, caller)?.space;
            let Object::AddressSpace(owner) = arena.get(space).map_err(arena_error)? else {
                return Err(AxiomError::WrongKind);
            };
            let owner = owner.control();
            let mut state = owner.lock();
            state.check_live()?;
            state.byte_range_end(address, WORD_BYTES)?;
            let mut walk = word::WakeWalk::new(Key::Private { space, address }, count);
            let more = word::wake_step(arena, &mut walk, Some(state.word_waiters_mut()));
            Ok((walk, more))
        })?;
        let woken = if more {
            word::finish_wake(walk)?
        } else {
            walk.woken
        };
        return Ok(woken.into());
    }

    let (walk, more) = complete(caller, |round| {
        let key = word.key(round.arena, (&round.memory, Permissions::WRITE))?;
        let mut walk = word::WakeWalk::new(key, count);
        let more = word::wake_step(round.arena, &mut walk, None);
        Ok((walk, more))
    })?;
    let woken = if more {
        word::finish_wake(walk)?
    } else {
        walk.woken
    };
    Ok(woken.into())
}
