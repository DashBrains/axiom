//! Wait rounds for kernel objects (S6). File turns use their own ticket queue.
//!
//! A wait is a loop of rounds. Each round runs in one hold of `OBJECTS`.
//!
//! 1. The round removes what the thread registered before, and checks the
//!    mark, the call's handles, whether the call can finish, and its deadline,
//!    in this order.
//! 2. If the call has to wait, the same hold registers the thread at each
//!    object that can end the wait. Nothing can change between the check and
//!    the registration.
//! 3. The thread parks without a lock, unless something woke it already, it
//!    is marked, or its [`Block`] has a condition that holds.
//!
//! Every way out of the loop removes the registrations before the hold ends.
//! A registration names the object and not a handle, because the handle can be
//! closed during the wait.
//!
//! A wait for a page can end without the page: it was refused, or the deadline
//! has passed. The next round gets this outcome ([`Wait::outcome`]) and settles
//! it after its checks, before it takes effect or waits again. So a handle or a
//! buffer that is no longer good is reported first (ADR 0045).
//!
//! A wake says only that something changed. For a mark, the loop returns
//! [`CallError::Ended`], and each caller passes that up after it has given
//! back what it holds.
//!
//! A wait for a word ([`word`]) is the one exception: its wake chooses the
//! thread and says so in the record of the thread. The next round gets that
//! ([`Wait::word_end`]). If the thread is marked instead, the same hold passes
//! the wake on.

use abi::AxiomError;
use abi::channel::MAX_WAIT;
use object_arena::ObjectId;

use super::word::{self, Key, WordEnd, WordWait};
use super::{Object, ObjectArena, with_objects};
use crate::ipc::Interest;
use crate::scheduler::{self, Block, ThreadPlace, ThreadSet, WaitList, clock};

/// No deadline for a wait.
pub(crate) const NEVER: u64 = u64::MAX;

/// Why a call returns no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallError {
    /// The program gets this error.
    Failed(AxiomError),
    /// The thread is marked. It stops before it returns to its program, so no
    /// program sees this.
    Ended,
}

impl From<AxiomError> for CallError {
    fn from(error: AxiomError) -> Self {
        Self::Failed(error)
    }
}

/// Why a round did not finish the call.
#[derive(Debug)]
pub(crate) enum Pause {
    Failed(AxiomError),
    /// The thread has registered where it has to, and parks.
    Park(Block),
}

impl From<AxiomError> for Pause {
    fn from(error: AxiomError) -> Self {
        Self::Failed(error)
    }
}

/// What a thread waits for at one object.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Event {
    /// A change of a channel endpoint.
    Channel(Interest),
    /// A page or a mapping of an address space changed.
    Page,
    /// A process has settled, or is gone.
    Process,
    /// A thread stopped.
    Thread,
    /// The receiver has a report to take.
    FaultReadable,
    /// The closed port has passed its stopped threads on.
    FaultClosed,
    /// The stopped thread was answered. A copy rechecks its ticket.
    FaultResume,
    /// The reset of a device ended.
    Device,
    /// The use of a device ended. A message wakes nobody. It raises the count that
    /// [`Block::Interrupt`] looks at.
    Interrupt,
    /// An entry of a wait set became ready.
    Set,
    /// A wake for a word, or the end of its mapping. The address space of the
    /// thread has it, and also the memory object if others can wake the thread.
    Word,
}

/// The wait of the running thread: where it is registered.
pub(crate) struct Wait {
    place: ThreadPlace,
    registered: u8,
    registrations: [Option<(ObjectId, Event)>; MAX_WAIT],
    /// How the thread parked last.
    parked: Option<Block>,
    /// How the last wait for a page ended, if that ends the call.
    outcome: Option<AxiomError>,
    /// An earlier page refusal kept until a mapping change settles.
    deferred_refusal: bool,
    /// How the last wait for a word ended, if something ended it.
    word_end: Option<WordEnd>,
}

impl Wait {
    fn new() -> Self {
        Self {
            place: scheduler::current_place(),
            registered: 0,
            registrations: [None; MAX_WAIT],
            parked: None,
            outcome: None,
            deferred_refusal: false,
            word_end: None,
        }
    }

    /// The error with which the last wait for a page ended, if it did. The round
    /// returns it after its checks, and has no effect.
    pub(crate) const fn outcome(&self) -> Option<AxiomError> {
        self.outcome
    }

    /// Includes a refusal that an unfinished change delayed in an earlier round.
    pub(crate) const fn page_outcome(&self) -> Option<AxiomError> {
        if self.deferred_refusal {
            Some(AxiomError::PageUnavailable)
        } else {
            self.outcome
        }
    }

    pub(crate) fn begin_page_wait(&mut self, space: ObjectId, deadline: u64) {
        self.deferred_refusal = false;
        scheduler::expect_page(space, deadline);
    }

    pub(crate) fn defer_page_refusal(&mut self) {
        self.deferred_refusal = matches!(self.page_outcome(), Some(AxiomError::PageUnavailable));
    }

    /// How the last wait for a word ended. `None` if the call has not waited for
    /// one, or if its deadline ended the wait.
    pub(crate) const fn word_end(&self) -> Option<WordEnd> {
        self.word_end
    }

    /// Registers the thread for a wake under `key`, for the word at `address` in
    /// the address space `space`.
    pub(crate) fn register_word(
        &mut self,
        arena: &mut ObjectArena,
        (key, space, address): (Key, ObjectId, u64),
    ) {
        let space_link = self
            .register_link(arena, (space, Event::Word))
            .unwrap_or_else(|| panic!("word wait space is gone"));
        let object_link = match key {
            Key::Private { .. } => None,
            Key::Object { object, .. } => self.register_link(arena, (object, Event::Word)),
        };
        word::store(
            arena,
            WordWait {
                key,
                space,
                address,
                space_link,
                object_link,
                end: None,
            },
        );
    }

    /// Registers the thread at `object`, which the round found live.
    pub(crate) fn register(&mut self, arena: &mut ObjectArena, target: (ObjectId, Event)) {
        let _ = self.register_link(arena, target);
    }

    fn register_link(
        &mut self,
        arena: &mut ObjectArena,
        (object, event): (ObjectId, Event),
    ) -> Option<u8> {
        if !matches!(event, Event::Channel(_))
            && self.registered != 0
            && self.registrations.iter().flatten().any(|&(id, kind)| {
                id == object && core::mem::discriminant(&kind) == core::mem::discriminant(&event)
            })
        {
            return None;
        }
        let Some((link, free)) = self
            .registrations
            .iter_mut()
            .enumerate()
            .find(|(_, entry)| entry.is_none())
        else {
            panic!("a wait names more objects than a call can");
        };

        let registered = if matches!(event, Event::Channel(_)) {
            with_waiters(arena, (object, event), |waiters| {
                waiters.insert(self.place.index());
            })
            .is_some()
        } else {
            register_wait_list(arena, (object, event), (self.place, link))
        };
        if registered {
            *free = Some((object, event));
            self.registered += 1;
            return Some(u8::try_from(link).unwrap_or_else(|_| panic!("link index fits u8")));
        }
        None
    }

    /// Removes the registrations under each owner's lock. Returns the record of
    /// a wait for a word.
    fn withdraw(&mut self, arena: &mut ObjectArena) -> Option<WordWait> {
        if self.registered == 0 {
            return None;
        }
        let mut has_word = false;
        let mut remaining = self.registered;
        self.registered = 0;
        for (link, entry) in self.registrations.iter_mut().enumerate() {
            let Some((object, event)) = entry.take() else {
                continue;
            };
            has_word |= matches!(event, Event::Word);
            if matches!(event, Event::Channel(_)) {
                with_waiters(arena, (object, event), |waiters| {
                    waiters.remove(self.place.index());
                });
            } else {
                remove_wait_list(arena, (object, event), (self.place, link));
            }
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }

        has_word.then(|| word::take(arena)).flatten()
    }

    /// One hold: the checks that every wait shares, and then `round`.
    fn hold<R>(
        &mut self,
        round: impl FnOnce(&mut ObjectArena, &mut Self) -> Result<R, Pause>,
    ) -> Result<Result<R, Pause>, CallError> {
        with_objects(|arena, _| {
            self.resume(arena)?;

            scheduler::clear_wake();
            let outcome = round(arena, self);
            if !matches!(outcome, Err(Pause::Park(_))) {
                self.withdraw(arena);
            }
            Ok(outcome)
        })
    }

    /// Ends the last park: removes the registrations, looks for the mark, and
    /// notes how a wait for a page or a word ended.
    fn resume(&mut self, arena: &mut ObjectArena) -> Result<(), CallError> {
        let word = self.withdraw(arena);
        if scheduler::is_marked() {
            if let Some(word) = word
                && word.end == Some(WordEnd::Chosen)
            {
                word::wake(arena, (word.key, 1), None);
            }
            return Err(CallError::Ended);
        }

        self.word_end = word.and_then(|word| word.end);
        self.outcome = match self.parked.take() {
            Some(Block::Page) => after_page_wait(NEVER),
            Some(Block::PageUntil(deadline)) => after_page_wait(deadline),
            Some(
                Block::Input
                | Block::Until(_)
                | Block::Message { .. }
                | Block::Process { .. }
                | Block::Thread { .. }
                | Block::FaultPort { .. }
                | Block::Device { .. }
                | Block::Interrupt { .. }
                | Block::Set { .. }
                | Block::Word { .. }
                | Block::Turn
                | Block::CleanupTurn { .. },
            )
            | None => None,
        };
        Ok(())
    }

    fn park(&mut self, block: Block) {
        scheduler::park(block);
        self.parked = Some(block);
    }
}

#[cfg(debug_assertions)]
impl Drop for Wait {
    fn drop(&mut self) {
        debug_assert!(
            self.registrations.iter().all(Option::is_none),
            "Wait dropped with active registrations"
        );
    }
}

#[inline(never)]
fn register_wait_list(
    arena: &mut ObjectArena,
    target: (ObjectId, Event),
    (place, link): (ThreadPlace, usize),
) -> bool {
    let thread = scheduler::current_thread();
    with_wait_list(arena, target, |list| list.push_back((place, link, thread))).is_some()
}

#[inline(never)]
fn remove_wait_list(
    arena: &mut ObjectArena,
    target: (ObjectId, Event),
    (place, link): (ThreadPlace, usize),
) {
    with_wait_list(arena, target, |list| list.remove(place, link));
}

/// The waiter list of `object` for `event`. `None` if the object is gone.
fn with_wait_list<R>(
    arena: &mut ObjectArena,
    (object, event): (ObjectId, Event),
    use_list: impl FnOnce(&mut WaitList) -> R,
) -> Option<R> {
    let list = match (arena.get_mut(object).ok()?, event) {
        (Object::AddressSpace(space), Event::Page) => {
            return Some(use_list(space.lock().waiters()));
        }
        (Object::AddressSpace(space), Event::Word) => {
            return Some(use_list(space.lock().word_waiters_mut()));
        }
        (Object::Memory(memory), Event::Word) => &mut memory.word_waiters,
        (Object::Process(process), Event::Process) => {
            let [process] = process.as_mut();
            &mut process.waiters
        }
        (Object::Thread(thread), Event::Thread) => {
            let [thread] = thread.as_mut();
            &mut thread.waiters
        }
        (Object::Thread(thread), Event::FaultResume) => {
            let [thread] = thread.as_mut();
            &mut thread.fault_waiters
        }
        (Object::FaultPort(port), Event::FaultReadable) => &mut port.readable,
        (Object::FaultPort(port), Event::FaultClosed) => &mut port.closed,
        (Object::Device(device), Event::Device) => &mut device.waiters,
        (Object::Interrupt(interrupt), Event::Interrupt) => &mut interrupt.waiters,
        (Object::WaitSet(set), Event::Set) => {
            let [set] = set.as_mut();
            &mut set.waiters
        }
        _ => return None,
    };
    Some(use_list(list))
}

/// The `ThreadSet` of channel waiters at `object`. `None` if the object is gone.
fn with_waiters<R>(
    arena: &mut ObjectArena,
    (object, event): (ObjectId, Event),
    use_waiters: impl FnOnce(&mut ThreadSet) -> R,
) -> Option<R> {
    let (Object::Channel(endpoint), Event::Channel(interest)) =
        (arena.get_mut(object).ok()?, event)
    else {
        return None;
    };
    Some(use_waiters(endpoint.waiters(interest)))
}

/// Wakes the threads that wait for `event` at `object`. Each registers again if it
/// has to go on.
pub(super) fn wake(arena: &mut ObjectArena, (object, event): (ObjectId, Event)) {
    if matches!(event, Event::Channel(_)) {
        if let Some(waiters) = with_waiters(arena, (object, event), core::mem::take) {
            scheduler::wake(waiters);
        }
    } else {
        with_wait_list(arena, (object, event), WaitList::wake_all);
    }
}

/// The outcome of a wait for a page. A wake does not say which page arrived,
/// so a wait whose deadline has passed by now has timed out.
fn after_page_wait(deadline: u64) -> Option<AxiomError> {
    if scheduler::is_page_refused() {
        return Some(AxiomError::PageUnavailable);
    }

    (deadline != NEVER && clock::ticks() >= deadline).then_some(AxiomError::TimedOut)
}

/// Waits until the process `id`, which has lost its last handle, is gone, and
/// with it every process that it dropped in turn.
///
/// # Errors
///
/// [`CallError::Ended`] if the thread is marked. The reaper goes on without it.
pub(crate) fn until_gone(id: ObjectId) -> Result<(), CallError> {
    until(|arena, wait| {
        if arena.get(id).is_err() {
            return Ok(());
        }

        wait.register(arena, (id, Event::Process));
        Err(Pause::Park(Block::Process { deadline: NEVER }))
    })
}

/// Runs `round` until it finishes or fails, and parks in between.
///
/// # Errors
///
/// The error of the round, and [`CallError::Ended`] if the thread is marked.
pub(crate) fn until<R>(
    round: impl FnMut(&mut ObjectArena, &mut Wait) -> Result<R, Pause>,
) -> Result<R, CallError> {
    until_after_round(round, || {})
}

fn until_after_round<R>(
    mut round: impl FnMut(&mut ObjectArena, &mut Wait) -> Result<R, Pause>,
    mut after_round: impl FnMut(),
) -> Result<R, CallError> {
    let mut wait = Wait::new();
    loop {
        let outcome = wait.hold(&mut round)?;
        after_round();
        #[cfg(feature = "user-page-hooks")]
        crate::tests::hooks::after_round();

        // The lock is free here, so the thread can park (S2).
        match outcome {
            Ok(result) => return Ok(result),
            Err(Pause::Failed(error)) => return Err(error.into()),
            Err(Pause::Park(block)) => {
                #[cfg(feature = "test-tickets-stop")]
                if matches!(block, Block::FaultPort { .. }) {
                    crate::tests::tickets_stop::after_report();
                } else if matches!(block, Block::Page) {
                    crate::tests::tickets_stop::before_page_park();
                }
                wait.park(block);
            }
        }
    }
}

/// Runs `round` once. `None` means that it had no effect, and that the wait it
/// asked for is over. `after` runs outside the first hold so the caller can
/// release resources before parking. If the wait ended without the page,
/// `round` runs again to settle the outcome after its checks.
///
/// # Errors
///
/// As for [`until`].
pub(crate) fn once<R>(
    mut round: impl FnMut(&mut ObjectArena, &mut Wait) -> Result<R, Pause>,
    after: impl FnOnce(),
) -> Result<Option<R>, CallError> {
    let mut has_parked = false;
    let mut after = Some(after);
    until_after_round(
        |arena, wait| {
            if has_parked && wait.page_outcome().is_none() {
                return Ok(None);
            }

            let outcome = round(arena, wait);
            has_parked = matches!(outcome, Err(Pause::Park(_)));
            outcome.map(Some)
        },
        || {
            if let Some(after) = after.take() {
                after();
            }
        },
    )
}
