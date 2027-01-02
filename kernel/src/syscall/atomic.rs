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
use crate::objects::address_space::SpaceState;
use crate::objects::wait::{CallError, NEVER};
use crate::objects::word::{self, Key, WakeWalk, WordEnd};
use crate::objects::{ObjectArena, arena_error, with_objects};
use crate::scheduler::{self, Block, RunningClaim, clock};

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

    /// The shared key for a program that needs `access` to the word.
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
    if matches!(word.scope, Scope::Private) {
        return PrivateWait {
            buffer,
            address,
            expected,
            deadline,
        }
        .wait(caller);
    }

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

struct PrivateWait {
    buffer: UserBuffer<Read>,
    address: u64,
    expected: u32,
    deadline: u64,
}

impl PrivateWait {
    fn arm(&self, memory: &UserMemory<'_>, space: &mut SpaceState) -> Result<Option<u64>, Stop> {
        if memory.load_locked_word(space, &self.buffer)? != self.expected {
            return Ok(Some(CHANGED));
        }
        if self.deadline != NEVER && clock::ticks() >= self.deadline {
            return Err(AxiomError::TimedOut.into());
        }
        scheduler::clear_wake_only();
        space
            .private_words()
            .register(scheduler::current_place(), self.address);
        Ok(None)
    }

    #[inline(never)]
    fn wait(self, caller: ObjectId) -> Result<u64, CallError> {
        loop {
            let step = {
                let claim = RunningClaim::current();
                let running = claim.matching(caller).ok_or(AxiomError::Busy)?;
                let state = running.process.lock();
                let mut space = running.space.lock();
                let end = space.private_words().take(scheduler::current_place());
                if scheduler::is_marked() {
                    drop((space, state));
                    drop(claim);
                    if end == Some(WordEnd::Chosen) {
                        private_wake(caller, (self.address, 1), WakeKind::PassOn)?;
                    }
                    return Err(CallError::Ended);
                }
                if state.ended {
                    // End can close admission before it publishes the thread marks.
                    drop((space, state));
                    drop(claim);
                    return complete_before(caller, self.deadline, |_| {
                        Err(AxiomError::NotFound.into())
                    });
                }
                match end {
                    Some(WordEnd::Chosen) => return Ok(WOKEN),
                    Some(WordEnd::Unmapped) => return Err(AxiomError::InvalidArgument.into()),
                    None => {}
                }
                self.arm(
                    &UserMemory::new(
                        running.identity.space,
                        Some(running.space),
                        (self.deadline, None),
                    ),
                    &mut space,
                )
            };
            let result = match step {
                Ok(result) => {
                    #[cfg(feature = "user-page-hooks")]
                    crate::tests::hooks::after_round();
                    result
                }
                Err(Stop::Failed(error)) => return Err(error.into()),
                Err(Stop::AbsentPage(_) | Stop::ChangingRange(_)) => {
                    complete_before(caller, self.deadline, |round| {
                        let mut space = round.memory.state_in(round.arena)?;
                        self.arm(&round.memory, &mut space)
                    })?
                }
                Err(Stop::Event(_)) => panic!("word arm returned another event"),
            };
            if let Some(result) = result {
                return Ok(result);
            }
            scheduler::park(Block::Word {
                deadline: self.deadline,
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeKind {
    Call,
    PassOn,
}

#[inline(never)]
fn private_wake(
    caller: ObjectId,
    (address, count): (u64, u32),
    kind: WakeKind,
) -> Result<u64, CallError> {
    #[cfg(feature = "test-futex")]
    let synthetic = if scheduler::running_caller().is_none_or(|identity| identity.process != caller)
    {
        Some(with_objects(|arena, _| {
            let id = super::caller_identity(arena, caller)?.space;
            let crate::objects::Object::AddressSpace(space) = arena.get(id).map_err(arena_error)?
            else {
                return Err(AxiomError::WrongKind);
            };
            Ok((id, space.control()))
        })?)
    } else {
        None
    };
    let mut pending = None;
    loop {
        {
            let claim = RunningClaim::current();
            #[cfg(feature = "test-futex")]
            let borrowed = synthetic.as_ref().map(|(id, space)| (*id, &**space));
            #[cfg(not(feature = "test-futex"))]
            let borrowed = None;
            let (id, control) = borrowed
                .or_else(|| {
                    claim
                        .matching(caller)
                        .map(|running| (running.identity.space, running.space))
                })
                .ok_or(AxiomError::Busy)?;
            let mut space = control.lock();
            let first = pending.is_none();
            let wake = pending
                .get_or_insert_with(|| WakeWalk::new(Key::Private { space: id, address }, count));
            if !first && kind == WakeKind::Call && scheduler::is_marked() {
                space.private_words().cancel_wake(wake);
                return Err(CallError::Ended);
            }
            if let Err(error) = space.check_live() {
                space.private_words().cancel_wake(wake);
                let result = if first && kind == WakeKind::Call {
                    Err(error.into())
                } else {
                    Ok(wake.woken.into())
                };
                drop(space);
                drop(claim);

                // The end of a process closes the space before it marks the
                // threads. It does both in one OBJECTS hold.
                with_objects(|_, _| {});
                if kind == WakeKind::Call && scheduler::is_marked() {
                    return Err(CallError::Ended);
                }
                return result;
            }
            if first && kind == WakeKind::Call {
                space.byte_range_end(address, WORD_BYTES)?;
            }
            if !space.private_words().wake_step(wake) {
                return Ok(wake.woken.into());
            }
        }
        #[cfg(feature = "test-futex")]
        crate::tests::futex::between_word_wake_parts();
    }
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
        return private_wake(caller, (address, count), WakeKind::Call);
    }
    shared_wake(caller, word, count)
}

#[inline(never)]
fn shared_wake(caller: ObjectId, word: Word, count: u32) -> Result<u64, CallError> {
    let (walk, more) = complete(caller, |round| {
        let key = word.key(round.arena, (&round.memory, Permissions::WRITE))?;
        let mut walk = WakeWalk::new(key, count);
        let more = word::wake_step(round.arena, &mut walk);
        Ok((walk, more))
    })?;
    let woken = if more {
        word::finish_wake(walk)?
    } else {
        walk.woken
    };
    Ok(woken.into())
}
