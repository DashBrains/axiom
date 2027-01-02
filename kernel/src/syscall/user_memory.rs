//! User memory in system calls: the only way a call touches the caller's
//! address space (U6, U7).
//!
//! A mapping can change whenever a call gives up the CPU, and a page can be
//! absent. A call therefore names its buffers once, as [`UserBuffer`]s, and
//! does its work in rounds ([`complete`]). A round runs under the `OBJECTS`
//! lock and never gives up the CPU. It has three steps.
//!
//! 1. **Check** the caller's handles, every buffer ([`UserMemory::check`]),
//!    the objects, and the resources.
//! 2. **Ask** for the pages ([`UserMemory::ready`]). If one is absent, the
//!    round ends without effect, the thread waits, and the next round starts
//!    at step 1. Nothing a round found counts in the next one.
//! 3. **Take effect:** copy and change kernel state. No page can leave
//!    before the round ends, so a copy cannot fail.
//!
//! The kernel copies through its own mapping of physical memory and never
//! uses a user address (P1).

use core::cell::{Cell, OnceCell};
use core::marker::PhantomData;

use abi::{AxiomError, syscall, user};
use mapping_table::Span;
use object_arena::ObjectId;

use crate::arch::paging::UserAccess;
use crate::memory;
use crate::objects::address_space::{Control, SpaceState};
use crate::objects::wait::{self, CallError, Event, NEVER, Pause, Wait};
use crate::objects::{Object, ObjectArena, ProcessHandles, ProcessLocal, arena_error};
use crate::process;
use crate::scheduler::{self, Block, CallerIdentity, clock};
use crate::synchronization::{Lock, LockGuard};

/// The longest buffer [`UserBuffer::new`] accepts, as a kernel buffer size.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the bound is 1024 bytes, which fits any usize"
)]
pub(super) const MAX_COPY: usize = syscall::MAX_WRITE_LEN as usize;

/// What a call may do with the memory a [`UserBuffer`] names.
pub(super) trait Direction {
    /// Whether a page with `access` may be used in this direction.
    fn permits(access: UserAccess) -> bool;
}

/// A buffer the kernel reads: its pages need only be mapped.
pub(super) enum Read {}

/// A buffer the kernel writes: its pages must also be writable.
pub(super) enum Write {}

impl Direction for Read {
    fn permits(_: UserAccess) -> bool {
        true
    }
}

impl Direction for Write {
    fn permits(access: UserAccess) -> bool {
        access.writable
    }
}

/// A range of user memory, as the caller's registers name it. Only its length
/// is checked. Each round checks the memory itself.
pub(super) struct UserBuffer<D: Direction> {
    pointer: u64,
    length: u64,
    direction: PhantomData<D>,
    ignored: bool,
}

impl<D: Direction> UserBuffer<D> {
    /// Names `[pointer, pointer + length)`, at most
    /// [`syscall::MAX_WRITE_LEN`] bytes.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `length` is over the bound.
    pub(super) fn new(pointer: u64, length: u64) -> Result<Self, AxiomError> {
        Self::with_limit(pointer, length, syscall::MAX_WRITE_LEN)
    }

    /// Like [`new`](Self::new), but an empty buffer names no memory, so its
    /// pointer is ignored.
    ///
    /// # Errors
    ///
    /// As for [`new`](Self::new).
    pub(super) fn new_unless_empty(pointer: u64, length: u64) -> Result<Self, AxiomError> {
        if length == 0 {
            return Ok(Self::empty());
        }

        Self::new(pointer, length)
    }

    /// Like [`new`](Self::new), with `limit` as the length bound.
    ///
    /// # Errors
    ///
    /// As for [`new`](Self::new).
    pub(super) fn with_limit(pointer: u64, length: u64, limit: u64) -> Result<Self, AxiomError> {
        if length > limit {
            return Err(AxiomError::InvalidArgument);
        }

        Ok(Self {
            pointer,
            length,
            direction: PhantomData,
            ignored: false,
        })
    }

    /// The buffer that names no memory.
    pub(super) const fn empty() -> Self {
        Self {
            pointer: 0,
            length: 0,
            direction: PhantomData,
            ignored: true,
        }
    }

    /// Whether the caller offered overlapping virtual output ranges.
    pub(super) fn overlaps<T: Direction>(&self, other: &UserBuffer<T>) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.pointer < other.pointer.saturating_add(other.length)
            && other.pointer < self.pointer.saturating_add(self.length)
    }

    pub(super) const fn len(&self) -> usize {
        memory::to_usize(self.length)
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.length == 0
    }
}

/// Why a round ended without its effect.
pub(super) enum Stop {
    /// The call fails.
    Failed(AxiomError),
    /// A page is absent. The caller waits until it arrives or is refused.
    AbsentPage(ObjectId),
    /// A range is in an unfinished change. The caller waits for its end.
    ChangingRange(ObjectId),
    /// The call waits for an event. The round has registered for it with
    /// [`Wait::register`], unless it is input or a time. If it has checked a
    /// buffer, it has asked for [`UserMemory::settled`] before.
    Event(Block),
}

impl From<AxiomError> for Stop {
    fn from(error: AxiomError) -> Self {
        Self::Failed(error)
    }
}

/// What a round works on. All of it is as it is now, and stays so until the
/// round ends.
pub(super) struct Round<'a> {
    pub(super) arena: &'a mut ObjectArena,
    /// The caller's own handle table.
    pub(super) handles: &'a mut ProcessHandles,
    pub(super) local: &'a mut ProcessLocal,
    /// Where the round registers before it returns [`Stop::Event`].
    pub(super) wait: &'a mut Wait,
    pub(super) memory: UserMemory<'a>,
    pub(super) identity: &'a CallerIdentity,
}

/// One address space during a round.
pub(super) struct UserMemory<'a> {
    space: ObjectId,
    anchor: Option<&'a Lock<SpaceState>>,
    control: OnceCell<Control>,
    /// The tick count at which the call stops waiting for a page.
    deadline: u64,
    /// How the call's last wait for a page ended, if that ends the call.
    outcome: Option<AxiomError>,
    /// A checked buffer has an absent page.
    page_absent: Cell<bool>,
    /// A checked buffer has a page in an unfinished change.
    range_changing: Cell<bool>,
}

#[derive(Clone, Copy)]
enum Presence {
    Required,
    Deferred,
}

impl<'a> UserMemory<'a> {
    pub(super) const fn has_running_space(&self) -> bool {
        self.anchor.is_some()
    }

    pub(super) fn local(space: ObjectId, anchor: &'a Lock<SpaceState>) -> Self {
        Self::new(space, Some(anchor), (NEVER, None))
    }

    pub(super) fn new(
        space: ObjectId,
        anchor: Option<&'a Lock<SpaceState>>,
        (deadline, outcome): (u64, Option<AxiomError>),
    ) -> Self {
        Self {
            space,
            anchor,
            control: OnceCell::new(),
            deadline,
            outcome,
            page_absent: Cell::new(false),
            range_changing: Cell::new(false),
        }
    }

    /// Checks buffers in another process in the same round and under the same lock.
    pub(super) fn for_process(
        &self,
        arena: &ObjectArena,
        process: ObjectId,
    ) -> Result<Self, AxiomError> {
        let space = process::address_space_id(arena, process)?;
        let remote = Self::new(space, None, (self.deadline, self.outcome));
        remote.state_in(arena)?.check_live()?;
        Ok(remote)
    }

    /// Checks that `buffer` lies in the user window and that each of its
    /// pages is mapped with the access its direction needs. An absent page
    /// is no error here: [`ready`](Self::ready) reports it, after every other
    /// check of the round. A page in an unfinished change is checked once the
    /// change settles. An empty buffer names no page, so only its range is checked.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if the range leaves the user window or overflows, or
    /// if a page is unmapped, shows registers of a device (D12), or (for [`Write`])
    /// is read-only.
    pub(super) fn check<D: Direction>(
        &self,
        arena: &ObjectArena,
        buffer: &UserBuffer<D>,
    ) -> Result<CheckedBuffer<'_, D>, AxiomError> {
        if !buffer.ignored {
            let state = self.state_in(arena)?;
            self.check_pages(&state, (buffer, Presence::Required))?;
        }

        Ok(self.checked(buffer))
    }

    fn checked<D: Direction>(&self, buffer: &UserBuffer<D>) -> CheckedBuffer<'_, D> {
        CheckedBuffer {
            memory: self,
            pointer: buffer.pointer,
            length: buffer.len(),
            direction: PhantomData,
        }
    }

    pub(super) fn lock_space(&self, arena: &ObjectArena) -> Result<LockedSpace<'_>, AxiomError> {
        Ok(LockedSpace {
            memory: self,
            state: self.state_in(arena)?,
        })
    }

    pub(super) fn lock_local(&self) -> LockedSpace<'_> {
        let anchor = self
            .anchor
            .unwrap_or_else(|| panic!("local copy requires a claim"));
        LockedSpace {
            memory: self,
            state: anchor.lock(),
        }
    }

    fn check_pages<D: Direction>(
        &self,
        space: &SpaceState,
        (buffer, presence): (&UserBuffer<D>, Presence),
    ) -> Result<(), AxiomError> {
        space.check_live()?;
        let end = space.byte_range_end(buffer.pointer, buffer.length)?;
        let mappings = space.mappings();
        let walk = space.user_walk();

        let mut virt = buffer.pointer & !(user::PAGE_SIZE - 1);
        while virt < end && !buffer.is_empty() {
            let page = Span::new(virt, user::PAGE_SIZE);
            if page.is_some_and(|page| mappings.is_changing(page)) {
                self.range_changing.set(true);
                virt += user::PAGE_SIZE;
                continue;
            }

            let leaf = walk
                .leaf(virt)
                .filter(|leaf| D::permits(leaf.access) && !leaf.has_registers)
                .ok_or(AxiomError::InvalidArgument)?;
            if !leaf.is_present && matches!(presence, Presence::Required) {
                self.page_absent.set(true);
            }
            virt += user::PAGE_SIZE;
        }

        Ok(())
    }

    /// Permission to copy, if every page of the buffers checked so far is
    /// present. A round asks for it after all its checks and before its effect.
    ///
    /// Once mapping changes have settled, an unsuccessful page wait returns
    /// `PageUnavailable` or `TimedOut`, even if the page is present by now.
    /// Otherwise a missing page makes the thread wait. It registers in the same
    /// hold as the check, so no event is lost (S6). If the deadline has passed,
    /// the call fails with `TimedOut` instead and never sleeps. A call that did
    /// not wait and whose pages are present takes effect at any time.
    pub(super) fn ready(&self) -> Result<PagesPresent<'_>, Stop> {
        if self.must_wait() {
            return Err(self.wait());
        }

        Ok(PagesPresent { _round: self })
    }

    /// [`ready`](Self::ready) for a call that decides itself what a passed
    /// deadline means. It does not fail with `TimedOut` while every page is
    /// present, even if the last wait ended that way.
    pub(super) fn ready_past_deadline(&self) -> Result<PagesPresent<'_>, Stop> {
        self.settled()?;
        match self.outcome {
            None | Some(AxiomError::TimedOut) => self.pages_present().ok_or_else(|| self.wait()),
            Some(outcome) => Err(outcome.into()),
        }
    }

    /// Ends the round if a buffer checked so far lies in an unfinished change. A
    /// call asks for this before it waits for its event, because the access of
    /// that buffer is known only after the change. An earlier page refusal
    /// stays pending until then.
    pub(super) fn settled(&self) -> Result<(), Stop> {
        if self.range_changing.get() {
            return Err(self.wait_for_change(self.space));
        }

        Ok(())
    }

    /// Whether the buffers checked so far are complete, however the last wait
    /// ended.
    pub(super) fn pages_present(&self) -> Option<PagesPresent<'_>> {
        let is_complete = !self.page_absent.get() && !self.range_changing.get();
        is_complete.then_some(PagesPresent { _round: self })
    }

    /// Ends the round, because the call waited in vain, because a page is
    /// absent, or because a range is in an unfinished change.
    pub(super) fn wait(&self) -> Stop {
        if self.range_changing.get() {
            return self.wait_for_change(self.space);
        }

        if let Some(outcome) = self.outcome {
            return outcome.into();
        }
        if clock::ticks() >= self.deadline {
            return AxiomError::TimedOut.into();
        }

        Stop::AbsentPage(self.space)
    }

    /// Ends the round to settle a mapping change in `space` before asking
    /// for an absent page or reporting a page refusal.
    pub(super) fn wait_for_change(&self, space: ObjectId) -> Stop {
        if clock::ticks() >= self.deadline {
            AxiomError::TimedOut.into()
        } else {
            Stop::ChangingRange(space)
        }
    }

    /// Whether [`ready`](Self::ready) would end this round.
    pub(super) const fn must_wait(&self) -> bool {
        self.outcome.is_some() || self.page_absent.get() || self.range_changing.get()
    }

    /// The address space of the caller.
    pub(super) const fn space(&self) -> ObjectId {
        self.space
    }

    pub(super) fn state_in(
        &self,
        arena: &ObjectArena,
    ) -> Result<LockGuard<'_, SpaceState>, AxiomError> {
        if let Some(anchor) = self.anchor {
            return Ok(anchor.lock());
        }
        if let Some(control) = self.control.get() {
            return Ok(control.lock());
        }
        let control = control(arena, self.space)?;
        Ok(self.control.get_or_init(|| control).lock())
    }

    fn state(&self) -> LockGuard<'_, SpaceState> {
        if let Some(anchor) = self.anchor {
            return anchor.lock();
        }
        let control = self
            .control
            .get()
            .unwrap_or_else(|| panic!("a checked buffer lost its space"));
        control.lock()
    }

    pub(super) fn load_word(
        &self,
        arena: &ObjectArena,
        buffer: &UserBuffer<Read>,
    ) -> Result<u32, Stop> {
        let space = self.state_in(arena)?;
        self.load_locked_word(&space, buffer)
    }

    #[inline(always)]
    pub(super) fn load_locked_word(
        &self,
        space: &SpaceState,
        buffer: &UserBuffer<Read>,
    ) -> Result<u32, Stop> {
        self.check_pages(space, (buffer, Presence::Required))?;
        self.ready_past_deadline()?;
        Ok(space
            .user_walk()
            .load_user_word(buffer.pointer)
            .unwrap_or_else(|| page_left()))
    }
}

fn control(arena: &ObjectArena, id: ObjectId) -> Result<Control, AxiomError> {
    let Object::AddressSpace(space) = arena.get(id).map_err(arena_error)? else {
        return Err(AxiomError::WrongKind);
    };
    Ok(space.control())
}

/// Proof that the pages of the round's buffers are present. It cannot leave
/// its round.
pub(super) struct PagesPresent<'a> {
    _round: &'a UserMemory<'a>,
}

/// Owns the Space ticket from buffer checks through the last copy.
pub(super) struct LockedSpace<'a> {
    memory: &'a UserMemory<'a>,
    state: LockGuard<'a, SpaceState>,
}

impl<'a> LockedSpace<'a> {
    pub(super) fn check_live(&self) -> Result<(), AxiomError> {
        self.state.check_live()
    }

    pub(super) fn check<D: Direction>(
        &self,
        buffer: &UserBuffer<D>,
    ) -> Result<CheckedBuffer<'a, D>, AxiomError> {
        if !buffer.ignored {
            self.memory
                .check_pages(&self.state, (buffer, Presence::Required))?;
        }
        Ok(self.memory.checked(buffer))
    }

    /// Validates a future output. A missing page can wait until delivery.
    pub(super) fn validate_deferred(&self, buffer: &UserBuffer<Write>) -> Result<(), AxiomError> {
        if !buffer.ignored {
            self.memory
                .check_pages(&self.state, (buffer, Presence::Deferred))?;
        }
        Ok(())
    }

    /// Reads the prefix even when later pages are missing. Restore their
    /// outcome for the checks that follow route selection.
    pub(super) fn read_prefix(&self, buffer: &UserBuffer<Read>) -> Result<[u8; 2], Stop> {
        let prefix = UserBuffer::<Read>::new(buffer.pointer, 2)?;
        let memory = self.memory;
        let absent = memory.page_absent.replace(false);
        let changing = memory.range_changing.replace(false);
        let checked = self.check(&prefix)?;
        let present = memory.pages_present().ok_or_else(|| memory.wait());
        memory.page_absent.set(absent);
        memory.range_changing.set(changing);

        let mut bytes = [0; 2];
        checked.read_part_in(&self.copy_space(&present?), (0, &mut bytes));
        Ok(bytes)
    }

    pub(super) fn copy_space(&self, present: &PagesPresent<'_>) -> CopySpace<'_> {
        debug_assert!(
            core::ptr::eq(self.memory, present._round),
            "copy proof belongs to another round"
        );
        CopySpace {
            memory: self.memory,
            state: &self.state,
        }
    }
}

pub(super) struct CopySpace<'a> {
    memory: &'a UserMemory<'a>,
    state: &'a SpaceState,
}

impl CopySpace<'_> {
    fn for_memory(&self, memory: &UserMemory<'_>) -> &SpaceState {
        assert!(
            core::ptr::eq(self.memory, memory),
            "copy uses the wrong round's space"
        );
        self.state
    }
}

/// A buffer that passed the checks of this round.
pub(super) struct CheckedBuffer<'a, D: Direction> {
    memory: &'a UserMemory<'a>,
    pointer: u64,
    length: usize,
    direction: PhantomData<D>,
}

impl<D: Direction> CheckedBuffer<'_, D> {
    pub(super) const fn len(&self) -> usize {
        self.length
    }

    fn in_space<R>(&self, scope: Option<&CopySpace<'_>>, work: impl FnOnce(&SpaceState) -> R) -> R {
        match scope {
            Some(scope) => work(scope.for_memory(self.memory)),
            None => work(&self.memory.state()),
        }
    }
}

impl CheckedBuffer<'_, Read> {
    /// Reads one part of the checked buffer.
    pub(super) fn read_part(&self, _present: &PagesPresent<'_>, part: (usize, &mut [u8])) {
        self.read_part_with(None, part);
    }

    pub(super) fn read_part_in(&self, space: &CopySpace<'_>, part: (usize, &mut [u8])) {
        self.read_part_with(Some(space), part);
    }

    fn read_part_with(&self, space: Option<&CopySpace<'_>>, (offset, output): (usize, &mut [u8])) {
        assert!(
            offset <= self.length && output.len() <= self.length - offset,
            "validated syscall input part is out of range"
        );
        if !output.is_empty()
            && self
                .in_space(space, |space| {
                    memory::read_user_walk(&space.user_walk(), self.pointer + offset as u64, output)
                })
                .is_none()
        {
            page_left();
        }
    }

    /// Fills the front of `destination` with the whole buffer and returns the
    /// filled part.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `destination` is shorter than the buffer.
    pub(super) fn read_to<'a>(
        &self,
        _present: &PagesPresent<'_>,
        destination: &'a mut [u8],
    ) -> Result<&'a [u8], AxiomError> {
        let filled = destination
            .get_mut(..self.length)
            .ok_or(AxiomError::InvalidArgument)?;

        if !filled.is_empty()
            && memory::read_user_walk(&self.memory.state().user_walk(), self.pointer, filled)
                .is_none()
        {
            page_left();
        }
        Ok(filled)
    }
}

impl CheckedBuffer<'_, Write> {
    /// Writes an output whose size was checked before the call committed.
    pub(super) fn write_validated(&self, present: &PagesPresent<'_>, source: &[u8]) {
        if self.write_from(present, source).is_err() {
            panic!("validated syscall output no longer fits");
        }
    }

    /// Writes one part of the checked buffer.
    pub(super) fn write_part(&self, _present: &PagesPresent<'_>, part: (usize, &[u8])) {
        self.write_part_with(None, part);
    }

    pub(super) fn write_part_in(&self, space: &CopySpace<'_>, part: (usize, &[u8])) {
        self.write_part_with(Some(space), part);
    }

    fn write_part_with(&self, space: Option<&CopySpace<'_>>, (offset, source): (usize, &[u8])) {
        assert!(
            offset <= self.length && source.len() <= self.length - offset,
            "validated syscall output part is out of range"
        );
        if !source.is_empty()
            && self
                .in_space(space, |space| {
                    memory::write_user_walk(
                        &space.user_walk(),
                        self.pointer + offset as u64,
                        source,
                    )
                })
                .is_none()
        {
            page_left();
        }
    }

    /// Copies `source` to the start of the buffer.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` if `source` is longer than the buffer.
    pub(super) fn write_from(
        &self,
        _present: &PagesPresent<'_>,
        source: &[u8],
    ) -> Result<(), AxiomError> {
        if source.len() > self.length {
            return Err(AxiomError::InvalidArgument);
        }

        if !source.is_empty()
            && memory::write_user_walk(&self.memory.state().user_walk(), self.pointer, source)
                .is_none()
        {
            page_left();
        }
        Ok(())
    }
}

/// A page that a round found present is gone. The call may have taken effect
/// in part, so there is no error to return.
fn page_left() -> ! {
    panic!("a checked user page left before its round ended (U7)");
}

/// Runs `round` until it takes effect or the call fails, in the common form of
/// a wait ([`wait::until`]).
///
/// # Errors
///
/// The error of the round, `PageUnavailable` if an absent page cannot be
/// supplied, and [`CallError::Ended`] if the thread has to stop.
pub(super) fn complete<R>(
    caller: ObjectId,
    round: impl FnMut(&mut Round<'_>) -> Result<R, Stop>,
) -> Result<R, CallError> {
    complete_before(caller, NEVER, round)
}

/// [`complete`], for a call that waits for a page only until the tick count
/// `deadline`.
///
/// # Errors
///
/// As for [`complete`], and `TimedOut` if a wait for a page passes `deadline`.
pub(super) fn complete_before<R>(
    caller: ObjectId,
    deadline: u64,
    mut round: impl FnMut(&mut Round<'_>) -> Result<R, Stop>,
) -> Result<R, CallError> {
    wait::until(|arena, wait| run(arena, wait, (caller, deadline, &mut round)))
}

/// Applies the effect after the caller's process guard leaves, in the same OBJECTS hold.
pub(super) fn complete_then<T, R>(
    caller: ObjectId,
    mut round: impl FnMut(&mut Round<'_>) -> Result<T, Stop>,
    mut effect: impl FnMut(&mut ObjectArena, T) -> R,
) -> Result<R, CallError> {
    wait::until(|arena, wait| {
        let resolved = run(arena, wait, (caller, NEVER, &mut round))?;
        Ok(effect(arena, resolved))
    })
}

/// Runs one round. `None` means that the round had no effect and that the
/// wait it asked for is over.
///
/// # Errors
///
/// As for [`complete`].
/// Runs `after` outside the hold before any park. A read uses it to give up
/// the open-file turn and its reference before waiting for a page.
pub(super) fn attempt<R>(
    caller: ObjectId,
    mut round: impl FnMut(&mut Round<'_>) -> Result<R, Stop>,
    after: impl FnOnce(),
) -> Result<Option<R>, CallError> {
    wait::once(
        |arena, wait| run(arena, wait, (caller, NEVER, &mut round)),
        after,
    )
}

#[cfg(any(
    feature = "test-futex",
    feature = "test-msg-call",
    feature = "test-stop"
))]
#[cold]
#[inline(never)]
fn synthetic_controls(
    arena: &ObjectArena,
    caller: ObjectId,
) -> Result<(CallerIdentity, crate::objects::HandleControl), AxiomError> {
    let identity = process::caller_identity(
        arena,
        (
            caller,
            crate::objects::MemberIndex::FIRST,
            ObjectId::from_raw(0),
        ),
    )?;
    let control = alloc::sync::Arc::clone(&process::process_ref(arena, caller)?.control);
    Ok((identity, control))
}

/// One round of the call of `caller`, on its own handle table and address
/// space.
fn run<R>(
    arena: &mut ObjectArena,
    wait: &mut Wait,
    (caller, deadline, round): (
        ObjectId,
        u64,
        &mut impl FnMut(&mut Round<'_>) -> Result<R, Stop>,
    ),
) -> Result<R, Pause> {
    let outcome = wait.page_outcome();
    let stop = {
        let claim = scheduler::RunningClaim::current();
        #[cfg(any(
            feature = "test-futex",
            feature = "test-msg-call",
            feature = "test-stop"
        ))]
        let fallback;
        let (identity, process, space) = if let Some(running) = claim.matching(caller) {
            (running.identity, running.process, Some(running.space))
        } else {
            #[cfg(any(
                feature = "test-futex",
                feature = "test-msg-call",
                feature = "test-stop"
            ))]
            {
                fallback = synthetic_controls(arena, caller)?;
                (&fallback.0, &*fallback.1, None)
            }
            #[cfg(not(any(
                feature = "test-futex",
                feature = "test-msg-call",
                feature = "test-stop"
            )))]
            return Err(AxiomError::Busy.into());
        };
        #[cfg(feature = "test-user-copy")]
        let _hidden = crate::tests::user_copy::HiddenUserHalf::new(identity.root.root());

        let state = &mut *process.lock();
        state.admit()?;
        round(&mut Round {
            arena,
            handles: &mut state.handles,
            local: &mut state.local,
            wait,
            memory: UserMemory::new(identity.space, space, (deadline, outcome)),
            identity,
        })
    };
    match stop {
        Ok(result) => Ok(result),
        Err(Stop::Failed(error)) => Err(error.into()),
        Err(Stop::AbsentPage(space)) => {
            wait.begin_page_wait(space, deadline);
            wait.register(arena, (space, Event::Page));
            Err(Pause::Park(Block::page(deadline)))
        }
        Err(Stop::ChangingRange(space)) => {
            wait.defer_page_refusal();
            wait.register(arena, (space, Event::Page));
            Err(Pause::Park(Block::page(deadline)))
        }
        Err(Stop::Event(block)) => match outcome {
            Some(error) => Err(error.into()),
            None => Err(Pause::Park(block)),
        },
    }
}

/// A record or an array that a call copies whole and checks before it goes on.
pub(super) struct Record<'a> {
    pub(super) source: UserBuffer<Read>,
    /// At least as long as the source.
    pub(super) destination: &'a mut [u8],
    /// When the call stops waiting for a page, or [`NEVER`].
    pub(super) deadline: u64,
}

/// Copies `record` to the front of its destination. Every round first runs
/// `check`, which looks up the handles among the call's arguments again, so a
/// call never waits for a record that it can no longer use.
///
/// # Errors
///
/// As for `check`, [`complete_before`], and [`UserMemory::check`].
pub(super) fn copy_in(
    caller: ObjectId,
    record: Record<'_>,
    check: impl Fn(&ProcessHandles) -> Result<(), AxiomError>,
) -> Result<(), CallError> {
    let Record {
        source,
        destination,
        deadline,
    } = record;
    if source.is_empty() {
        return Ok(());
    }

    complete_before(caller, deadline, |round| {
        check(round.handles)?;
        let source = round.memory.check(round.arena, &source)?;
        let present = round.memory.ready()?;
        source.read_to(&present, destination)?;
        Ok(())
    })
}
