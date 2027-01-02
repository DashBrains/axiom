//! Address spaces: the page tables of a process, and which object each of
//! its ranges shows (ADR 0045).
//!
//! A mapping owns one reference to its memory object, so the object outlives
//! its handles. Map, protect, and unmap follow the same steps.
//!
//! 1. **Prepare**, in one hold of `OBJECTS`: check the whole range, take what
//!    the change needs, and mark the range. A refusal has no effect.
//! 2. **Change the page tables**, at most [`CHANGE_GROUP`] entries in a hold.
//!    Protect and unmap confirm the removal pass after releasing the lock.
//!    Protect first takes the lost access away in the whole range, and only then
//!    gives the new one, so no part of the range is writable while another is
//!    executable.
//! 3. **Finish**: give back the objects of an unmapped range, remove the mark,
//!    wake the calls that wait for the range, and end the waits for its words if
//!    the program can not read them any more.
//!
//! The caller may give up the CPU between two holds. Until the mark is gone,
//! every other call that touches the range waits at this address space. The
//! changer finishes its work even if it has to stop, unless the target ended.
//! In that case the reaper gives back the ranges and pages still in the table.
//!
//! The registers of a device leave its driver with the same steps ([`withdraw`]),
//! but the kernel thread runs them, and nothing in them can fail.
//!
//! A program can touch a page of a marked range. [`page_fault`](super::page_fault)
//! decides whether that fault is real.

use abi::memory::Permissions;
use abi::{AxiomError, user};
use alloc::sync::Arc;
use cpu_state::RootOn;
use mapping_table::{
    Afterward, Grown, Growth, Mapping, MappingTable, Placement, Refusal, Region, Span, Usage,
};
use object_arena::ObjectId;

use super::jobs::{Charge, Charged, JobId, Reservation, Staged, finish_charge};
use super::word;
use super::{
    Object, ObjectArena, arena_error, drop_reference, insert_memory, release, release_mapped,
    with_objects,
};
use crate::arch::paging::{Reclaimed, UserAlias, UserPage, UserRange, UserSource, UserWalk};
use crate::console;
use crate::memory::frame::FRAME_BYTES;
use crate::memory::{
    self, MemoryError, Pages, PlanAdvance, PrepareTables, RegisteredRoot, RootGrowth, SpaceRange,
    TablePlan, to_usize,
};
use crate::scheduler::WaitList;
use crate::synchronization::{Lock, LockGuard, LockName};

mod control;
pub(crate) use control::Control;

/// Control backing and the first page table, before the space has any mappings.
pub(crate) const ROOT_BYTES: usize = FRAME_BYTES + control::BYTES;

/// Page-table entries that a change writes in one hold of the lock.
pub(crate) const CHANGE_GROUP: u64 = 512;

/// The bytes of the next group of a change that has `left` to do.
fn next_group(left: u64) -> u64 {
    #[cfg(feature = "device-hooks")]
    if crate::devices::reset::hooks::SMALL_GROUPS.load(core::sync::atomic::Ordering::Relaxed) {
        return left.min(user::PAGE_SIZE);
    }

    left.min(CHANGE_GROUP * user::PAGE_SIZE)
}

/// The addresses a process can use.
pub(crate) const NATIVE_LIMITS: Span =
    match Span::new(user::WINDOW_START, user::WINDOW_END - user::WINDOW_START) {
        Some(window) => window,
        None => panic!("the user window is whole pages"),
    };

pub(crate) struct AddressSpace {
    control: Charged<Control>,
    limits: Span,
}

impl AddressSpace {
    pub(crate) fn lock(&self) -> LockGuard<'_, SpaceState> {
        self.control.value.lock()
    }

    pub(crate) fn anchor(&self) -> &Lock<SpaceState> {
        &self.control.value
    }

    pub(crate) fn control(&self) -> Control {
        Arc::clone(&self.control.value)
    }

    pub(crate) const fn limits(&self) -> Span {
        self.limits
    }

    pub(super) fn resident_root(&self) -> Option<u64> {
        self.lock().resident_root()
    }

    #[cfg(feature = "job-recount")]
    pub(super) const fn backing_bytes(&self) -> usize {
        control::BYTES
    }

    pub(super) fn destroy(self) {
        let (state, charge) = self.into_state();
        with_objects(|arena, _| arena.give_back(charge));
        state.destroy();
    }

    pub(super) fn discard_unshared(self, arena: &mut ObjectArena) {
        let (state, charge) = self.into_state();
        assert!(
            state.resident_root().is_none(),
            "dropping a live root under OBJECTS"
        );
        arena.give_back(charge);
    }

    fn into_state(self) -> (SpaceState, Charge) {
        let Some(state) = Arc::into_inner(self.control.value) else {
            panic!("a released address space still has a local round");
        };
        (state.into_inner(), self.control.charge)
    }
}

/// The root of the page tables, and the ranges in use.
pub(crate) struct SpaceState {
    alias: UserAlias,
    root: Option<Charged<RegisteredRoot>>,
    mappings: MappingTable<ObjectId>,
    ended: bool,
    /// Threads that wait for a page, or for the end of a change.
    waiters: WaitList,
    /// Threads that wait for a word, whoever can wake them. They are apart from
    /// the others, so a change elsewhere does not wake them.
    word_waiters: WaitList,
    private_words: word::PrivateWords,
}

impl SpaceState {
    /// May still be loaded after the address space has ended.
    pub(super) const fn resident_root(&self) -> Option<u64> {
        match &self.root {
            Some(root) => Some(root.value.root()),
            None => None,
        }
    }

    pub(crate) const fn registered_root(&self) -> RegisteredRoot {
        match &self.root {
            Some(root) => root.value,
            None => panic!("an address space without its page tables was given out"),
        }
    }

    #[cfg(feature = "qemu-test")]
    pub(crate) const fn root(&self) -> u64 {
        self.registered_root().root()
    }

    pub(crate) fn user_walk(&self) -> UserWalk<'_> {
        // SAFETY: the borrowed state stays locked for the walk. No mapping or
        // root disappears until the guard leaves. Table and user accesses stay atomic.
        unsafe { self.alias.walk(self.registered_root().root()) }
    }

    pub(crate) const fn mappings(&self) -> &MappingTable<ObjectId> {
        &self.mappings
    }

    pub(crate) const fn limits(&self) -> Span {
        self.mappings.limits()
    }

    /// Checks a byte range, including an empty range at the exclusive end.
    pub(crate) fn byte_range_end(&self, start: u64, length: u64) -> Result<u64, AxiomError> {
        let limits = self.limits();
        start
            .checked_add(length)
            .filter(|&end| start >= limits.start() && end <= limits.end())
            .ok_or(AxiomError::InvalidArgument)
    }

    /// Checks whether this address space can be read or changed.
    pub(crate) fn check_live(&self) -> Result<(), AxiomError> {
        if self.ended {
            return Err(AxiomError::NotFound);
        }
        Ok(())
    }

    pub(crate) const fn waiters(&mut self) -> &mut WaitList {
        &mut self.waiters
    }

    pub(crate) const fn word_waiters_mut(&mut self) -> &mut WaitList {
        &mut self.word_waiters
    }

    pub(crate) const fn private_words(&mut self) -> &mut word::PrivateWords {
        &mut self.private_words
    }

    /// How many threads are registered here.
    #[cfg(any(feature = "test-user-copy", feature = "thread-hooks"))]
    pub(crate) const fn waiting(&self) -> u32 {
        self.waiters.len() + self.word_waiters.len() + self.private_words.len()
    }

    /// Wakes every thread that waits for a page or a change in this address
    /// space: a page arrived, or a mapping changed.
    pub(crate) fn wake(&mut self) {
        self.waiters.wake_all();
    }

    /// Wakes page and shared word waiters. Private waiters remove their
    /// registration when process end marks their thread.
    pub(crate) fn wake_all_waiters(&mut self) {
        WaitList::wake_all_many(&mut [&mut self.waiters, &mut self.word_waiters]);
    }

    /// Marks the address space and wakes its waiters. The caller marks every
    /// live thread of the process in the same hold, so a page fault round
    /// refuses the thread before it looks up the ended address space (O6).
    pub(crate) fn end(&mut self) {
        self.ended = true;
        self.wake_all_waiters();
    }

    /// Leaves an empty object with the same limits. The reaper frees the
    /// detached page tables and mappings outside this hold.
    pub(super) fn detach(&mut self) -> Self {
        assert!(self.ended, "the reaper took a live address space");
        self.wake_all_waiters();
        let limits = self.limits();
        Self {
            alias: self.alias,
            root: self.root.take(),
            mappings: core::mem::replace(&mut self.mappings, MappingTable::new(limits)),
            ended: true,
            waiters: WaitList::EMPTY,
            word_waiters: WaitList::EMPTY,
            private_words: word::PrivateWords::EMPTY,
        }
    }

    /// Frees the page tables, and then gives back the mapped objects. The caller
    /// holds no lock (O3). An empty object has already given them back.
    pub(super) fn destroy(self) {
        let Some(Charged {
            value: root,
            mut charge,
        }) = self.root
        else {
            return;
        };
        #[cfg(feature = "test-jobs-root")]
        crate::tests::jobs_root::before_root_free(root.root(), &self.mappings);

        let reclaimed =
            match reclaim_root(root, |arena, bytes| arena.refund_part(&mut charge, bytes)) {
                Ok(reclaimed) => reclaimed,
                Err(error) => {
                    charge.abandon();
                    log_teardown_error(error);
                    return;
                }
            };

        let bytes = self.mappings.backing_bytes();
        for object in self.mappings.into_objects() {
            release_mapped(object);
        }
        if bytes != 0 {
            with_objects(|arena, _| arena.refund_part(&mut charge, bytes));
        }
        finish_charge(charge, to_usize(reclaimed.refused) * FRAME_BYTES);
    }
}

fn reclaim_root(
    root: RegisteredRoot,
    mut refund: impl FnMut(&mut ObjectArena, usize),
) -> Result<Reclaimed, MemoryError> {
    let detached = memory::forget_address_space(root)?;
    memory::reclaim_address_space(detached, |freed| {
        with_objects(|arena, _| refund(arena, to_usize(freed) * FRAME_BYTES));
    })
}

fn log_teardown_error(error: MemoryError) {
    // The page tables may still show the objects, so they stay.
    console::log(format_args!(
        "objects: address space teardown failed: {error:?}\n"
    ));
}

/// Why a change or a query was refused. Nothing changed.
pub(crate) enum Refused {
    /// Part of the range is in an unfinished change. The caller waits, as for
    /// an absent page, and tries again.
    Changing,
    Failed(AxiomError),
}

impl Refused {
    /// The error for a caller that never waits, because nothing else can
    /// change the address space of a process that does not run yet.
    const fn into_error(self) -> AxiomError {
        match self {
            Self::Changing => AxiomError::Busy,
            Self::Failed(error) => error,
        }
    }
}

impl From<AxiomError> for Refused {
    fn from(error: AxiomError) -> Self {
        Self::Failed(error)
    }
}

impl From<MemoryError> for Refused {
    fn from(error: MemoryError) -> Self {
        AxiomError::from(error).into()
    }
}

impl From<Refusal> for Refused {
    fn from(refusal: Refusal) -> Self {
        Self::Failed(match refusal {
            Refusal::Changing => return Self::Changing,
            Refusal::OutsideLimits => AxiomError::InvalidArgument,
            Refusal::AlreadyExists => AxiomError::AlreadyExists,
            Refusal::NotFound => AxiomError::NotFound,
            Refusal::AboveMaximum => AxiomError::AccessDenied,
            Refusal::OutOfMemory => AxiomError::OutOfMemory,
        })
    }
}

/// Where a new range goes.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
    /// The lowest free range.
    Anywhere,
    At(u64, Placement),
}

/// A mapping to make. Its permissions are mappable, within its maximum, and
/// allowed by the handle that names the object.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewMapping {
    pub(crate) target: Target,
    pub(crate) length: u64,
    pub(crate) mapping: Mapping<ObjectId>,
}

/// An empty space whose page tables are owned here until it enters the arena.
pub(crate) struct Unpublished {
    root: Option<Staged<RegisteredRoot>>,
    control: Option<Control>,
    limits: Span,
}

impl Unpublished {
    #[cfg(feature = "qemu-test")]
    pub(crate) fn new() -> Result<Self, AxiomError> {
        Self::new_in(JobId::Root)
    }

    pub(crate) fn new_in(job: JobId) -> Result<Self, AxiomError> {
        Self::with_limits_in(job, NATIVE_LIMITS)
    }

    fn with_limits_in(job: JobId, limits: Span) -> Result<Self, AxiomError> {
        let reservation = with_objects(|arena, _| arena.reserve_charge_in(job, ROOT_BYTES));
        Self::with_reserved_root(limits, reservation)
    }

    pub(crate) fn with_reserved_root(
        limits: Span,
        reservation: Reservation,
    ) -> Result<Self, AxiomError> {
        let mut control = None;
        let root = reservation.prepare(|| {
            if !crate::arch::paging::USER_LIMITS.contains(limits) {
                return Err(AxiomError::InvalidArgument);
            }
            let backing = Arc::try_new_in(
                Lock::new(
                    LockName::Space,
                    SpaceState {
                        alias: memory::user_alias()?,
                        root: None,
                        mappings: MappingTable::new(limits),
                        ended: false,
                        waiters: WaitList::EMPTY,
                        word_waiters: WaitList::EMPTY,
                        private_words: word::PrivateWords::EMPTY,
                    },
                ),
                control::ControlAllocator,
            )
            .map_err(|_| AxiomError::OutOfMemory)?;
            let root = memory::create_address_space_with(limits, |bytes, publish| {
                let growth = with_objects(|arena, _| arena.reserve_charge(bytes));
                match publish() {
                    Ok(RootGrowth::Published { old_bytes }) => {
                        with_objects(|arena, _| arena.record_root_growth(growth, old_bytes));
                        Ok(())
                    }
                    Ok(RootGrowth::Raced) => {
                        growth.cancel();
                        Ok(())
                    }
                    Err(error) => {
                        growth.cancel();
                        Err(error)
                    }
                }
            })?;
            control = Some(backing);
            Ok(root)
        })?;
        Ok(Self {
            root: Some(root),
            control,
            limits,
        })
    }

    /// The caller reserved the address space's arena slot.
    pub(crate) fn publish(
        &mut self,
        arena: &mut ObjectArena,
        slot: super::ObjectReservation,
    ) -> ObjectId {
        let (root, mut reserved) = self
            .root
            .take()
            .unwrap_or_else(|| panic!("the address space is published once"))
            .into_parts();
        let value = self
            .control
            .take()
            .unwrap_or_else(|| panic!("the draft owns its control"));
        let charge = reserved.commit_part(control::BYTES, arena);
        value.lock().root = Some(Charged {
            value: root,
            charge: arena.commit_charge(reserved),
        });
        let space = AddressSpace {
            control: Charged { value, charge },
            limits: self.limits,
        };
        arena.fill_reserved(slot, Object::AddressSpace(space))
    }
}

impl Drop for Unpublished {
    fn drop(&mut self) {
        if let Some(mut root) = self.root.take() {
            drop(self.control.take());
            with_objects(|arena, _| root.cancel_part_in(arena, control::BYTES));
            match reclaim_root(root.value, |arena, bytes| root.cancel_part_in(arena, bytes)) {
                Ok(reclaimed) => root.finish(to_usize(reclaimed.refused) * FRAME_BYTES),
                Err(error) => {
                    root.abandon();
                    log_teardown_error(error);
                }
            }
        }
    }
}

/// Creates an address space with no ranges. The caller owns its reference.
#[cfg(feature = "qemu-test")]
pub(crate) fn create() -> Result<ObjectId, AxiomError> {
    create_in(JobId::Root)
}

pub(crate) fn create_in(job: JobId) -> Result<ObjectId, AxiomError> {
    publish(job, Unpublished::new_in(job)?)
}

#[cfg(feature = "test-mem-negative")]
pub(crate) fn create_wide() -> Result<ObjectId, AxiomError> {
    publish(
        JobId::Root,
        Unpublished::with_limits_in(JobId::Root, crate::arch::paging::USER_LIMITS)?,
    )
}

fn publish(job: JobId, mut space: Unpublished) -> Result<ObjectId, AxiomError> {
    with_objects(|arena, _| {
        let slot = arena.reserve_in(job)?;
        Ok(space.publish(arena, slot))
    })
}

fn space_mut(arena: &ObjectArena, id: ObjectId) -> Result<LockGuard<'_, SpaceState>, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_address_space()
}

#[cfg(feature = "user-page-hooks")]
pub(crate) fn change_user_page(
    arena: &ObjectArena,
    (id, virt): (ObjectId, u64),
    change: crate::arch::paging::PageChange,
) -> Option<()> {
    let state = space_mut(arena, id).ok()?;
    memory::change_user_page(
        crate::arch::paging::UserAddress {
            root: state.registered_root().root(),
            virt,
        },
        change,
    )
}

fn space_control(arena: &ObjectArena, id: ObjectId) -> Result<Control, AxiomError> {
    let Object::AddressSpace(owner) = arena.get(id).map_err(arena_error)? else {
        return Err(AxiomError::WrongKind);
    };
    Ok(owner.control())
}

fn grow_ranges<'a>(
    (arena, charge): (&mut ObjectArena, &mut Charge),
    growth: Growth<'a, ObjectId>,
    provision: &mut memory::heap::Provision<'_>,
) -> Result<Grown<'a>, Refusal> {
    let replaced = growth.replaced_bytes();
    let reservation = arena.reserve_charge_in(charge.payer(), growth.allocation_bytes());
    match growth.allocate_with(provision) {
        Ok(grown) => {
            charge.merge(arena.commit_charge(reservation));
            if replaced != 0 {
                arena.refund_part(charge, replaced);
            }
            Ok(grown)
        }
        Err(error) => {
            reservation.cancel_in(arena);
            Err(error)
        }
    }
}

/// Deferred page-table installation carried by [`Change`] across bounded holds.
#[derive(Debug)]
struct PendingTables {
    next_virt: u64,
    remaining: u64,
    reservation: Reservation,
}

enum PrepareOutcome {
    Ready(Option<PendingTables>),
    Continue,
}

impl SpaceState {
    fn prepare(
        &mut self,
        (arena, span, page, plan): (
            &mut ObjectArena,
            Span,
            Option<UserPage>,
            &mut Option<TablePlan>,
        ),
        mark: impl FnOnce(
            &mut MappingTable<ObjectId>,
            &mut ObjectArena,
            &mut Charge,
            &mut memory::heap::Provision<'_>,
        ) -> Result<(), Refusal>,
    ) -> Result<PrepareOutcome, Refused> {
        let Some(root) = &mut self.root else {
            panic!("a live address space must have page tables");
        };
        if page.is_none() {
            mark(
                &mut self.mappings,
                arena,
                &mut root.charge,
                &mut memory::heap::provision_room,
            )?;
            return Ok(PrepareOutcome::Ready(None));
        }

        let range = SpaceRange {
            root: root.value,
            span,
        };
        let payer = root.charge.payer();
        let mut reservation = None;
        let result = memory::prepare_space_range(range, plan, |needed, provision| {
            if needed != 0 {
                reservation = Some(arena.reserve_charge_in(payer, to_usize(needed) * FRAME_BYTES));
            }
            mark(&mut self.mappings, arena, &mut root.charge, provision).map_err(Refused::from)
        });
        match result {
            Ok(PrepareTables::Installed) => {
                if let Some(reserved) = reservation {
                    root.charge.merge(arena.commit_charge(reserved));
                }
                Ok(PrepareOutcome::Ready(None))
            }
            Ok(PrepareTables::Deferred(needed)) => {
                let reservation = reservation
                    .unwrap_or_else(|| panic!("deferred table build must reserve its charge"));
                Ok(PrepareOutcome::Ready(Some(PendingTables {
                    next_virt: span.start(),
                    remaining: needed,
                    reservation,
                })))
            }
            Ok(PrepareTables::Continue) => {
                if let Some(reserved) = reservation {
                    reserved.cancel_in(arena);
                }
                Ok(PrepareOutcome::Continue)
            }
            Err(error) => {
                if let Some(reserved) = reservation {
                    reserved.cancel_in(arena);
                }
                Err(error)
            }
        }
    }

    fn grow<R>(
        &mut self,
        arena: &mut ObjectArena,
        edit: impl FnOnce(
            &mut MappingTable<ObjectId>,
            &mut ObjectArena,
            &mut Charge,
        ) -> Result<R, Refusal>,
    ) -> Result<R, Refusal> {
        let Some(root) = &mut self.root else {
            panic!("a live address space must have page tables");
        };
        edit(&mut self.mappings, arena, &mut root.charge)
    }
}

/// Installs one bounded group of pending tables for `space`.
fn install_pending_step(
    (space, span): (ObjectId, Span),
    mut pending: PendingTables,
) -> Result<Option<PendingTables>, AxiomError> {
    with_objects(|arena, _| {
        let control = match space_control(arena, space) {
            Ok(control) => control,
            Err(error) => {
                memory::cancel_table_promise(pending.remaining);
                pending.reservation.cancel_in(arena);
                return Err(error);
            }
        };
        let mut target = control.lock();
        if let Err(error) = target.check_live() {
            drop(target);
            memory::cancel_table_promise(pending.remaining);
            pending.reservation.cancel_in(arena);
            return Err(error);
        }
        let Some(root) = &mut target.root else {
            panic!("a live address space must have page tables");
        };
        let range = SpaceRange {
            root: root.value,
            span,
        };
        let (added, done) =
            memory::install_table_group(range, &mut pending.next_virt, &mut pending.remaining)
                .unwrap_or_else(|error| entries_differ(error));
        if added != 0 {
            let committed = pending
                .reservation
                .commit_part(to_usize(added) * FRAME_BYTES, arena);
            root.charge.merge(committed);
        }
        drop(target);
        if done {
            if pending.remaining != 0 {
                memory::cancel_table_promise(pending.remaining);
                pending.reservation.cancel_in(arena);
            } else {
                pending.reservation.finish(0);
            }
            return Ok(None);
        }
        Ok(Some(pending))
    })
}

fn finish_kernel_plan(plan: &mut Option<TablePlan>) -> Result<(), AxiomError> {
    let Some(current) = plan.as_mut() else {
        return Ok(());
    };
    loop {
        match memory::advance_table_plan(current).map_err(AxiomError::from)? {
            PlanAdvance::Continue => {}
            PlanAdvance::Done => return Ok(()),
            PlanAdvance::Stale => {
                *plan = None;
                return Ok(());
            }
        }
    }
}

#[cfg(any(feature = "test-mem-negative", feature = "test-tickets-negative"))]
pub(crate) fn prepare_test_tables(space: ObjectId, span: Span) -> Result<(), AxiomError> {
    let mut plan = None;
    let mut pending = loop {
        let prepared = with_objects(|arena, _| {
            let control = space_control(arena, space)?;
            let mut target = control.lock();
            target.check_live()?;
            target.prepare(
                (arena, span, UserPage::new(Permissions::READ), &mut plan),
                |_, _, _, _| Ok(()),
            )
        });
        match prepared {
            Ok(PrepareOutcome::Ready(pending)) => break pending,
            Ok(PrepareOutcome::Continue) => finish_kernel_plan(&mut plan)?,
            Err(refused) => return Err(refused.into_error()),
        }
    };
    while let Some(current) = pending {
        pending = install_pending_step((space, span), current)?;
    }
    Ok(())
}

/// Finds `length` bytes for `target`, which need not be free yet.
fn place(space: &SpaceState, target: Target, length: u64) -> Result<Span, AxiomError> {
    match target {
        Target::Anywhere => space
            .mappings
            .find_free(length)
            .ok_or(AxiomError::OutOfMemory),
        Target::At(start, _) => Span::new(start, length)
            .filter(|span| space.mappings.limits().contains(*span))
            .ok_or(AxiomError::InvalidArgument),
    }
}

/// Prepares `new` in the address space `space` and marks its range.
///
/// # Errors
///
/// For registers `AccessDenied` in another address space than the driver's, and
/// `NotFound` if the device is not running. `InvalidArgument` for a range outside
/// the object or the address space, `AlreadyExists` if the range touches a mapping, or a reservation that the
/// placement does not ask for, `NotFound` if a page is not reserved and has to
/// be, and `OutOfMemory` for a missing frame, range, or record.
#[cfg(feature = "qemu-test")]
pub(crate) fn begin_map(
    arena: &mut ObjectArena,
    space: ObjectId,
    new: NewMapping,
) -> Result<Change, Refused> {
    let mut plan = None;
    let mut change = None;
    let ready = begin_map_with_plan(arena, space, (new, &mut plan, &mut change))?;
    assert!(
        ready,
        "single-hold begin_map requires a range within one preflight hold"
    );
    Ok(change.unwrap_or_else(|| panic!("ready begin_map must populate its change")))
}

/// Like [`begin_map`], returning `Ok(false)` when `*plan` needs more holds.
/// Writes the prepared change into `out` when it returns `Ok(true)`.
pub(crate) fn begin_map_with_plan(
    arena: &mut ObjectArena,
    space: ObjectId,
    (new, plan, out): (NewMapping, &mut Option<TablePlan>, &mut Option<Change>),
) -> Result<bool, Refused> {
    let NewMapping {
        target,
        length,
        mapping,
    } = new;
    let object = arena.get(mapping.object).map_err(arena_error)?;
    let object = object.as_memory()?;
    if let Some(registers) = object.registers() {
        registers.check_space(space)?;
    }
    if object.source(mapping.offset, length).is_none() {
        return Err(AxiomError::InvalidArgument.into());
    }
    let placement = match target {
        Target::Anywhere => Placement::InFree,
        Target::At(_, placement) => placement,
    };
    let Object::AddressSpace(owner) = arena.get(space).map_err(arena_error)? else {
        return Err(AxiomError::WrongKind.into());
    };
    let owner = owner.control();
    let mut area = owner.lock();
    area.check_live()?;
    let span = place(&area, target, length)?;
    area.mappings.validate_map(span, placement)?;

    arena.retain(mapping.object).map_err(arena_error)?;
    let page = UserPage::new(mapping.permissions);
    let region = Region {
        span,
        usage: Usage::Mapped(mapping),
    };
    let prepared = area.prepare(
        (arena, span, page, plan),
        |mappings, arena, charge, provision| {
            mappings.begin_map_with((region, placement), |growth| {
                grow_ranges((arena, charge), growth, provision)
            })
        },
    );
    drop(area);
    let tables = match prepared {
        Ok(PrepareOutcome::Ready(tables)) => tables,
        Ok(PrepareOutcome::Continue) => {
            drop_reference(arena, mapping.object);
            return Ok(false);
        }
        Err(error) => {
            // The caller's handle still holds the object.
            drop_reference(arena, mapping.object);
            return Err(error);
        }
    };

    *out = Some(Change::new(
        arena,
        Change {
            space,
            span,
            done: 0,
            pass: Pass::Give,
            tables,
            kind: ChangeKind::Map { mapping, page },
        },
    ));
    Ok(true)
}

/// Reserves `length` bytes at `target` and returns the range.
///
/// # Errors
///
/// `InvalidArgument` for a range outside the address space, `AlreadyExists` if
/// a page of it is in use, and `OutOfMemory` for a missing range or record.
pub(crate) fn reserve(
    arena: &mut ObjectArena,
    space: ObjectId,
    (target, length): (Target, u64),
) -> Result<Span, Refused> {
    let control = space_control(arena, space)?;
    let mut space = control.lock();
    space.check_live()?;
    let span = place(&space, target, length)?;
    space.grow(arena, |mappings, arena, charge| {
        mappings.reserve_with(span, |growth| {
            grow_ranges((arena, charge), growth, &mut memory::heap::provision_room)
        })
    })?;
    Ok(span)
}

/// Prepares the removal of `span` from the address space `space` and marks it.
///
/// # Errors
///
/// `NotFound` if a page of the range is free, and `OutOfMemory` if a range to
/// split has no room for its second part.
pub(crate) fn begin_unmap(
    arena: &mut ObjectArena,
    space: ObjectId,
    (span, afterward): (Span, Afterward),
) -> Result<Change, Refused> {
    let control = space_control(arena, space)?;
    let mut target = control.lock();
    target.check_live()?;
    let split = target.grow(arena, |mappings, arena, charge| {
        mappings.begin_unmap_with(span, |growth| {
            grow_ranges((arena, charge), growth, &mut memory::heap::provision_room)
        })
    })?;
    drop(target);
    retain_split(arena, split);
    Ok(Change::new(
        arena,
        Change {
            space,
            span,
            done: 0,
            pass: Pass::Take,
            tables: None,
            kind: ChangeKind::Unmap(afterward),
        },
    ))
}

/// Prepares new `permissions`, which are mappable, for `span` in the address
/// space `space`, and marks it.
///
/// # Errors
///
/// `NotFound` if a page of the range is not mapped, or shows registers of a device
/// that is not running, `AccessDenied` for permissions above the maximum of a
/// mapping, and `OutOfMemory` for a missing frame or range.
#[cfg(feature = "qemu-test")]
pub(crate) fn begin_protect(
    arena: &mut ObjectArena,
    space: ObjectId,
    (span, permissions): (Span, Permissions),
) -> Result<Change, Refused> {
    let mut plan = None;
    begin_protect_with_plan(arena, space, (span, permissions, &mut plan))?.ok_or_else(|| {
        panic!("single-hold begin_protect requires a range within one preflight hold")
    })
}

/// Like [`begin_protect`], returning `Ok(None)` when `*plan` needs more holds.
pub(crate) fn begin_protect_with_plan(
    arena: &mut ObjectArena,
    space: ObjectId,
    (span, permissions, plan): (Span, Permissions, &mut Option<TablePlan>),
) -> Result<Option<Change>, Refused> {
    check_registers_in(arena, space, span)?;
    let control = space_control(arena, space)?;
    let mut target = control.lock();
    target.check_live()?;
    let split = target.mappings.validate_protect(span, permissions)?;
    let tables = match target.prepare(
        (arena, span, UserPage::new(permissions), plan),
        |mappings, arena, charge, provision| {
            mappings.begin_protect_with((span, permissions), |growth| {
                grow_ranges((arena, charge), growth, provision)
            })
        },
    )? {
        PrepareOutcome::Ready(tables) => tables,
        PrepareOutcome::Continue => return Ok(None),
    };
    drop(target);
    retain_split(arena, split);

    let (gives, takes) = {
        let target = space_mut(arena, space)?;
        let old = || {
            target
                .mappings
                .changing_mappings(span)
                .map(|(_, mapping)| mapping.permissions)
        };
        (
            old().any(|old| !old.contains(permissions)),
            old().any(|old| !permissions.contains(old)),
        )
    };
    Ok(Some(Change::new(
        arena,
        Change {
            space,
            span,
            done: 0,
            pass: if takes { Pass::Take } else { Pass::Give },
            tables,
            kind: ChangeKind::Protect { permissions, gives },
        },
    )))
}

/// Checks that the devices whose registers `span` shows are running, also in a part
/// that is changing. So no new change can hold up a withdrawal.
fn check_registers_in(arena: &ObjectArena, space: ObjectId, span: Span) -> Result<(), AxiomError> {
    let space = arena.get(space).map_err(arena_error)?.as_address_space()?;
    for mapping in space.mappings.mappings_in(span) {
        let object = arena.get(mapping.object).map_err(arena_error)?;
        if let Some(registers) = object.as_memory()?.registers() {
            registers.check_running()?;
        }
    }
    Ok(())
}

/// Takes a reference for each new part of a mapping that a change splits.
fn retain_split(arena: &mut ObjectArena, split: [Option<ObjectId>; 2]) {
    for object in split.into_iter().flatten() {
        // The original mapping keeps the object live under OBJECTS. There are
        // at most 128 live spaces with 1,024 ranges each. Handle tables are
        // bounded too, and ipc bounds queued and detached grants by u16::MAX.
        // These and the references held by active calls fit in a u32.
        assert!(
            arena.retain(object).is_ok(),
            "a split mapping must have room for its references"
        );
    }
}

/// The permissions in both sets. If both are mappable, so is the result.
fn common(first: Permissions, second: Permissions) -> Permissions {
    Permissions::from_bits(first.bits() & second.bits()).unwrap_or(Permissions::NONE)
}

#[derive(Clone, Copy, Debug)]
enum ChangeKind {
    Map {
        mapping: Mapping<ObjectId>,
        page: Option<UserPage>,
    },
    Protect {
        permissions: Permissions,
        /// Some page gets access that it did not have.
        gives: bool,
    },
    Unmap(Afterward),
}

/// What one pass over the range does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// Takes the lost access away.
    Take,
    /// Gives the new access.
    Give,
}

/// A prepared change of a marked range. It owns a reference to the address
/// space until [`complete`](Self::complete) returns.
#[must_use = "the range stays marked until the change is complete"]
#[derive(Debug)]
pub(crate) struct Change {
    space: ObjectId,
    span: Span,
    /// The pass that goes on, and the bytes from the start that it is done with.
    pass: Pass,
    done: u64,
    tables: Option<PendingTables>,
    kind: ChangeKind,
}

#[cfg(feature = "test-smp-unmap")]
impl Clone for Change {
    fn clone(&self) -> Self {
        assert!(
            self.tables.is_none(),
            "remote_group runs only after pending page tables are installed"
        );
        Self {
            space: self.space,
            span: self.span,
            pass: self.pass,
            done: self.done,
            tables: None,
            kind: self.kind,
        }
    }
}

impl Change {
    fn new(arena: &mut ObjectArena, change: Self) -> Self {
        if arena.retain(change.space).is_err() {
            panic!("a live address space has more references than the kernel can hold");
        }
        change
    }

    pub(crate) const fn span(&self) -> Span {
        self.span
    }

    /// Carries the change out. Runs `pause` between two holds of the lock. A
    /// mark on the thread does not end it while the target lives.
    ///
    /// # Errors
    ///
    /// `NotFound` if the target ended. Its teardown owns any mappings that
    /// are still in the table.
    pub(crate) fn complete(mut self, pause: impl Fn()) -> Result<(), AxiomError> {
        let result = self.run(pause);
        // A live address space has another owner. A shell has nothing to free.
        with_objects(|arena, _| drop_reference(arena, self.space));
        result
    }

    fn run(&mut self, pause: impl Fn()) -> Result<(), AxiomError> {
        self.install_tables(&pause)?;
        self.change_pass(&pause)?;
        if self.pass == Pass::Take
            && let ChangeKind::Protect { gives: true, .. } = self.kind
        {
            self.pass = Pass::Give;
            self.done = 0;
            pause();
            self.change_pass(&pause)?;
        }

        if matches!(self.kind, ChangeKind::Unmap(_)) {
            while let Some(object) = self.take_object()? {
                #[cfg(feature = "test-delegate-end")]
                crate::tests::hooks::pause_mapping(
                    crate::tests::hooks::MappingPause::AfterUnmapTake,
                );
                release_mapped(object);
            }
        }

        #[cfg(any(
            feature = "test-delegate-end",
            feature = "test-delegate-negative",
            feature = "test-threads",
            feature = "test-tickets-negative"
        ))]
        crate::tests::hooks::pause_mapping(crate::tests::hooks::MappingPause::BeforeFinish);
        let mut end_walk = self.takes_reading().then_some(word::Walk::EMPTY);
        let mut private_end = end_walk;
        loop {
            let done = with_objects(|arena, _| {
                let Object::AddressSpace(owner) = arena.get(self.space).map_err(arena_error)?
                else {
                    return Err(AxiomError::WrongKind);
                };
                let control = owner.control();
                let mut space = control.lock();
                if let Err(error) = space.check_live() {
                    if let Some(walk) = &private_end {
                        space.private_words.cancel(walk, self.space);
                    }
                    return Err(error);
                }
                if let Some(walk) = &mut private_end {
                    let worked = space.private_words.has_links();
                    if !worked || !space.private_words.end_step(walk, (self.space, self.span)) {
                        private_end = None;
                    }
                    if worked {
                        return Ok(false);
                    }
                }
                if let Some(walk) = &mut end_walk
                    && !word::end_in_step(
                        arena,
                        (self.space, self.span),
                        (space.word_waiters_mut(), walk),
                    )
                {
                    return Ok(false);
                }
                match self.kind {
                    ChangeKind::Map { .. } => space.mappings.finish_map(self.span),
                    ChangeKind::Protect { permissions, .. } => {
                        space.mappings.finish_protect(self.span, permissions);
                    }
                    ChangeKind::Unmap(afterward) => {
                        space.mappings.finish_unmap(self.span, afterward);
                    }
                }
                space.wake();
                Ok(true)
            })?;
            if done {
                return Ok(());
            }
            pause();
        }
    }

    fn install_tables(&mut self, pause: &impl Fn()) -> Result<(), AxiomError> {
        while let Some(pending) = self.tables.take() {
            let next = install_pending_step((self.space, self.span), pending)?;
            self.tables = next;
            if self.tables.is_some() {
                #[cfg(feature = "test-mem-negative")]
                if let Some(tables) = &self.tables {
                    crate::tests::mem_negative::between_table_groups(tables.remaining);
                }
                pause();
            }
        }
        Ok(())
    }

    /// A removal pass can jump gaps. Keep its target root until the last
    /// changed group, even if the next hold finds an ended address space.
    fn change_pass(&mut self, pause: impl Fn()) -> Result<(), AxiomError> {
        let mut removed_from = None;
        let mut removed_on = 0;
        let result = loop {
            let Some(part) = self.next_part() else {
                break Ok(());
            };
            #[cfg(feature = "test-smp-unmap")]
            let group = crate::tests::smp_unmap::confirmation::remote_group(self, part)
                .unwrap_or_else(|| self.change_entries(part));
            #[cfg(not(feature = "test-smp-unmap"))]
            let group = self.change_entries(part);
            let (end, removed) = match group {
                Ok(group) => group,
                Err(error) => break Err(error),
            };
            self.done = end - self.span.start();
            if let Some(RootOn { root, cpu }) = removed {
                removed_from = Some(root);
                removed_on |= 1 << cpu.get();
            }
            if self.next_part().is_some() {
                #[cfg(any(feature = "test-delegate-end", feature = "test-threads"))]
                {
                    use crate::tests::hooks::{MappingPause, pause_mapping};

                    let point = if matches!(self.kind, ChangeKind::Protect { .. })
                        && self.pass == Pass::Give
                    {
                        MappingPause::GivingAccess
                    } else {
                        MappingPause::BetweenGroups
                    };
                    pause_mapping(point);
                }
                pause();
            }
        };
        if let Some(root) = removed_from {
            crate::arch::paging::confirm_removal(root, removed_on);
        }
        result
    }

    /// Whether the program can read nothing in the range afterward.
    const fn takes_reading(&self) -> bool {
        match self.kind {
            ChangeKind::Map { .. } => false,
            ChangeKind::Protect { permissions, .. } => !permissions.contains(Permissions::READ),
            ChangeKind::Unmap(_) => true,
        }
    }

    /// The pages whose entries change in the next hold.
    fn next_part(&self) -> Option<Span> {
        let has_pass = match (self.kind, self.pass) {
            (ChangeKind::Map { page, .. }, _) => page.is_some(),
            (ChangeKind::Protect { gives, .. }, Pass::Give) => gives,
            (ChangeKind::Protect { .. }, Pass::Take) | (ChangeKind::Unmap(_), _) => true,
        };
        if !has_pass {
            return None;
        }

        let left = self.span.length() - self.done;
        Span::new(self.span.start() + self.done, next_group(left))
    }

    /// Returns the end of this group and the root and CPU of a removal.
    pub(crate) fn change_entries(&self, part: Span) -> Result<(u64, Option<RootOn>), AxiomError> {
        with_objects(|arena, _| -> Result<_, AxiomError> {
            let space = arena
                .get(self.space)
                .map_err(arena_error)?
                .as_address_space()?;
            let taking = match (self.kind, self.pass) {
                (ChangeKind::Protect { permissions, .. }, Pass::Take) => Some(permissions),
                (ChangeKind::Unmap(_), _) => Some(Permissions::NONE),
                _ => None,
            };
            let part = if let Some(permissions) = taking {
                let Some(group) = self.removal_group(&space, permissions) else {
                    return Ok((self.span.end(), None));
                };
                group
            } else {
                part
            };
            #[cfg(feature = "test-mem-negative")]
            crate::tests::mem_negative::record_change_hold(part.length());
            let range = SpaceRange {
                root: space.registered_root(),
                span: part,
            };
            let changed = match self.kind {
                ChangeKind::Map {
                    mapping,
                    page: Some(page),
                } => {
                    let source = shown(
                        arena,
                        (mapping.object, mapping.offset + self.done),
                        part.length(),
                    )?;
                    memory::map_space_range(range, source, page).map(|()| false)
                }
                ChangeKind::Map { page: None, .. } => Ok(false),
                ChangeKind::Protect { permissions, .. } => {
                    let mut revoked = false;
                    for (span, mapping) in space.mappings().changing_mappings(part) {
                        let part = ProtectPart {
                            range: SpaceRange { span, ..range },
                            pass: self.pass,
                            permissions,
                        };
                        revoked |= protect_part(arena, part, &mapping)?
                            .unwrap_or_else(|error| entries_differ(error));
                    }
                    Ok(revoked)
                }
                ChangeKind::Unmap(_) => memory::unmap_space_range(range),
            };
            let revoked = changed.unwrap_or_else(|error| entries_differ(error));
            let removed = revoked.then(|| RootOn {
                cpu: crate::arch::cpu_index(),
                root: range.root.root(),
            });
            Ok((part.end(), removed))
        })
    }

    /// Finds the next contiguous group of pages that lose access. Pages
    /// with no old access, including reservations, have no entry. Pages
    /// whose access only grows are left for the give pass.
    fn removal_group(&self, space: &SpaceState, permissions: Permissions) -> Option<Span> {
        let remaining = Span::new(
            self.span.start() + self.done,
            self.span.length() - self.done,
        )?;
        let mut changing = space
            .mappings
            .changing_mappings(remaining)
            .filter(|(_, mapping)| !permissions.contains(mapping.permissions));
        let (first, _) = changing.next()?;
        let limit = first.start() + next_group(self.span.end() - first.start());

        let mut end = first.end().min(limit);
        for (next, _) in changing {
            if end == limit || next.start() != end {
                break;
            }
            end = next.end().min(limit);
        }
        Span::new(first.start(), end - first.start())
    }

    fn take_object(&self) -> Result<Option<ObjectId>, AxiomError> {
        with_objects(|arena, _| {
            Ok(space_mut(arena, self.space)?
                .mappings
                .take_object(self.span))
        })
    }
}

/// Pages of one mapping in one pass of a protect.
struct ProtectPart {
    range: SpaceRange,
    pass: Pass,
    /// What the change gives in the end.
    permissions: Permissions,
}

/// Changes the page-table entries of `part`, which shows `mapping` with its old
/// permissions. Between the two passes the pages allow what is in both the old
/// and the new permissions.
fn protect_part(
    arena: &ObjectArena,
    part: ProtectPart,
    mapping: &Mapping<ObjectId>,
) -> Result<Result<bool, MemoryError>, AxiomError> {
    let ProtectPart {
        range,
        pass,
        permissions,
    } = part;
    let old = mapping.permissions;
    let kept = UserPage::new(common(old, permissions));
    if pass == Pass::Take {
        return Ok(match (UserPage::new(old), kept) {
            (None, _) => Ok(false),
            (Some(_), None) => memory::unmap_space_range(range),
            (Some(_), Some(kind)) => memory::take_space_access(range, kind),
        });
    }

    let Some(kind) = UserPage::new(permissions) else {
        return Ok(Ok(false));
    };
    #[cfg(feature = "test-delegate-smp")]
    if permissions.contains(Permissions::EXECUTE) {
        crate::tests::delegate_smp::execute_granted(range.root.root(), range.span.start());
    }
    let source = shown(arena, (mapping.object, mapping.offset), range.span.length())?;
    let changed = match kept {
        None => memory::map_space_range(range, source, kind),
        Some(_) => memory::give_space_access(range, source, kind),
    };
    Ok(changed.map(|()| false))
}

/// What `length` bytes of `object` from `offset` show. The range was checked when
/// the change began, so an empty source stands for a table that is wrong.
fn shown(
    arena: &ObjectArena,
    (object, offset): (ObjectId, u64),
    length: u64,
) -> Result<UserSource<'_>, AxiomError> {
    let object = arena.get(object).map_err(arena_error)?.as_memory()?;
    Ok(object
        .source(offset, length)
        .unwrap_or(UserSource::Frames(&[])))
}

/// A range that a withdrawal takes away, and the bytes from its start that are
/// gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Withdrawn {
    span: Span,
    done: u64,
    removed_from: Option<u64>,
}

/// What a step of [`withdraw`] leaves to do.
#[derive(Clone, Copy, Debug)]
pub(crate) enum WithdrawalStep {
    /// The next step goes on with this range, or looks for one.
    Next(Option<Withdrawn>),
    /// The range stays marked while the kernel thread confirms the removal.
    Confirm { space: ObjectId, range: UserRange },
    /// The reset can proceed because there are no register mappings or no live threads.
    Done,
}

/// Does one step of taking the registers of `device` out of the address space
/// `space`, at most one group of pages. `current` is the range that the step before
/// left.
///
/// Each range goes as a whole, so it needs no memory and no room in the table. It is
/// a reservation afterward. So the kernel gives its addresses to nothing else, and a
/// program that still uses them faults. A range in the change of another thread is
/// left for a later step. That change ends, and no new one begins, because the
/// device is not running any more.
///
/// # Errors
///
/// `InvalidHandle` or `WrongKind` if the address space or a mapped object is
/// stale or has the wrong kind. This breaks D12 while the driver has live
/// threads. An ended address space confirms any changed prefix before it
/// waits for the last thread to stop.
pub(super) fn withdraw(
    arena: &mut ObjectArena,
    (space, device): (ObjectId, ObjectId),
    current: Option<Withdrawn>,
) -> Result<WithdrawalStep, AxiomError> {
    match space_mut(arena, space) {
        // An ended driver can still have a thread on a CPU. Wait for its last
        // thread to stop, after which the device needs no withdrawal.
        Err(AxiomError::NotFound) => {
            let step = match current {
                Some(Withdrawn {
                    span,
                    removed_from: Some(root),
                    ..
                }) => WithdrawalStep::Confirm {
                    space,
                    range: UserRange { root, span },
                },
                _ => WithdrawalStep::Next(None),
            };
            return Ok(step);
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }

    let Withdrawn {
        span,
        done,
        mut removed_from,
    } = match current {
        Some(current) => current,
        None => match next_registers(arena, space, device)? {
            Registers::None => return Ok(WithdrawalStep::Done),
            Registers::Changing => return Ok(WithdrawalStep::Next(None)),
            Registers::At(span) => {
                let begun = space_mut(arena, space)?.mappings.begin_unmap(span);
                if let Err(refusal) = begun {
                    panic!("a whole range that no change has cannot be taken (D12): {refusal:?}");
                }
                Withdrawn {
                    span,
                    done: 0,
                    removed_from: None,
                }
            }
        },
    };

    let state = space_mut(arena, space)?;
    let root = state.registered_root();
    let length = next_group(span.length() - done);
    if let Some(part) = Span::new(span.start() + done, length) {
        let changed = memory::unmap_space_range(SpaceRange { root, span: part })
            .unwrap_or_else(|error| entries_differ(error));
        if changed {
            removed_from = Some(root.root());
        }
    }
    let done = done + length;
    if done < span.length() {
        return Ok(WithdrawalStep::Next(Some(Withdrawn {
            span,
            done,
            removed_from,
        })));
    }

    if let Some(root) = removed_from {
        return Ok(WithdrawalStep::Confirm {
            space,
            range: UserRange { root, span },
        });
    }
    drop(state);
    finish_withdrawal(arena, space, span)?;
    Ok(WithdrawalStep::Next(None))
}

/// Makes a withdrawn range a reservation after its old entries are gone.
/// An ended space leaves the range and its reference to the reaper.
pub(super) fn finish_withdrawal(
    arena: &mut ObjectArena,
    space: ObjectId,
    span: Span,
) -> Result<(), AxiomError> {
    let mut place_in = match space_mut(arena, space) {
        Err(AxiomError::NotFound) => return Ok(()),
        other => other?,
    };
    let object = place_in.mappings.take_object(span);
    place_in.mappings.finish_unmap(span, Afterward::Reserved);
    // No thread waits for a word there, because a register is none (D12).
    place_in.wake();
    drop(place_in);
    if let Some(object) = object {
        // An object with registers holds nothing, so there is no more to destroy.
        drop_reference(arena, object);
    }
    Ok(())
}

/// The registers of a device in an address space.
enum Registers {
    None,
    /// A range of them that no change has.
    At(Span),
    /// All that are left are in the changes of other threads.
    Changing,
}

fn next_registers(
    arena: &ObjectArena,
    space: ObjectId,
    device: ObjectId,
) -> Result<Registers, AxiomError> {
    let space = arena.get(space).map_err(arena_error)?.as_address_space()?;
    let mut found = Registers::None;
    for (span, mapping, is_changing) in space.mappings.mappings() {
        let object = arena.get(mapping.object).map_err(arena_error)?;
        let registers = object.as_memory()?.registers();
        if registers.is_none_or(|registers| registers.device != device) {
            continue;
        }
        if !is_changing {
            return Ok(Registers::At(span));
        }
        found = Registers::Changing;
    }
    Ok(found)
}

/// The page tables do not agree with the table of ranges. The change is half
/// done, and a page may show a frame of another object.
fn entries_differ(error: MemoryError) -> ! {
    panic!("the page tables of a marked range differ from its record (P3): {error:?}");
}

/// Maps a new object that shows `pages`, and that only the mapping keeps
/// alive, at `start`. The mapping can never have other permissions. For the
/// program and the stack of a process that does not run yet.
///
/// # Errors
///
/// `OutOfMemory`, and as for [`begin_map`]. The pages are freed.
#[expect(
    clippy::too_many_arguments,
    reason = "the pages, and where and how to map them"
)]
pub(crate) fn map_new_object(
    space: ObjectId,
    start: u64,
    permissions: Permissions,
    pages: Pages,
) -> Result<(), AxiomError> {
    let length = pages.size();
    let mut pages = Some(pages);
    let object = with_objects(|arena, _| insert_memory(arena, &mut pages))?;
    let new = NewMapping {
        target: Target::At(start, Placement::InFree),
        length,
        mapping: Mapping {
            object,
            offset: 0,
            permissions,
            maximum: permissions,
        },
    };

    let mut plan = None;
    let mut change = None;
    let mapped = loop {
        let begun = with_objects(|arena, _| {
            begin_map_with_plan(arena, space, (new, &mut plan, &mut change))
        });
        match begun {
            Ok(true) => {
                let change =
                    change.unwrap_or_else(|| panic!("ready begin_map must populate its change"));
                break change.complete(|| ());
            }
            Ok(false) => {
                if let Err(error) = finish_kernel_plan(&mut plan) {
                    break Err(error);
                }
            }
            Err(refused) => break Err(refused.into_error()),
        }
    };
    release(&[object]);
    mapped
}

/// Reserves the page at `start` in a process that does not run yet, so that
/// nothing is ever mapped there.
///
/// # Errors
///
/// As for [`reserve`].
pub(crate) fn reserve_page(space: ObjectId, start: u64) -> Result<(), AxiomError> {
    let target = Target::At(start, Placement::InFree);
    let reserved = with_objects(|arena, _| reserve(arena, space, (target, user::PAGE_SIZE)));
    match reserved {
        Ok(_) => Ok(()),
        Err(refused) => Err(refused.into_error()),
    }
}
