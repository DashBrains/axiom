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
//! 3. **Finish**: give back the objects of an unmapped range, remove the mark,
//!    and wake the calls that wait for the range.
//!
//! The caller may give up the CPU between two holds. Until the mark is gone,
//! every other call that touches the range waits. Everything a change needs is
//! in the table and in the page tables. If the process ends in between, the
//! teardown of the address space finds it there.

use abi::memory::Permissions;
use abi::{AxiomError, user};
use mapping_table::{Afterward, Mapping, MappingTable, Placement, Refusal, Region, Span, Usage};
use object_arena::ObjectId;

use super::{
    Object, ObjectArena, arena_error, drop_reference, insert_memory, release, with_objects,
};
use crate::arch::paging::{UserMapping, UserPage, UserRange};
use crate::memory::{self, MemoryError, Pages};
use crate::{console, scheduler};

/// Page-table entries that a change writes in one hold of the lock.
pub(crate) const CHANGE_GROUP: u64 = 512;

/// The addresses a process can use.
const WINDOW: Span = match Span::new(user::WINDOW_START, user::WINDOW_END - user::WINDOW_START) {
    Some(window) => window,
    None => panic!("the user window is whole pages"),
};

/// The root of the page tables, and the ranges in use.
pub(crate) struct AddressSpace {
    root: u64,
    mappings: MappingTable<ObjectId>,
}

impl AddressSpace {
    pub(crate) const fn root(&self) -> u64 {
        self.root
    }

    pub(crate) const fn mappings(&self) -> &MappingTable<ObjectId> {
        &self.mappings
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
            // A memory object holds no other object, so this goes no deeper.
            release(&[object]);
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
/// `InvalidArgument` for a range outside the object or the address space,
/// `AlreadyExists` if the range touches a mapping, or a reservation that the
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
    if object.as_memory()?.frames(mapping.offset, length).is_none() {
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
        kind: ChangeKind::Unmap(afterward),
    })
}

/// Prepares new `permissions`, which are mappable, for `span` in the address
/// space `space`, and marks it.
///
/// # Errors
///
/// `NotFound` if a page of the range is not mapped, `AccessDenied` for
/// permissions above the maximum of a mapping, and `OutOfMemory` for a missing
/// frame or range.
pub(crate) fn begin_protect(
    arena: &mut ObjectArena,
    space: ObjectId,
    (span, permissions): (Span, Permissions),
) -> Result<Change, Refused> {
    let place_in = space_mut(arena, space)?;
    let split = place_in.mappings.check_protect(span, permissions)?;
    let page = user_page(permissions);
    if page.is_some() {
        // A mapping that had no permissions may have no page tables yet.
        let root = place_in.root;
        memory::prepare_user_range(UserRange { root, span }).map_err(AxiomError::from)?;
    }
    retain_split(arena, split)?;

    space_mut(arena, space)?
        .mappings
        .begin_protect(span, permissions)?;
    Ok(Change {
        space,
        span,
        done: 0,
        kind: ChangeKind::Protect { permissions, page },
    })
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
        page: Option<UserPage>,
    },
    Unmap(Afterward),
}

/// A prepared change of a marked range. The caller keeps the address space
/// alive and calls [`complete`](Self::complete).
#[must_use = "the range stays marked until the change is complete"]
#[derive(Debug)]
pub(crate) struct Change {
    space: ObjectId,
    span: Span,
    /// Bytes from the start whose page-table entries have changed.
    done: u64,
    kind: ChangeKind,
}

impl Change {
    pub(crate) const fn span(&self) -> Span {
        self.span
    }

    /// Carries the change out. Runs `pause` between two holds of the lock.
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
                release(&[object]);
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
            scheduler::wake_page_waiters(space.root);
            Ok(())
        })
    }

    /// The pages whose entries change in the next hold.
    fn next_part(&self) -> Option<Span> {
        if matches!(self.kind, ChangeKind::Map { page: None, .. }) {
            return None;
        }

        let left = self.span.length() - self.done;
        Span::new(
            self.span.start() + self.done,
            left.min(CHANGE_GROUP * user::PAGE_SIZE),
        )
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
                    let object = arena.get(mapping.object).map_err(arena_error)?;
                    let frames = object
                        .as_memory()?
                        .frames(mapping.offset + self.done, part.length())
                        .unwrap_or_default();
                    Ok(memory::map_user_range(UserMapping {
                        range,
                        frames,
                        kind: page,
                    }))
                }
                ChangeKind::Map { page: None, .. } => Ok(Ok(())),
                ChangeKind::Protect { page, .. } => {
                    let space = arena.get(self.space).map_err(arena_error)?;
                    let mappings = space.as_address_space()?.mappings();
                    for (span, mapping) in mappings.changing_mappings(part) {
                        let range = UserRange { span, ..range };
                        if let Err(error) = protect_part(arena, (range, page), &mapping)? {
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

/// Changes the page-table entries of `range`, which shows `mapping` with its
/// old permissions, so that they allow what `page` does.
fn protect_part(
    arena: &ObjectArena,
    (range, page): (UserRange, Option<UserPage>),
    mapping: &Mapping<ObjectId>,
) -> Result<Result<(), MemoryError>, AxiomError> {
    let object = arena.get(mapping.object).map_err(arena_error)?;
    let frames = object
        .as_memory()?
        .frames(mapping.offset, range.span.length())
        .unwrap_or_default();

    Ok(match (user_page(mapping.permissions), page) {
        (None, None) => Ok(()),
        (Some(_), None) => memory::unmap_user_range(range),
        (None, Some(kind)) => memory::map_user_range(UserMapping {
            range,
            frames,
            kind,
        }),
        (Some(_), Some(kind)) => memory::protect_user_range(UserMapping {
            range,
            frames,
            kind,
        }),
    })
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
