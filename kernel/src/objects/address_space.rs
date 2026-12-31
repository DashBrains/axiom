//! Address spaces: the page tables of a process, and which object each of
//! its ranges shows (ADR 0045).
//!
//! A mapping owns one reference to its memory object, so the object outlives
//! its handles. Map, protect, and unmap follow the same steps.
//!
//! 1. **Prepare**, in one hold of `OBJECTS`: check the whole range, take what
//!    the change needs, and mark the range. A refusal has no effect.
//! 2. **Change the page tables**, at most [`CHANGE_GROUP`] entries in a hold.
//!    Protect and unmap also make every CPU forget the old translations.
//!    Protect first takes the lost access away in the whole range, and only then
//!    gives the new one, so no part of the range is writable while another is
//!    executable.
//! 3. **Finish**: give back the objects of an unmapped range, remove the mark,
//!    wake the calls that wait for the range, and end the waits for its words if
//!    the program can not read them any more.
//!
//! The caller may give up the CPU between two holds. Until the mark is gone,
//! every other call that touches the range waits. A change that has begun is
//! always finished: the thread that runs it looks at its mark only afterward.
//!
//! The registers of a device leave its driver with the same steps ([`withdraw`]),
//! but the kernel thread runs them, and nothing in them can fail.
//!
//! A program can touch a page of a marked range. [`wait_for_change`] decides
//! whether that fault is real.

use abi::memory::Permissions;
use abi::{AxiomError, user};
use mapping_table::{Afterward, Mapping, MappingTable, Placement, Refusal, Region, Span, Usage};
use object_arena::ObjectId;

use super::wait::{self, CallError, Event, Pause};
use super::word;
use super::{
    Object, ObjectArena, arena_error, drop_reference, insert_memory, release, release_mapped,
    with_objects,
};
use crate::arch::paging::{UserMapping, UserPage, UserRange, UserSource};
use crate::console;
use crate::memory::{self, MemoryError, Pages};
use crate::scheduler::{self, Block, ThreadSet};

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
const WINDOW: Span = match Span::new(user::WINDOW_START, user::WINDOW_END - user::WINDOW_START) {
    Some(window) => window,
    None => panic!("the user window is whole pages"),
};

/// The root of the page tables, and the ranges in use.
pub(crate) struct AddressSpace {
    root: u64,
    mappings: MappingTable<ObjectId>,
    /// Threads that wait for a page, or for the end of a change.
    waiters: ThreadSet,
    /// Threads that wait for a word, whoever can wake them. They are apart from
    /// the others, so a change elsewhere does not wake them.
    word_waiters: ThreadSet,
}

impl AddressSpace {
    pub(crate) const fn root(&self) -> u64 {
        self.root
    }

    pub(crate) const fn mappings(&self) -> &MappingTable<ObjectId> {
        &self.mappings
    }

    pub(crate) const fn waiters(&mut self) -> &mut ThreadSet {
        &mut self.waiters
    }

    pub(crate) const fn word_waiters(&self) -> ThreadSet {
        self.word_waiters
    }

    pub(super) const fn word_waiters_mut(&mut self) -> &mut ThreadSet {
        &mut self.word_waiters
    }

    /// How many threads are registered here.
    #[cfg(any(feature = "test-user-copy", feature = "thread-hooks"))]
    pub(crate) const fn waiting(&self) -> u32 {
        self.waiters.len() + self.word_waiters.len()
    }

    /// Wakes every thread that waits for a page or a change in this address
    /// space: a page arrived, or a mapping changed.
    pub(crate) fn wake(&mut self) {
        scheduler::wake(core::mem::take(&mut self.waiters));
    }

    /// Frees the page tables, and then gives back the mapped objects. Holds no
    /// lock (O3).
    pub(super) fn destroy(self) {
        if let Err(error) = memory::destroy_address_space(self.root) {
            // The page tables may still show the objects, so they stay.
            console::write_fmt(format_args!(
                "objects: address space teardown failed: {error:?}\n"
            ));
            return;
        }

        for object in self.mappings.into_objects() {
            release_mapped(object);
        }
    }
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

/// Creates an address space with no ranges. The caller owns its reference.
pub(crate) fn create() -> Result<ObjectId, AxiomError> {
    let root = memory::create_address_space()?;
    let space = AddressSpace {
        root,
        mappings: MappingTable::new(WINDOW),
        waiters: ThreadSet::EMPTY,
        word_waiters: ThreadSet::EMPTY,
    };

    with_objects(|arena, _| arena.insert(Object::AddressSpace(space)))
        .map_err(arena_error)
        .inspect_err(|_| {
            // It was never activated, so its teardown cannot fail.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "an address space that no thread used is never active"
            )]
            let _ = memory::destroy_address_space(root);
        })
}

fn space_mut(arena: &mut ObjectArena, id: ObjectId) -> Result<&mut AddressSpace, AxiomError> {
    arena
        .get_mut(id)
        .map_err(arena_error)?
        .as_address_space_mut()
}

/// Finds `length` bytes for `target`, which need not be free yet.
fn place(space: &AddressSpace, target: Target, length: u64) -> Result<Span, AxiomError> {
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
pub(crate) fn begin_map(
    arena: &mut ObjectArena,
    space: ObjectId,
    new: NewMapping,
) -> Result<Change, Refused> {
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
    let place_in = space_mut(arena, space)?;
    let span = place(place_in, target, length)?;
    place_in.mappings.check_map(span, placement)?;
    let root = place_in.root;

    arena.retain(mapping.object).map_err(arena_error)?;
    let page = user_page(mapping.permissions);
    let prepared = match page {
        Some(_) => memory::prepare_user_range(UserRange { root, span }),
        None => Ok(()),
    };
    if let Err(error) = prepared {
        // The caller's handle still holds the object.
        drop_reference(arena, mapping.object);
        return Err(AxiomError::from(error).into());
    }

    let region = Region {
        span,
        usage: Usage::Mapped(mapping),
    };
    space_mut(arena, space)?
        .mappings
        .begin_map(region, placement)?;
    Ok(Change {
        space,
        span,
        done: 0,
        pass: Pass::Give,
        kind: ChangeKind::Map { mapping, page },
    })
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
    let space = space_mut(arena, space)?;
    let span = place(space, target, length)?;
    space.mappings.reserve(span)?;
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
    let split = space_mut(arena, space)?.mappings.check_unmap(span)?;
    retain_split(arena, split)?;

    space_mut(arena, space)?.mappings.begin_unmap(span)?;
    Ok(Change {
        space,
        span,
        done: 0,
        pass: Pass::Take,
        kind: ChangeKind::Unmap(afterward),
    })
}

/// Prepares new `permissions`, which are mappable, for `span` in the address
/// space `space`, and marks it.
///
/// # Errors
///
/// `NotFound` if a page of the range is not mapped, or shows registers of a device
/// that is not running, `AccessDenied` for permissions above the maximum of a
/// mapping, and `OutOfMemory` for a missing frame or range.
pub(crate) fn begin_protect(
    arena: &mut ObjectArena,
    space: ObjectId,
    (span, permissions): (Span, Permissions),
) -> Result<Change, Refused> {
    check_registers_in(arena, space, span)?;
    let place_in = space_mut(arena, space)?;
    let split = place_in.mappings.check_protect(span, permissions)?;
    if user_page(permissions).is_some() {
        // A mapping that had no permissions may have no page tables yet.
        let root = place_in.root;
        memory::prepare_user_range(UserRange { root, span }).map_err(AxiomError::from)?;
    }
    retain_split(arena, split)?;

    let mappings = &mut space_mut(arena, space)?.mappings;
    mappings.begin_protect(span, permissions)?;
    let old = || {
        mappings
            .changing_mappings(span)
            .map(|(_, mapping)| mapping.permissions)
    };
    let gives = old().any(|old| !old.contains(permissions));
    let takes = old().any(|old| !permissions.contains(old));
    Ok(Change {
        space,
        span,
        done: 0,
        pass: if takes { Pass::Take } else { Pass::Give },
        kind: ChangeKind::Protect { permissions, gives },
    })
}

/// Checks that the devices whose registers `span` shows are running, also in a part
/// that is changing. So no new change can hold up a withdrawal.
fn check_registers_in(arena: &ObjectArena, space: ObjectId, span: Span) -> Result<(), AxiomError> {
    let space = arena.get(space).map_err(arena_error)?.as_address_space()?;
    let mut last = None;
    for mapping in space.mappings.mappings_in(span) {
        let object = arena.get(mapping.object).map_err(arena_error)?;
        // Many ranges in a row can show one device, and its state is the same.
        if let Some(registers) = object.as_memory()?.registers()
            && last.replace(registers.device) != Some(registers.device)
        {
            registers.check_running()?;
        }
    }
    Ok(())
}

/// Takes a reference for each new part of a mapping that a change splits.
fn retain_split(arena: &mut ObjectArena, split: [Option<ObjectId>; 2]) -> Result<(), AxiomError> {
    for object in split.into_iter().flatten() {
        // The mapping holds a reference, and a count of 32 bits has room for
        // every mapping there can be, so this cannot fail.
        arena.retain(object).map_err(arena_error)?;
    }
    Ok(())
}

/// The permissions in both sets. If both are mappable, so is the result.
fn common(first: Permissions, second: Permissions) -> Permissions {
    Permissions::from_bits(first.bits() & second.bits()).unwrap_or(Permissions::NONE)
}

/// How pages with `permissions`, which are mappable, are mapped. `None` if the
/// program cannot use them at all.
fn user_page(permissions: Permissions) -> Option<UserPage> {
    if permissions.contains(Permissions::EXECUTE) {
        Some(UserPage::Code)
    } else if permissions.contains(Permissions::WRITE) {
        Some(UserPage::Data)
    } else if permissions.contains(Permissions::READ) {
        Some(UserPage::ReadOnly)
    } else {
        None
    }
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

/// A prepared change of a marked range. The caller keeps the address space
/// alive and calls [`complete`](Self::complete).
#[must_use = "the range stays marked until the change is complete"]
#[derive(Debug)]
pub(crate) struct Change {
    space: ObjectId,
    span: Span,
    /// The pass that goes on, and the bytes from the start that it is done with.
    pass: Pass,
    done: u64,
    kind: ChangeKind,
}

impl Change {
    pub(crate) const fn span(&self) -> Span {
        self.span
    }

    /// Carries the change out. Runs `pause` between two holds of the lock. A
    /// mark on the thread does not end it.
    ///
    /// # Errors
    ///
    /// `InvalidHandle` if the address space is gone.
    pub(crate) fn complete(mut self, pause: impl Fn()) -> Result<(), AxiomError> {
        while let Some(part) = self.next_part() {
            self.change_entries(part)?;
            if self.next_part().is_some() {
                pause();
            }
        }

        if matches!(self.kind, ChangeKind::Unmap(_)) {
            while let Some(object) = self.take_object()? {
                release_mapped(object);
            }
        }

        with_objects(|arena, _| {
            let space = space_mut(arena, self.space)?;
            match self.kind {
                ChangeKind::Map { .. } => space.mappings.finish_map(self.span),
                ChangeKind::Protect { permissions, .. } => {
                    space.mappings.finish_protect(self.span, permissions);
                }
                ChangeKind::Unmap(afterward) => space.mappings.finish_unmap(self.span, afterward),
            }
            space.wake();

            if self.takes_reading() {
                word::end_in(arena, self.space, self.span);
            }
            Ok(())
        })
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

    fn change_entries(&mut self, part: Span) -> Result<(), AxiomError> {
        let changed = with_objects(|arena, _| -> Result<_, AxiomError> {
            let range = UserRange {
                root: space_mut(arena, self.space)?.root,
                span: part,
            };
            match self.kind {
                ChangeKind::Map {
                    mapping,
                    page: Some(page),
                } => {
                    let source = shown(
                        arena,
                        (mapping.object, mapping.offset + self.done),
                        part.length(),
                    )?;
                    Ok(memory::map_user_range(UserMapping {
                        range,
                        source,
                        kind: page,
                    }))
                }
                ChangeKind::Map { page: None, .. } => Ok(Ok(())),
                ChangeKind::Protect { permissions, .. } => {
                    let space = arena.get(self.space).map_err(arena_error)?;
                    let mappings = space.as_address_space()?.mappings();
                    for (span, mapping) in mappings.changing_mappings(part) {
                        let part = ProtectPart {
                            range: UserRange { span, ..range },
                            pass: self.pass,
                            permissions,
                        };
                        if let Err(error) = protect_part(arena, part, &mapping)? {
                            return Ok(Err(error));
                        }
                    }
                    Ok(Ok(()))
                }
                ChangeKind::Unmap(_) => Ok(memory::unmap_user_range(range)),
            }
        })?;
        if let Err(error) = changed {
            entries_differ(error);
        }

        self.done += part.length();
        let is_protect = matches!(self.kind, ChangeKind::Protect { .. });
        if is_protect && self.pass == Pass::Take && self.done == self.span.length() {
            self.pass = Pass::Give;
            self.done = 0;
        }
        Ok(())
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
    range: UserRange,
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
) -> Result<Result<(), MemoryError>, AxiomError> {
    let ProtectPart {
        range,
        pass,
        permissions,
    } = part;
    let old = mapping.permissions;
    let kept = user_page(common(old, permissions));
    if pass == Pass::Take {
        return Ok(match (user_page(old), kept) {
            (None, _) => Ok(()),
            (Some(_), None) => memory::unmap_user_range(range),
            (Some(_), Some(kind)) => memory::take_user_access(range, kind),
        });
    }

    let Some(kind) = user_page(permissions) else {
        return Ok(Ok(()));
    };
    let new = UserMapping {
        range,
        source: shown(arena, (mapping.object, mapping.offset), range.span.length())?,
        kind,
    };
    Ok(match kept {
        None => memory::map_user_range(new),
        Some(_) => memory::give_user_access(new),
    })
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
#[derive(Clone, Copy, Debug)]
pub(crate) struct Withdrawn {
    span: Span,
    done: u64,
}

/// What a step of [`withdraw`] leaves to do.
#[derive(Clone, Copy, Debug)]
pub(crate) enum WithdrawalStep {
    /// The next step goes on with this range, or looks for one.
    Next(Option<Withdrawn>),
    /// No page shows the registers any more.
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
/// `InvalidHandle` if the address space is gone, and with it the mappings.
pub(super) fn withdraw(
    arena: &mut ObjectArena,
    (space, device): (ObjectId, ObjectId),
    current: Option<Withdrawn>,
) -> Result<WithdrawalStep, AxiomError> {
    let Withdrawn { span, done } = match current {
        Some(current) => current,
        None => match next_registers(arena, space, device)? {
            Registers::None => return Ok(WithdrawalStep::Done),
            Registers::Changing => return Ok(WithdrawalStep::Next(None)),
            Registers::At(span) => {
                let begun = space_mut(arena, space)?.mappings.begin_unmap(span);
                if let Err(refusal) = begun {
                    panic!("a whole range that no change has cannot be taken (D12): {refusal:?}");
                }
                Withdrawn { span, done: 0 }
            }
        },
    };

    let root = space_mut(arena, space)?.root;
    let length = next_group(span.length() - done);
    if let Some(part) = Span::new(span.start() + done, length)
        && let Err(error) = memory::unmap_user_range(UserRange { root, span: part })
    {
        entries_differ(error);
    }
    let done = done + length;
    if done < span.length() {
        return Ok(WithdrawalStep::Next(Some(Withdrawn { span, done })));
    }

    let place_in = space_mut(arena, space)?;
    let object = place_in.mappings.take_object(span);
    place_in.mappings.finish_unmap(span, Afterward::Reserved);
    // No thread waits for a word there, because a register is none (D12).
    place_in.wake();
    if let Some(object) = object {
        // An object with registers holds nothing, so there is no more to destroy.
        drop_reference(arena, object);
    }
    Ok(WithdrawalStep::Next(None))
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

/// What a page fault of a program means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The program goes on at the same instruction, unless its thread is marked.
    Retry,
    /// The program may not use the page so.
    Real,
}

/// Decides about a fault of the running thread, which needed `access` at
/// `address`.
///
/// If an unfinished change covers the address, the permissions after that
/// change decide at once. If they allow the access, the thread waits for the
/// end of that change, and of no later one, and then tries again. So a later
/// change can hide no fault.
///
/// On one CPU no change can end between the fault and the first hold, because
/// kernel code is not preempted (S1). With several CPUs it can, and then the
/// absence of a change does not make the fault real (ADR 0059).
pub(crate) fn wait_for_change(process: ObjectId, (address, access): (u64, Permissions)) -> Fault {
    let mut awaited = None;
    let outcome = wait::until(|arena, wait| {
        let id = crate::process::address_space_id(arena, process)?;
        let change = space_mut(arena, id)?.mappings.change_at(address);
        if let Some(awaited) = awaited
            && change.map(|change| change.id) != Some(awaited)
        {
            return Ok(Fault::Retry);
        }
        let Some(change) = change.filter(|change| change.permissions.contains(access)) else {
            return Ok(Fault::Real);
        };

        awaited = Some(change.id);
        wait.register(arena, (id, Event::Page));
        Err(Pause::Park(Block::Page))
    });
    match outcome {
        Ok(fault) => fault,
        // The thread stops on its way back, before it touches the page again.
        Err(CallError::Ended) => Fault::Retry,
        // A live thread keeps its process and address space, and a wait for a
        // change is never refused and has no deadline.
        Err(CallError::Failed(error)) => {
            panic!("a running thread has no address space to look at (O1): {error:?}")
        }
    }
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

    let begun = with_objects(|arena, _| begin_map(arena, space, new));
    let mapped = match begun {
        Ok(change) => change.complete(|| ()),
        Err(refused) => Err(refused.into_error()),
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
