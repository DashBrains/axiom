//! Memory objects, and the mappings of an address space
//! (ADR 0045). The calls are provisional, so only a program built for this
//! ABI version reaches them.
//!
//! Each validates in the usual order (U6), and a refused call has no effect.
//! A call that touches a range in an unfinished change waits, as for an absent
//! page.

use abi::memory::{
    AddressSpaceInfo, MAP_IN_RESERVED, MapRequest, MemoryInfo, OBJECT_RIGHTS, Permissions,
    RegionInfo, SPACE_RIGHTS, STATE_FREE, STATE_MAPPED, STATE_RESERVED, UNMAP_TO_RESERVED,
};
use abi::{AxiomError, Handle, ObjectKind, Rights, user};
use handle_table::Access;
use mapping_table::{Afterward, Mapping, Placement, Region, Span, Usage};
use object_arena::ObjectId;

use super::user_memory::{
    Read, Record, Round, Stop, UserBuffer, UserMemory, Write, complete, copy_in,
};
use super::{user_handle, with_own_handles};
use crate::memory::{self, Pages, PlanAdvance, TablePlan};
use crate::objects::address_space::{self, NewMapping, Refused, Target};
use crate::objects::wait::{CallError, NEVER};
use crate::objects::{self, Object, arena_error, undo_insert};
use crate::scheduler;

const fn space_with(rights: Rights) -> Access {
    Access::new(ObjectKind::AddressSpace, rights)
}

const fn object_with(rights: Rights) -> Access {
    Access::new(ObjectKind::MemoryRegion, rights)
}

/// Ends the round for a refused change or query.
pub(super) fn refused(refused: Refused, memory: &UserMemory<'_>, space: ObjectId) -> Stop {
    match refused {
        Refused::Changing => memory.wait_for_change(space),
        Refused::Failed(error) => error.into(),
    }
}

/// Gives up the CPU between two groups of a change, with no lock held.
fn between_groups() {
    #[cfg(feature = "test-delegate-spawn")]
    crate::tests::delegate_spawn::between_map_groups();
    scheduler::yield_now();
    #[cfg(feature = "thread-hooks")]
    crate::tests::hooks::between_groups();
}

/// Finishes a multi-hold table preflight outside `OBJECTS`.
fn finish_plan(plan: &mut Option<TablePlan>) -> Result<(), CallError> {
    let Some(running) = plan.as_mut() else {
        return Ok(());
    };
    loop {
        #[cfg(feature = "test-mem-negative")]
        crate::tests::mem_negative::between_plan_groups();
        between_groups();
        if scheduler::is_marked() {
            return Err(CallError::Ended);
        }
        match memory::advance_table_plan(running).map_err(AxiomError::from)? {
            PlanAdvance::Continue => {}
            PlanAdvance::Done => return Ok(()),
            PlanAdvance::Stale => {
                *plan = None;
                return Ok(());
            }
        }
    }
}

/// `memory_create(size, rights, flags)`: a new object of cleared pages, all of
/// them committed.
///
/// The pages are cleared in groups. Between two groups the thread gives up the
/// CPU. If it is marked there, it frees the pages on its way out.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn create(
    caller: ObjectId,
    size: u64,
    rights: u64,
    flags: u64,
) -> Result<u64, CallError> {
    if size == 0 || !size.is_multiple_of(user::PAGE_SIZE) {
        return Err(AxiomError::InvalidArgument.into());
    }
    let rights = u16::try_from(rights)
        .ok()
        .and_then(Rights::from_bits)
        .filter(|rights| OBJECT_RIGHTS.contains(*rights))
        .ok_or(AxiomError::InvalidArgument)?;
    if flags != 0 {
        return Err(AxiomError::InvalidArgument.into());
    }
    // Checked again below. Refusing now saves the work.
    let job = with_own_handles(caller, |arena, handles| {
        if !arena.has_free_slot() {
            return Err(AxiomError::OutOfMemory);
        }
        handles.check_room(1)?;
        Ok(handles.job())
    })?;

    let count = size / user::PAGE_SIZE;
    let mut pages = match Pages::promise_in(job, count) {
        Ok(pages) => pages,
        Err(memory::MemoryError::OutOfFrames)
            if crate::process::usermode::drain_spare_stacks() != 0 =>
        {
            Pages::promise_in(job, count).map_err(AxiomError::from)?
        }
        Err(error) => return Err(AxiomError::from(error).into()),
    };
    while !pages.supply().map_err(AxiomError::from)? {
        #[cfg(feature = "test-threads")]
        crate::tests::hooks::between_creates();
        scheduler::yield_now();
        if scheduler::is_marked() {
            return Err(CallError::Ended);
        }
    }

    let mut pages = Some(pages);
    let handle = with_own_handles(caller, |arena, handles| {
        if !arena.has_free_slot() {
            return Err(AxiomError::OutOfMemory);
        }
        handles.check_room(1)?;
        arena.ensure_slots(1, |arena| handles.ensure(arena, 1))?;
        let object = objects::insert_memory(arena, &mut pages)?;
        Ok(handles
            .insert(object_with(rights), object)
            .unwrap_or_else(|_| panic!("the checked memory handle slot is free")))
    })?;
    Ok(u64::from(handle.to_raw()))
}

/// `memory_info(object, pointer)`.
pub(super) fn info(caller: ObjectId, object: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(object)?;
    with_own_handles(caller, |_, handles| {
        handles.get(handle, object_with(Rights::READ))
    })?;
    let destination = UserBuffer::<Write>::new(pointer, MemoryInfo::SIZE as u64)?;

    complete(caller, |round| {
        let id = round.handles.get(handle, object_with(Rights::READ))?;
        let destination = round.memory.check(round.arena, &destination)?;
        let object = round.arena.get(id).map_err(arena_error)?;
        let object = object.as_memory()?;
        let info = MemoryInfo {
            size: object.size(),
            committed: object.committed(),
            kind: object.kind(),
            cache_mode: object.cache_mode(),
            flags: 0,
            reserved: 0,
        };
        let present = round.memory.ready()?;

        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}

/// `address_space_self()`: a handle to the caller's address space. It can be
/// neither copied nor sent.
pub(super) fn own_space(caller: ObjectId) -> Result<u64, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        let space = super::caller_identity(arena, caller)?.space;
        handles.ensure(arena, 1)?;
        let handle = handles.insert(space_with(SPACE_RIGHTS), space)?;
        if let Err(error) = arena.retain(space) {
            undo_insert(handles, handle);
            return Err(arena_error(error));
        }
        Ok(u64::from(handle.to_raw()))
    })
}

/// `address_space_info(space, pointer)`.
pub(super) fn space_info(caller: ObjectId, space: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    limits(caller, handle, Rights::READ)?;
    let destination = UserBuffer::<Write>::new(pointer, AddressSpaceInfo::SIZE as u64)?;

    complete(caller, |round| {
        let id = round.handles.get(handle, space_with(Rights::READ))?;
        let destination = round.memory.check(round.arena, &destination)?;
        let space = round.arena.get(id).map_err(arena_error)?;
        let info = {
            let space = space.as_address_space()?;
            let mappings = space.mappings();
            AddressSpaceInfo {
                lowest: mappings.limits().start(),
                end: mappings.limits().end(),
                mapped: mappings.mapped_bytes(),
                page_size: PAGE_SIZE,
                reserved: 0,
            }
        };
        let present = round.memory.ready()?;

        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}

/// The page size as the record holds it.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a page is 4 KiB, which fits 32 bits"
)]
const PAGE_SIZE: u32 = user::PAGE_SIZE as u32;

/// Checks the caller's handle to an address space, before the numbers among
/// the arguments. Returns the addresses the space can use.
fn limits(caller: ObjectId, handle: Handle, rights: Rights) -> Result<Span, AxiomError> {
    with_own_handles(caller, |arena, handles| {
        let id = handles.get(handle, space_with(rights))?;
        let Object::AddressSpace(space) = arena.get(id).map_err(arena_error)? else {
            return Err(AxiomError::WrongKind);
        };
        Ok(space.limits())
    })
}

/// Checks the numbers that name a range: `address`, 0 for the kernel to
/// choose, and `length`.
fn target(
    (address, length): (u64, u64),
    placement: Placement,
    limits: Span,
) -> Result<Target, AxiomError> {
    if address == 0 {
        // Any start will do to check the length.
        Span::new(0, length).ok_or(AxiomError::InvalidArgument)?;
        return Ok(Target::Anywhere);
    }

    Span::new(address, length)
        .filter(|span| limits.contains(*span))
        .map(|_| Target::At(address, placement))
        .ok_or(AxiomError::InvalidArgument)
}

/// The values of a `MapRequest`, checked in the order of ADR 0045 up to the
/// object handle.
struct Request {
    target: Target,
    length: u64,
    offset: u64,
    permissions: Permissions,
    maximum: Permissions,
}

impl Request {
    fn new(request: &MapRequest, limits: Span) -> Result<Self, AxiomError> {
        let MapRequest {
            object: _,
            offset,
            length,
            address,
            permissions,
            maximum,
            flags,
            reserved,
        } = *request;
        let placement = match flags {
            0 => Placement::InFree,
            MAP_IN_RESERVED if address != 0 => Placement::InReserved,
            _ => return Err(AxiomError::InvalidArgument),
        };
        let target = target((address, length), placement, limits)?;
        Span::new(offset, length).ok_or(AxiomError::InvalidArgument)?;
        let (Some(permissions), Some(maximum), 0) = (
            Permissions::from_bits(permissions),
            Permissions::from_bits(maximum),
            reserved,
        ) else {
            return Err(AxiomError::InvalidArgument);
        };
        if !permissions.is_mappable() || !maximum.is_maximum() {
            return Err(AxiomError::InvalidArgument);
        }
        if !maximum.contains(permissions) {
            return Err(AxiomError::AccessDenied);
        }

        Ok(Self {
            target,
            length,
            offset,
            permissions,
            maximum,
        })
    }
}

#[inline(never)]
fn read_map_request(
    caller: ObjectId,
    (handle, writer, limits): (Handle, Access, Span),
    pointer: u64,
) -> Result<(Request, Handle), CallError> {
    let source = UserBuffer::<Read>::new(pointer, MapRequest::SIZE as u64)?;
    let mut bytes = [0u8; MapRequest::SIZE];
    let record = Record {
        source,
        destination: &mut bytes,
        deadline: NEVER,
    };
    copy_in(caller, record, |handles| {
        handles.get(handle, writer).map(|_| ())
    })?;
    let record = MapRequest::decode(&bytes);
    let request = Request::new(&record, limits)?;
    let object = user_handle(record.object)?;
    Ok((request, object))
}

/// `address_space_map(space, request)`. Returns the address.
pub(super) fn map(caller: ObjectId, space: u64, pointer: u64) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    let writer = space_with(Rights::WRITE);
    let limits = limits(caller, handle, Rights::WRITE)?;
    let (request, object) = read_map_request(caller, (handle, writer, limits), pointer)?;

    let mut plan = None;
    let mut change = None;
    loop {
        let ready = complete(caller, |round| {
            let Round {
                arena,
                handles,
                memory,
                ..
            } = round;
            let space = handles.get(handle, writer)?;
            let new = NewMapping {
                target: request.target,
                length: request.length,
                mapping: Mapping {
                    object: handles.get(object, object_with(request.maximum.rights()))?,
                    offset: request.offset,
                    permissions: request.permissions,
                    maximum: request.maximum,
                },
            };
            address_space::begin_map_with_plan(arena, space, (new, &mut plan, &mut change))
                .map_err(|error| refused(error, memory, space))
        })?;
        if ready {
            break;
        }
        finish_plan(&mut plan)?;
    }

    let change = change.unwrap_or_else(|| panic!("ready begin_map must populate its change"));
    let start = change.span().start();
    change.complete(between_groups)?;
    Ok(start)
}

/// `address_space_reserve(space, address, length)`. Returns the address.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn reserve(
    caller: ObjectId,
    space: u64,
    address: u64,
    length: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    let limits = limits(caller, handle, Rights::WRITE)?;
    let target = target((address, length), Placement::InFree, limits)?;

    complete(caller, |round| {
        let space = round.handles.get(handle, space_with(Rights::WRITE))?;
        address_space::reserve(round.arena, space, (target, length))
            .map(Span::start)
            .map_err(|error| refused(error, &round.memory, space))
    })
}

/// `address_space_unmap(space, address, length, flags)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn unmap(
    caller: ObjectId,
    space: u64,
    address: u64,
    length: u64,
    flags: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    let limits = limits(caller, handle, Rights::WRITE)?;
    let span = Span::new(address, length)
        .filter(|span| limits.contains(*span))
        .ok_or(AxiomError::InvalidArgument)?;
    let afterward = if flags == 0 {
        Afterward::Free
    } else if flags == u64::from(UNMAP_TO_RESERVED) {
        Afterward::Reserved
    } else {
        return Err(AxiomError::InvalidArgument.into());
    };

    let change = complete(caller, |round| {
        let space = round.handles.get(handle, space_with(Rights::WRITE))?;
        address_space::begin_unmap(round.arena, space, (span, afterward))
            .map_err(|error| refused(error, &round.memory, space))
    })?;

    change.complete(between_groups)?;
    Ok(0)
}

/// `address_space_protect(space, address, length, permissions)`.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn protect(
    caller: ObjectId,
    space: u64,
    address: u64,
    length: u64,
    permissions: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    let limits = limits(caller, handle, Rights::WRITE)?;
    let span = Span::new(address, length)
        .filter(|span| limits.contains(*span))
        .ok_or(AxiomError::InvalidArgument)?;
    let permissions = u32::try_from(permissions)
        .ok()
        .and_then(Permissions::from_bits)
        .filter(|permissions| permissions.is_mappable())
        .ok_or(AxiomError::InvalidArgument)?;

    let mut plan = None;
    let change = loop {
        let outcome = complete(caller, |round| {
            let space = round.handles.get(handle, space_with(Rights::WRITE))?;
            address_space::begin_protect_with_plan(
                round.arena,
                space,
                (span, permissions, &mut plan),
            )
            .map_err(|error| refused(error, &round.memory, space))
        })?;
        match outcome {
            Some(change) => break change,
            None => finish_plan(&mut plan)?,
        }
    };

    change.complete(between_groups)?;
    Ok(0)
}

/// `address_space_query(space, address, pointer)`: the whole range around any
/// address.
#[expect(
    clippy::too_many_arguments,
    reason = "the syscall's register arguments and the caller"
)]
pub(super) fn query(
    caller: ObjectId,
    space: u64,
    address: u64,
    pointer: u64,
) -> Result<u64, CallError> {
    let handle = user_handle(space)?;
    let limits = limits(caller, handle, Rights::READ)?;
    if address < limits.start() || address >= limits.end() {
        return Err(AxiomError::InvalidArgument.into());
    }
    let destination = UserBuffer::<Write>::new(pointer, RegionInfo::SIZE as u64)?;

    complete(caller, |round| {
        let id = round.handles.get(handle, space_with(Rights::READ))?;
        let destination = round.memory.check(round.arena, &destination)?;
        let space = round.arena.get(id).map_err(arena_error)?;
        let region = space
            .as_address_space()?
            .mappings()
            .region(address)
            .map_err(|error| refused(error.into(), &round.memory, id))?;
        let (kind, cache_mode) = match region.usage {
            Usage::Mapped(mapping) => {
                let object = round.arena.get(mapping.object).map_err(arena_error)?;
                let object = object.as_memory()?;
                (object.kind(), object.cache_mode())
            }
            Usage::Free | Usage::Reserved => (0, 0),
        };
        let present = round.memory.ready()?;

        let info = RegionInfo {
            kind,
            cache_mode,
            ..region_info(region)
        };
        destination.write_from(&present, &info.encode())?;
        Ok(0)
    })
}

/// The record of `region`, without the kind and the cache mode, which the object
/// knows.
fn region_info(region: Region<ObjectId>) -> RegionInfo {
    let range = RegionInfo {
        start: region.span.start(),
        length: region.span.length(),
        ..RegionInfo::default()
    };
    match region.usage {
        Usage::Free => RegionInfo {
            state: STATE_FREE,
            ..range
        },
        Usage::Reserved => RegionInfo {
            state: STATE_RESERVED,
            ..range
        },
        Usage::Mapped(mapping) => RegionInfo {
            offset: mapping.offset,
            state: STATE_MAPPED,
            permissions: mapping.permissions.bits(),
            maximum: mapping.maximum.bits(),
            ..range
        },
    }
}
