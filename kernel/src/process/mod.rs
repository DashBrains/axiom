//! User processes: `spawn`, `wait`, and `close`, with the kernel or a user
//! process as parent.
//!
//! A process owns one address space, its threads, and a private handle table
//! that starts with what its parent delegated into it. A user parent reaches
//! this through the `spawn` and `wait` syscalls (`syscall::process`); the
//! handle it gets back holds only READ and cannot be passed on, so closing
//! it (or the parent's destruction) kills the child. `start` hands its first
//! thread to the scheduler, and the program can make more ([`create_thread`]).
//! The threads of a process are equal: the first one can leave before the
//! others. `try_wait` looks for the end without blocking, for kernel
//! tasks that must stay responsive; `wait` lets user threads run until the
//! child ends.
//!
//! [`end`] is the only way in which a process ends: it stores the reason and
//! marks the threads. Once the last of them has stopped, `objects::reaper` gives
//! back the handles and the memory. Then the process is settled, and those who wait
//! get its exit ([`ended`]), which stays until the last process handle is closed.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use abi::conditions::Conditions;
use abi::memory::Permissions;
use abi::process::{
    CREATED_PROCESS_RIGHTS, CREATED_SPACE_RIGHTS, ExitInfo, ExitStatus, MAX_ARGS, MAX_GRANTS, Name,
    OUTLIVE_HANDLES, PROCESS_RIGHTS, ProcessCreated, ProcessRequest,
};
use abi::version::{self, Version};
use abi::{AxiomError, Handle, ObjectKind, Rights};
use elf_check::LoadPlan;
use handle_table::Access;
use mapping_table::Span;
use object_arena::ObjectId;
use wait_set::Watchers;

use crate::arch::user::{UserEntry, UserFault};
use crate::ipc;
use crate::ipc::calls::allocate_one;
use crate::memory::heap;
use crate::objects::address_space::{self, SpaceState};
use crate::objects::jobs::{Charge, IpcPayer, JobId, Record, Staged};
use crate::objects::page_fault::{self, Fault};
use crate::objects::reaper::{self, Teardown};
use crate::objects::{
    self, HandleRef, HandleState, MEMBER_CHUNK, MemberIndex, Object, ObjectArena, PROCESS_BYTES,
    Process, ProcessHandles, ProcessLocal, ProcessState, Thread, ThreadLife, arena_error,
    conditions, drop_reference,
};
use crate::scheduler::{self, NewThread, ThreadEnd, ThreadPlace, WaitList};
use loader::LoadError;
use start::Start;

pub(crate) mod loader;
pub(crate) mod services;
#[cfg(feature = "qemu-test")]
pub(crate) mod stack_room;
mod start;
pub(crate) mod usermode;

/// How a user program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserReturn {
    /// The program called `exit(code)`.
    Exited(u64),
    /// The program faulted and was terminated.
    Fault(UserFault),
    Ended,
    /// A foreign process whose fault port closed or serving process ended.
    FaultPortClosed,
}

impl UserReturn {
    /// The ABI record `wait` reports.
    pub(crate) const fn status(self) -> ExitStatus {
        match self {
            Self::Exited(code) => ExitStatus::Exited(code),
            Self::Fault(fault) => fault.wait_status(),
            Self::Ended | Self::FaultPortClosed => ExitStatus::ENDED,
        }
    }
    pub(crate) fn exit_info(self) -> ExitInfo {
        match self {
            Self::Exited(code) => ExitInfo::Exited(code),
            Self::Fault(fault) => ExitInfo::Faulted(fault.exit_fault()),
            Self::Ended => ExitInfo::Ended,
            Self::FaultPortClosed => ExitInfo::FaultPortClosed,
        }
    }
}

/// Programs started directly by the kernel that receive permission to create
/// foreign processes until jobs exist (ADR 0050).
const ALLOWED_FOREIGN_PROGRAMS: &[&str] = &[
    #[cfg(any(
        feature = "test-smp-ipc",
        feature = "test-tickets",
        feature = "test-tickets-negative",
        feature = "test-tickets-stop"
    ))]
    "foreign-service",
    #[cfg(any(feature = "test-tickets", feature = "test-tickets-negative"))]
    "foreign-launcher",
    #[cfg(feature = "test-linux-probe")]
    "linux-server",
    #[cfg(any(
        feature = "test-linux-applets",
        feature = "test-linux-startup",
        feature = "test-linux-io",
        feature = "linux-cost-hooks"
    ))]
    "linux-fixture-server",
    #[cfg(any(
        feature = "test-linux-probe",
        feature = "test-linux-applets",
        feature = "test-linux-startup",
        feature = "test-linux-io",
        feature = "test-performance",
        feature = "linux-cost-hooks"
    ))]
    "linux-launcher",
];

fn allows_foreign_processes(name: &str) -> bool {
    ALLOWED_FOREIGN_PROGRAMS.contains(&name)
}

/// Rights on the kernel's handle to a spawned process: what a parent gets,
/// plus ADMIN to configure the process and delegate into it.
const KERNEL_PROCESS_RIGHTS: Rights = PROCESS_RIGHTS.union(Rights::ADMIN);
/// Rights on a kernel handle to a process's thread.
#[cfg(feature = "qemu-test")]
const THREAD_RIGHTS: Rights = Rights::READ;

/// What to load into a new process.
#[derive(Clone, Copy)]
pub(crate) enum ProgramImage<'a> {
    /// A static ELF, validated before anything is allocated (U11).
    Elf(&'a [u8]),
    /// The embedded test programs (test kernels only).
    #[cfg(feature = "qemu-test")]
    Embedded,
}

/// A program image that passed validation, so mapping it cannot be refused
/// for its contents.
#[cfg_attr(
    feature = "qemu-test",
    expect(
        clippy::large_enum_variant,
        reason = "a short-lived stack value; the small variant exists only in test kernels"
    )
)]
enum ValidatedImage<'a> {
    Elf {
        bytes: &'a [u8],
        plan: LoadPlan,
    },
    #[cfg(feature = "qemu-test")]
    Embedded,
}

impl<'a> ValidatedImage<'a> {
    #[inline(never)]
    fn validate_into(image: ProgramImage<'a>, out: &mut Option<Self>) -> Result<(), LoadError> {
        match image {
            ProgramImage::Elf(bytes) => {
                let plan = loader::check(bytes)?;
                *out = Some(Self::Elf { bytes, plan });
                Ok(())
            }
            #[cfg(feature = "qemu-test")]
            ProgramImage::Embedded => {
                *out = Some(Self::Embedded);
                Ok(())
            }
        }
    }

    /// Maps the program into the address space `space` and returns its entry
    /// point.
    fn map(&self, space: ObjectId) -> Result<u64, LoadError> {
        match self {
            Self::Elf { bytes, plan } => {
                loader::map_segments(space, bytes, plan)?;
                Ok(plan.entry)
            }
            #[cfg(feature = "qemu-test")]
            Self::Embedded => Ok(usermode::map_embedded(space)?),
        }
    }

    /// The ABI version the program was built for. A program without a note is
    /// a 1.0 program, and so are the embedded test programs.
    fn version(&self) -> Version {
        match self {
            Self::Elf { plan, .. } => plan.abi_note.unwrap_or(version::LEGACY),
            #[cfg(feature = "qemu-test")]
            Self::Embedded => version::LEGACY,
        }
    }
}

/// Where a new process's grants come from: the kernel's own table, or the
/// handle table of the user process calling `spawn`.
#[derive(Clone, Copy)]
pub(crate) enum GrantSource {
    Kernel,
    /// Kernel grants with one existing reader moved into a boot service.
    BootService {
        reader: Handle,
    },
    #[cfg(feature = "test-jobs-root")]
    KernelInJob(JobId),
    Process(ObjectId),
}

/// What `create` builds a process from.
pub(crate) struct NewProcess<'a> {
    pub image: ProgramImage<'a>,
    pub name: Name,
    /// Argument bytes for the program.
    pub args: &'a [u8],
    pub source: GrantSource,
    /// Handles to delegate from `source`, each with the rights to grant.
    pub grants: &'a [(Handle, Rights)],
}

/// What is created before the process object owns it; given back on drop
/// unless disarmed. Dropped without the `OBJECTS` lock.
struct Partial {
    handles: Option<ProcessHandles>,
    space: Option<ObjectId>,
    kernel_stack: Option<(usermode::AllocatedStack, objects::jobs::Reservation)>,
    scheduler_slot: Option<(ThreadPlace, objects::jobs::Reservation)>,
}

impl Drop for Partial {
    fn drop(&mut self) {
        if let Some(space) = self.space.take() {
            objects::release(&[space]);
        }
        if let Some((place, reserved)) = self.scheduler_slot.take() {
            objects::with_objects(|arena, _| arena.cancel_scheduler_slot(place, reserved));
        }
        if let Some((alloc, reserved)) = self.kernel_stack.take() {
            objects::with_objects(|arena, _| arena.cancel_kernel_stack(alloc.slot, reserved));
        }
        if let Some(handles) = self.handles.take() {
            objects::with_objects(|arena, _| handles.discard(arena));
        }
    }
}

/// Creates a process from `image`, delegating each `(handle, rights)` grant
/// from the kernel's table into its handle table (the source handle needs
/// `DUPLICATE` and every granted right; H4), and returns the kernel's handle
/// to it. The program finds each handle by its place in `grants`. The process
/// does not run until `start` (or `wait`).
#[cfg(feature = "qemu-test")]
pub(crate) fn spawn(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
) -> Result<Handle, LoadError> {
    spawn_with_args(image, grants, &[])
}

/// `spawn`, with argument bytes for the program.
/// If there is no room for the handle, the process is gone when this returns.
#[cfg(feature = "qemu-test")]
pub(crate) fn spawn_with_args(
    image: ProgramImage<'_>,
    grants: &[(Handle, Rights)],
    args: &[u8],
) -> Result<Handle, LoadError> {
    spawn_kernel(NewProcess {
        image,
        args,
        grants,
        source: GrantSource::Kernel,
        name: Name::EMPTY,
    })
}

/// `spawn`, with argument bytes and a kernel-chosen name (test kernels).
#[cfg(any(
    feature = "test-performance",
    feature = "test-smp-ipc",
    feature = "test-tickets",
    feature = "test-tickets-negative",
    feature = "test-tickets-stop"
))]
pub(crate) fn spawn_named(
    image: ProgramImage<'_>,
    name: Name,
    (grants, args): (&[(Handle, Rights)], &[u8]),
) -> Result<Handle, LoadError> {
    spawn_kernel(NewProcess {
        image,
        args,
        grants,
        source: GrantSource::Kernel,
        name,
    })
}

/// `spawn`, moving one kernel-owned native channel reader into the named process.
#[cfg(any(
    feature = "test-performance",
    feature = "test-tickets",
    feature = "test-linux-probe",
    feature = "test-linux-applets",
    feature = "test-linux-startup",
    feature = "test-linux-io",
    feature = "linux-cost-hooks"
))]
pub(crate) fn spawn_named_moving(
    image: ProgramImage<'_>,
    name: Name,
    (reader, grants, args): (Handle, &[(Handle, Rights)], &[u8]),
) -> Result<Handle, LoadError> {
    spawn_kernel(NewProcess {
        image,
        args,
        grants,
        source: GrantSource::BootService { reader },
        name,
    })
}

pub(crate) fn spawn_kernel(request: NewProcess<'_>) -> Result<Handle, LoadError> {
    let mut slot = None;
    let built = create(
        request,
        |_, kernel| kernel.check_room(1),
        |arena, kernel| {
            // The boot-service reader stays valid until its child publishes. Boot
            // has a spare result slot, so the spawn can reserve a separate slot.
            slot = Some(kernel.reserve_one(arena)?);
            Ok(())
        },
    );

    objects::with_objects(|_, kernel| match (built, slot) {
        (Ok(id), Some(slot)) => Ok(kernel.fill_reserved(
            slot,
            (Access::new(ObjectKind::Process, KERNEL_PROCESS_RIGHTS), id),
        )),
        (Err(error), slot) => {
            if let Some(slot) = slot {
                kernel.cancel_reserved(slot);
            }
            Err(error)
        }
        (Ok(_), None) => panic!("kernel spawn reserved no result slot"),
    })
}

/// Labels share one counter. Zero is reserved for the kernel. Once the
/// counter reaches zero again, no further label can be issued.
static NEXT_LABEL: AtomicU64 = AtomicU64::new(1);

pub(crate) fn new_label() -> Result<u64, AxiomError> {
    NEXT_LABEL
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |label| {
            (label != 0).then(|| label.wrapping_add(1))
        })
        .map_err(|_| AxiomError::OutOfMemory)
}

#[derive(Clone, Copy)]
enum ForeignPermission {
    Denied,
    Allowed,
}

fn make_process(
    (job, ipc_payer): (JobId, IpcPayer),
    (request, permission): (ProcessRequest, ForeignPermission),
) -> Result<Box<[Process; 1]>, AxiomError> {
    allocate_one(Process {
        job,
        control: HandleState::allocate((job, ipc_payer))?,
        address_space: None,
        state: ProcessState::Ready,
        started: false,
        version: request.version,
        label: new_label()?,
        name: request.name,
        outlives_handles: request.flags & OUTLIVE_HANDLES != 0,
        is_foreign: request.fault_port != 0,
        can_create_foreign: matches!(permission, ForeignPermission::Allowed),
        waiters: WaitList::EMPTY,
        watchers: Watchers::EMPTY,
        ports: objects::ports::EMPTY,
        set_entries: 0,
        closing_sets: 0,
        teardown: Teardown::default(),
        faults: fault_port::ProcessRecord::new(),
        fault_binding: None,
    })
}

fn publish(
    arena: &mut ObjectArena,
    mut process: Staged<Box<[Process; 1]>>,
    (slot, space): (objects::ObjectReservation, ObjectId),
) -> ObjectId {
    let [building] = process.value.as_mut();
    let job = building.job;
    building.address_space = Some(space);
    building.lock_handles().handles.publish(arena);
    let process = process.commit(arena);
    let id = arena.fill_reserved(slot, Object::Process(process));
    arena.adjust_processes(job, 1);
    id
}

/// The private resources of a direct creation, owned here until publication.
pub(crate) struct EmptyProcess {
    job: JobId,
    process: Option<Staged<Box<[Process; 1]>>>,
    space: address_space::Unpublished,
}

impl EmptyProcess {
    #[cfg(any(feature = "test-jobs-root", feature = "test-waitset"))]
    pub(crate) fn new(request: ProcessRequest) -> Result<Self, AxiomError> {
        Self::new_in(JobId::Root, request)
    }

    pub(crate) fn new_in(job: JobId, request: ProcessRequest) -> Result<Self, AxiomError> {
        let limits = if request.fault_port != 0 {
            crate::arch::paging::USER_LIMITS
        } else {
            address_space::NATIVE_LIMITS
        };
        Self::with_limits_in(job, request, limits)
    }

    #[cfg(any(feature = "test-delegate-end", feature = "test-mem-negative"))]
    pub(crate) fn with_limits(request: ProcessRequest, limits: Span) -> Result<Self, AxiomError> {
        Self::with_limits_in(JobId::Root, request, limits)
    }

    pub(crate) fn with_limits_in(
        job: JobId,
        request: ProcessRequest,
        limits: Span,
    ) -> Result<Self, AxiomError> {
        let (record, root, ipc_payer) = objects::with_objects(|arena, _| {
            (
                arena.reserve_charge_in(job, PROCESS_BYTES),
                arena.reserve_charge_in(job, address_space::ROOT_BYTES),
                arena.ipc_payer(job),
            )
        });
        let process = match record
            .prepare(|| make_process((job, ipc_payer), (request, ForeignPermission::Denied)))
        {
            Ok(process) => process,
            Err(error) => {
                root.cancel();
                return Err(error);
            }
        };
        let space = match address_space::Unpublished::with_reserved_root(limits, root) {
            Ok(space) => space,
            Err(error) => {
                process.cancel(drop);
                return Err(error);
            }
        };
        let mut draft = Self {
            job,
            process: Some(process),
            space,
        };
        if request.fault_port == 0 {
            let handles = ProcessHandles::initial(job)?;
            if let Some(process) = &mut draft.process {
                let [record] = process.value.as_mut();
                objects::with_objects(|_, _| record.lock_handles().handles = handles);
            }
        }
        Ok(draft)
    }

    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn handle_backing(&self) -> usize {
        self.process.as_ref().map_or(0, |process| {
            let [record] = process.value.as_ref();
            objects::with_objects(|_, _| record.lock_handles().handles.backing_bytes())
        })
    }

    pub(crate) fn check_room(
        arena: &ObjectArena,
        handles: &ProcessHandles,
    ) -> Result<(), AxiomError> {
        if !arena.has_free_slots(2) {
            return Err(AxiomError::OutOfMemory);
        }
        handles.check_room(2)
    }

    pub(crate) fn ensure_room(
        arena: &mut ObjectArena,
        handles: &mut ProcessHandles,
    ) -> Result<(), AxiomError> {
        Self::check_room(arena, handles)?;
        arena.ensure_slots(2, |arena| handles.ensure(arena, 2))
    }

    /// Publishes both handles after `ensure_room` and result buffer validation in this hold.
    /// For a foreign process, binds it to the already-validated open `foreign_port`
    /// and counts it against its serving process.
    pub(crate) fn publish(
        &mut self,
        (arena, handles): (&mut ObjectArena, &mut ProcessHandles),
        foreign_port: Option<ObjectId>,
    ) -> ProcessCreated {
        let [space_slot, process_slot] = arena.reserve_pair(self.job);
        let space = self.space.publish(arena, space_slot);
        let process = self
            .process
            .take()
            .unwrap_or_else(|| panic!("the private process is published once"));
        let id = publish(arena, process, (process_slot, space));
        if let Some(port) = foreign_port {
            let server = objects::fault_port::create_foreign(arena, id, port);
            process_mut(arena, id)
                .unwrap_or_else(|_| panic!("the new foreign process disappeared"))
                .fault_binding = Some(objects::fault_port::port_id(port));
            reaper::link_foreign_server(arena, id, server);
        }
        arena
            .retain(space)
            .unwrap_or_else(|_| panic!("the new address space holds one reference"));

        let process = handles
            .insert(Access::new(ObjectKind::Process, CREATED_PROCESS_RIGHTS), id)
            .unwrap_or_else(|_| panic!("the checked process handle slot is free"));
        let address_space = handles
            .insert(
                Access::new(ObjectKind::AddressSpace, CREATED_SPACE_RIGHTS),
                space,
            )
            .unwrap_or_else(|_| panic!("the checked address-space handle slot is free"));
        ProcessCreated {
            process,
            address_space,
            entry_library: 0,
        }
    }
}

impl Drop for EmptyProcess {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let [record] = process.value.as_mut();
            objects::with_objects(|arena, _| {
                let handles = core::mem::take(&mut record.lock_handles().handles);
                handles.discard(arena);
            });
            process.cancel(drop);
        }
    }
}

impl Partial {
    fn empty() -> Self {
        Self {
            handles: None,
            space: None,
            kernel_stack: None,
            scheduler_slot: None,
        }
    }

    #[inline(never)]
    fn reserve_resources(
        &mut self,
        job: JobId,
    ) -> Result<(ObjectId, ThreadPlace, usize), LoadError> {
        self.handles = Some(ProcessHandles::initial(job).map_err(LoadError::Map)?);
        let (alloc, stack_reserved) = {
            #[cfg(feature = "job-recount")]
            let _guard = usermode::recount_guard();
            let alloc = usermode::allocate_kernel_stack(usermode::AllocateMode::DrainOnOom)?;
            let reserved =
                objects::with_objects(|arena, _| arena.reserve_kernel_stack_charge(job, alloc));
            (alloc, reserved)
        };
        let stack_slot = alloc.slot;
        self.kernel_stack = Some((alloc, stack_reserved));
        let (place, slot_reserved) =
            objects::with_objects(|arena, _| arena.reserve_scheduler_slot_in(job))?;
        self.scheduler_slot = Some((place, slot_reserved));
        let space = address_space::create_in(job)?;
        self.space = Some(space);
        Ok((space, place, stack_slot))
    }

    #[inline(never)]
    fn commit_first_thread(
        &mut self,
        arena: &mut ObjectArena,
        (thread, process): (ObjectId, ObjectId),
    ) {
        self.space = None;
        let (_, stack_reserved) = self
            .kernel_stack
            .take()
            .unwrap_or_else(|| panic!("the first thread has a reserved stack"));
        let stack_charge = arena.commit_charge(stack_reserved);
        let (_, slot_reserved) = self
            .scheduler_slot
            .take()
            .unwrap_or_else(|| panic!("the first thread has a reserved scheduler slot"));
        let slot_charge = arena.commit_charge(slot_reserved);
        let thread = thread_mut(arena, thread)
            .unwrap_or_else(|_| panic!("a new process lost its first thread"));
        thread.process = process;
        thread.stack_charge = Some(stack_charge);
        thread.slot_charge = Some(slot_charge);
        objects::fault_port::assign_owner(thread);
    }
}

struct DraftPublish<'a> {
    job: JobId,
    partial: &'a mut Partial,
    space: ObjectId,
    place: ThreadPlace,
    stack_slot: usize,
    start: Start<'a>,
    entry: u64,
    stack_pointer: u64,
    name: Name,
    source: GrantSource,
    grants: &'a [(Handle, Rights)],
}

#[inline(never)]
fn stage_process_record(
    arena: &mut ObjectArena,
    (job, version, source): (JobId, Version, GrantSource),
    name: Name,
) -> Result<Staged<Box<[Process; 1]>>, AxiomError> {
    let settings = ProcessRequest {
        job: 0,
        fault_port: 0,
        version,
        flags: 0,
        name,
    };
    let permission = if matches!(
        source,
        GrantSource::Kernel | GrantSource::BootService { .. }
    ) && allows_foreign_processes(name.as_str())
    {
        ForeignPermission::Allowed
    } else {
        ForeignPermission::Denied
    };
    let ipc_payer = arena.ipc_payer(job);
    arena.stage_in((job, PROCESS_BYTES), || {
        make_process((job, ipc_payer), (settings, permission))
    })
}

#[inline(never)]
fn publish_created(
    draft: DraftPublish<'_>,
    check_result: impl FnOnce(&ObjectArena, &ProcessHandles) -> Result<(), AxiomError>,
    reserve_result: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<(), AxiomError>,
) -> Result<ObjectId, LoadError> {
    let DraftPublish {
        job,
        partial,
        space,
        place,
        stack_slot,
        start,
        entry,
        stack_pointer,
        name,
        source,
        grants,
    } = draft;

    let mut undo = Undo::new();
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Hold);
    let result = objects::with_objects(|arena, kernel| {
        if scheduler::is_marked() {
            return Err(AxiomError::NotFound);
        }

        let parent = match source {
            GrantSource::Process(id) => Some(process_ref(arena, id)?),
            GrantSource::Kernel | GrantSource::BootService { .. } => None,
            #[cfg(feature = "test-jobs-root")]
            GrantSource::KernelInJob(_) => None,
        };
        let version = parent.map(|parent| parent.version);
        let control = parent.map(|parent| Arc::clone(&parent.control));
        let mut owner = control.as_ref().map(|control| control.lock());
        let source_handles = if let Some(owner) = &mut owner {
            owner.admit()?;
            &mut owner.handles
        } else {
            kernel
        };
        let mut registration = Registration {
            arena,
            source_handles,
            version,
            source,
            undo: &mut undo,
            moved_reader: None,
        };

        let mut granted = [Handle::from_raw(0); MAX_GRANTS];
        let granted = granted
            .get_mut(..grants.len())
            .ok_or(AxiomError::InvalidArgument)?;
        let handles = partial
            .handles
            .as_mut()
            .unwrap_or_else(|| panic!("a draft owns its handle table"));
        let mut copies = [None; MAX_GRANTS];
        for ((&grant, handle), copy) in grants.iter().zip(granted.iter_mut()).zip(&mut copies) {
            let (access, object) = registration.check_grant(grant)?;
            *handle = handles.insert(access, object)?;
            if registration.moved_reader != Some(grant.0) {
                *copy = Some((object, access.rights));
            }
        }
        let address_space = registration
            .arena
            .get(space)
            .map_err(arena_error)?
            .as_address_space()?;
        let limits = address_space.limits();
        let stack = crate::memory::SpaceAddress {
            root: address_space.registered_root(),
            virt: stack_pointer,
        };
        let registers = start.write(stack, granted)?;
        drop(address_space);
        #[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
        let started_with = StartedWith::new(handles, granted)?;

        if !registration.arena.has_free_slots(2) {
            return Err(AxiomError::OutOfMemory);
        }
        check_result(registration.arena, registration.source_handles)?;
        let mut thread = new_thread(
            registration.arena,
            (job, ObjectId::from_raw(0), limits, fault_port::Mode::Native),
            ((place, stack_slot), name),
        )?;
        let [first] = thread.as_mut();
        first.first_entry = Some(UserEntry {
            instruction_pointer: entry,
            stack_pointer,
            args: registers,
            thread_pointer: 0,
        });
        let staged = stage_process_record(registration.arena, (job, start.version, source), name);
        let mut process = match staged {
            Ok(process) => process,
            Err(error) => {
                registration.arena.drop_unshared(Object::Thread(thread));
                return Err(error);
            }
        };

        let prepared = registration.arena.ensure_slots(2, |arena| {
            reserve_result(arena, registration.source_handles)
        });
        if let Err(error) = prepared {
            process.discard_in(registration.arena);
            registration.arena.drop_unshared(Object::Thread(thread));
            return Err(error);
        }
        let [thread_slot, process_slot] = registration.arena.reserve_pair(job);
        for reference in copies.into_iter().flatten() {
            if let Err(error) = registration.retain_grant(reference) {
                registration.arena.cancel_reserved(thread_slot);
                registration.arena.cancel_reserved(process_slot);
                process.discard_in(registration.arena);
                registration.arena.drop_unshared(Object::Thread(thread));
                return Err(error);
            }
        }
        let thread = registration
            .arena
            .fill_reserved(thread_slot, Object::Thread(thread));
        let [building] = process.value.as_mut();
        let mut state = building.lock_handles();
        state.handles = partial
            .handles
            .take()
            .unwrap_or_else(|| panic!("the process takes ownership of its handle table"));
        state.local.put_member(MemberIndex::FIRST, thread);
        drop(state);

        let process = publish(registration.arena, process, (process_slot, space));
        if let Some(reader) = registration.moved_reader {
            registration
                .source_handles
                .close(registration.arena, reader)
                .unwrap_or_else(|_| panic!("the staged reader cannot change in this hold"));
        }
        // The process owns them now. Nothing after this can fail.
        partial.commit_first_thread(registration.arena, (thread, process));
        #[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
        {
            *LAST_CREATED.lock() = Some((process, started_with));
        }
        Ok(process)
    });

    result.map_err(|error| {
        for reference in undo.refs.into_iter().rev().flatten() {
            objects::release_handle(reference);
        }
        LoadError::Map(error)
    })
}

/// Builds a process and returns its id, holding one reference that the
/// caller must store in a handle table or release. Validates the image
/// before allocating anything (U11); every failure undoes what was built.
pub(crate) fn create(
    request: NewProcess<'_>,
    check_result: impl FnOnce(&ObjectArena, &ProcessHandles) -> Result<(), AxiomError>,
    reserve_result: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<(), AxiomError>,
) -> Result<ObjectId, LoadError> {
    let NewProcess {
        image,
        name,
        args,
        source,
        grants,
    } = request;
    if grants.len() > MAX_GRANTS || args.len() > MAX_ARGS {
        return Err(LoadError::Map(AxiomError::InvalidArgument));
    }

    let job = match source {
        GrantSource::Process(parent) => {
            objects::with_objects(|arena, _| arena.process_job(parent)).map_err(LoadError::Map)?
        }
        GrantSource::Kernel | GrantSource::BootService { .. } => JobId::Root,
        #[cfg(feature = "test-jobs-root")]
        GrantSource::KernelInJob(job) => job,
    };

    let mut image_slot = None;
    ValidatedImage::validate_into(image, &mut image_slot)?;
    let image = image_slot
        .as_ref()
        .unwrap_or_else(|| panic!("validated image is present"));
    let mut partial = Partial::empty();
    let (space, place, stack_slot) = partial.reserve_resources(job)?;
    let version = image.version();
    let entry = image.map(space)?;
    let start = Start { version, args };
    let stack_pointer = usermode::map_stack(space, start.length(grants.len())?)?;

    publish_created(
        DraftPublish {
            job,
            partial: &mut partial,
            space,
            place,
            stack_slot,
            start,
            entry,
            stack_pointer,
            name,
            source,
            grants,
        },
        check_result,
        reserve_result,
    )
}

/// Grant references that must be released if `create` fails midway.
struct Undo {
    refs: [Option<HandleRef>; MAX_GRANTS],
    count: usize,
}

impl Undo {
    fn new() -> Self {
        Self {
            refs: [None; MAX_GRANTS],
            count: 0,
        }
    }

    fn push(&mut self, reference: HandleRef) {
        let Some(slot) = self.refs.get_mut(self.count) else {
            panic!("process creation rollback list full");
        };
        *slot = Some(reference);
        self.count += 1;
    }
}

/// The objects `create` registers for a new process, under the `OBJECTS`
/// lock. Each reference taken is recorded in `undo`.
struct Registration<'a> {
    arena: &'a mut ObjectArena,
    source_handles: &'a mut ProcessHandles,
    version: Option<Version>,
    source: GrantSource,
    undo: &'a mut Undo,
    moved_reader: Option<Handle>,
}

impl Registration<'_> {
    fn check_grant(&mut self, grant: (Handle, Rights)) -> Result<(Access, ObjectId), AxiomError> {
        let (handle, rights) = grant;
        let resolved = match self.source {
            GrantSource::BootService { reader } if handle == reader => {
                if self.moved_reader.is_some() {
                    return Err(AxiomError::InvalidHandle);
                }
                let (kind, held, id) = self.source_handles.resolve(handle)?;
                if kind != ObjectKind::Channel || held != rights {
                    return Err(AxiomError::AccessDenied);
                }
                self.moved_reader = Some(handle);
                return Ok((Access::new(kind, rights), id));
            }
            GrantSource::Kernel | GrantSource::BootService { .. } => {
                self.source_handles.attenuate(handle, rights)?
            }
            #[cfg(feature = "test-jobs-root")]
            GrantSource::KernelInJob(_) => self.source_handles.attenuate(handle, rights)?,
            GrantSource::Process(_) => {
                let version = self
                    .version
                    .unwrap_or_else(|| panic!("a user source has an ABI"));
                resolve_spawn_grant(self.source_handles, version, grant)?
            }
        };
        objects::check_copy(self.arena, resolved.1, resolved.0.rights)?;
        Ok(resolved)
    }

    fn retain_grant(&mut self, (object, rights): (ObjectId, Rights)) -> Result<(), AxiomError> {
        self.arena.retain(object).map_err(arena_error)?;
        ipc::add_copy(self.arena, (object, rights), ipc::ReferencePlace::Table);
        self.undo.push(HandleRef::new(object, rights));
        Ok(())
    }
}

/// Retains the control so the guard can outlive the arena lookup. Any final
/// release of this process must happen after the guard and the clone leave.
pub(crate) fn with_handle_state<R, E: From<AxiomError>>(
    arena: &mut ObjectArena,
    id: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut HandleState) -> Result<R, E>,
) -> Result<R, E> {
    let control = Arc::clone(&process_ref(arena, id)?.control);
    f(arena, &mut control.lock())
}

/// Gives a cleanup or inspection access to a live or frozen table under OBJECTS.
pub(crate) fn with_handles<R, E: From<AxiomError>>(
    arena: &mut ObjectArena,
    id: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<R, E>,
) -> Result<R, E> {
    with_handle_state(arena, id, |arena, state| f(arena, &mut state.handles))
}

/// Admits a caller's handle effects after taking its process lock.
pub(crate) fn with_admitted_handles<R, E: From<AxiomError>>(
    arena: &mut ObjectArena,
    id: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<R, E>,
) -> Result<R, E> {
    with_handle_state(arena, id, |arena, state| {
        state.admit()?;
        f(arena, &mut state.handles)
    })
}

pub(crate) fn process_ref(arena: &ObjectArena, id: ObjectId) -> Result<&Process, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_process()
}

pub(crate) fn process_mut(
    arena: &mut ObjectArena,
    id: ObjectId,
) -> Result<&mut Process, AxiomError> {
    arena.get_mut(id).map_err(arena_error)?.as_process_mut()
}

pub(crate) fn thread_ref(arena: &ObjectArena, id: ObjectId) -> Result<&Thread, AxiomError> {
    arena.get(id).map_err(arena_error)?.as_thread()
}

pub(crate) fn thread_mut(arena: &mut ObjectArena, id: ObjectId) -> Result<&mut Thread, AxiomError> {
    arena.get_mut(id).map_err(arena_error)?.as_thread_mut()
}

/// The address space of the process `id`.
pub(crate) fn address_space(
    arena: &ObjectArena,
    id: ObjectId,
) -> Result<crate::synchronization::LockGuard<'_, SpaceState>, AxiomError> {
    arena
        .get(address_space_id(arena, id)?)
        .map_err(arena_error)?
        .as_address_space()
}

/// The address space object of the process `id`, which holds the reference.
pub(crate) fn address_space_id(arena: &ObjectArena, id: ObjectId) -> Result<ObjectId, AxiomError> {
    process_ref(arena, id)?
        .address_space
        .ok_or(AxiomError::InvalidHandle)
}

#[derive(Default)]
struct ThreadRefunds {
    stacks: Option<Charge>,
    slots: Option<Charge>,
    freed: Option<Charge>,
    stack_slots: [Option<usize>; MEMBER_CHUNK],
}

impl ThreadRefunds {
    fn merge(sum: &mut Option<Charge>, charge: Charge) {
        if let Some(sum) = sum {
            sum.merge(charge);
        } else {
            *sum = Some(charge);
        }
    }

    fn settle(self, arena: &mut ObjectArena) {
        if let Some(stacks) = self.stacks {
            arena.add_stack_cache(stacks);
        }
        if let Some(slots) = self.slots {
            arena.return_scheduler_slot_charge(slots);
        }
        if let Some(freed) = self.freed {
            arena.give_back(freed);
        }
        for slot in self.stack_slots.into_iter().flatten() {
            usermode::release_kernel_stack(slot);
        }
    }
}

fn new_thread(
    arena: &mut ObjectArena,
    (job, process, limits, mode): (JobId, ObjectId, Span, fault_port::Mode),
    ((place, stack_slot), name): ((ThreadPlace, usize), Name),
) -> Result<Record<Thread>, AxiomError> {
    let fault = arena.allocate_record(job, objects::fault_port::Saved::allocate)?;
    let mut thread = match arena.allocate_record(job, || {
        allocate_thread((process, limits, mode), ((place, stack_slot), name))
    }) {
        Ok(thread) => thread,
        Err(error) => {
            fault.free_in(arena);
            return Err(error);
        }
    };
    let [record] = thread.as_mut();
    record.fault = Some(fault);
    Ok(thread)
}

// The fault allocation and the thread record are constructed in separate
// frames so their temporary values do not share the kernel stack.
#[inline(never)]
fn allocate_thread(
    (process, limits, mode): (ObjectId, Span, fault_port::Mode),
    ((place, stack_slot), name): ((ThreadPlace, usize), Name),
) -> Result<Box<[Thread; 1]>, AxiomError> {
    let label = new_label()?;
    let allocation = heap::allocate_uninit()?;
    Ok(Box::write(
        allocation,
        [Thread {
            process,
            fault_binding: None,
            last_receiver: None,
            fault_waiters: WaitList::EMPTY,
            fault: None,
            stack_charge: None,
            slot_charge: None,
            #[cfg(feature = "qemu-test")]
            slot: place.index(),
            first_entry: None,
            place,
            member_index: MemberIndex::FIRST,
            stack_slot,
            state: ThreadLife::Created,
            is_foreign: mode == fault_port::Mode::Foreign,
            label,
            name,
            limits,
            waiters: WaitList::EMPTY,
            watchers: Watchers::EMPTY,
            word: None,
            releases: reaper::WorkItem::default(),
        }],
    ))
}

/// Creates a thread in the process `id`, for `thread_create`. It belongs to the
/// process, which holds its only reference. The caller gives out a handle, and
/// stops the thread again ([`stop_created`]) if it cannot.
///
/// # Errors
///
/// `NotFound` if the process has ended. `Busy` if a native process other than the
/// caller is already running. `OutOfMemory` if it has all the threads it can
/// have, if no thread slot or object is free, or if the heap has no room for the thread.
pub(crate) fn create_thread(
    (arena, own): (
        &mut ObjectArena,
        Option<(&mut ProcessHandles, &mut ProcessLocal)>,
    ),
    (caller, id): (ObjectId, ObjectId),
    name: Name,
) -> Result<ObjectId, AxiomError> {
    check_thread_target(arena, (caller, id))?;
    let process = process_ref(arena, id)?;
    let job = process.job;
    let control = (caller != id || own.is_none()).then(|| Arc::clone(&process.control));
    let mut target = control.as_ref().map(|control| control.lock());
    let (handles, caller_local) = match own {
        Some((handles, local)) => (Some(handles), Some(local)),
        None => (None, None),
    };
    let local = if let Some(target) = &mut target {
        target.admit()?;
        &mut target.local
    } else {
        caller_local.unwrap_or_else(|| panic!("self creation lost its process guard"))
    };
    let mode = if process.is_foreign {
        fault_port::Mode::Foreign
    } else {
        fault_port::Mode::Native
    };
    if !local.has_member_room() {
        return Err(AxiomError::OutOfMemory);
    }

    let limits = address_space(arena, id)?.limits();
    if !arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }
    if let Some(handles) = &handles {
        handles.check_room(1)?;
    }

    let stack = usermode::allocate_kernel_stack(usermode::AllocateMode::Direct)?;
    let stack_reserved = arena.reserve_kernel_stack_charge(job, stack);
    let (sched_place, slot_reserved) = match arena.reserve_scheduler_slot_in(job) {
        Ok(reserved) => reserved,
        Err(error) => {
            arena.cancel_kernel_stack(stack.slot, stack_reserved);
            return Err(error);
        }
    };
    let inserted = (|| {
        let mut member_index = MemberIndex::FIRST;
        let mut thread = arena.ensure_slots(1, |arena| {
            let thread = new_thread(
                arena,
                (job, id, limits, mode),
                ((sched_place, stack.slot), name),
            )?;
            if let Some(handles) = handles
                && let Err(error) = handles.ensure(arena, 1)
            {
                arena.drop_unshared(Object::Thread(thread));
                return Err(error);
            }
            match local.ensure_member_slot(arena) {
                Ok(index) => member_index = index,
                Err(error) => {
                    arena.drop_unshared(Object::Thread(thread));
                    return Err(error);
                }
            }
            Ok(thread)
        })?;
        let [record] = thread.as_mut();
        record.member_index = member_index;
        objects::fault_port::assign_owner(record);
        arena
            .insert_in(job, Object::Thread(thread))
            .map(|id| (id, member_index))
    })();
    let (thread, member_index) = match inserted {
        Ok(inserted) => inserted,
        Err(error) => {
            arena.cancel_scheduler_slot(sched_place, slot_reserved);
            arena.cancel_kernel_stack(stack.slot, stack_reserved);
            return Err(error);
        }
    };
    let stack_charge = arena.commit_charge(stack_reserved);
    let slot_charge = arena.commit_charge(slot_reserved);
    let record = thread_mut(arena, thread)?;
    record.stack_charge = Some(stack_charge);
    record.slot_charge = Some(slot_charge);

    local.put_member(member_index, thread);
    Ok(thread)
}

/// Checks that the process `id` can get a thread to run. [`end`] has stopped or marked
/// every thread that an ended one had, and nothing stops a later one.
///
/// # Errors
///
/// `NotFound` if it has ended. `Busy` if a native process other than the caller is
/// already running.
fn check_thread_target(
    arena: &ObjectArena,
    (caller, id): (ObjectId, ObjectId),
) -> Result<(), AxiomError> {
    let process = process_ref(arena, id)?;
    match process.state {
        ProcessState::Ready => Ok(()),
        ProcessState::Running if caller == id || process.is_foreign => Ok(()),
        ProcessState::Running => Err(AxiomError::Busy),
        ProcessState::Finished(_) | ProcessState::Killed => Err(AxiomError::NotFound),
    }
}

pub(crate) fn thread_limits(arena: &ObjectArena, id: ObjectId) -> Result<Span, AxiomError> {
    Ok(thread_ref(arena, id)?.limits)
}

pub(crate) fn thread_is_foreign(arena: &ObjectArena, id: ObjectId) -> Result<bool, AxiomError> {
    Ok(thread_ref(arena, id)?.is_foreign)
}

pub(crate) fn can_create_foreign(arena: &ObjectArena, id: ObjectId) -> Result<bool, AxiomError> {
    Ok(process_ref(arena, id)?.can_create_foreign)
}

/// Stops a thread that was not started. It leaves its process, and its slot is
/// free.
pub(crate) fn stop_created(arena: &mut ObjectArena, id: ObjectId, thread: ObjectId) {
    forget_thread(arena, id, (thread, ThreadEnd::WithProcess));
}

/// Stops the object `id` if it is a created thread whose last handle closes in
/// this hold, because nobody can start it any more. Then only two references are
/// left: that of the handle and that of the process.
///
/// The first thread of a process that was not started is not meant. It has no
/// handle in a program, and the process starts it.
pub(crate) fn stop_if_last_handle(arena: &mut ObjectArena, id: ObjectId) {
    let Ok(thread) = thread_ref(arena, id) else {
        return;
    };
    if thread.state == ThreadLife::Created
        && thread.first_entry.is_none()
        && arena.references(id) == Ok(2)
    {
        stop_created(arena, thread.process, id);
    }
}

/// Number of live threads of the process `id`.
pub(crate) fn live_thread_count(arena: &ObjectArena, id: ObjectId) -> u32 {
    process_ref(arena, id).map_or(0, |process| process.lock_handles().local.live_count())
}

/// Whether the process `id` has any live thread.
pub(crate) fn has_live_threads(arena: &ObjectArena, id: ObjectId) -> bool {
    live_thread_count(arena, id) != 0
}

/// Live generational thread places from one 16-member chunk.
#[derive(Clone, Copy)]
struct LiveBatch {
    places: [ThreadPlace; MEMBER_CHUNK],
    len: usize,
}

impl LiveBatch {
    const EMPTY: Self = Self {
        places: [ThreadPlace::NONE; MEMBER_CHUNK],
        len: 0,
    };

    fn from_members(arena: &ObjectArena, members: &[Option<ObjectId>; MEMBER_CHUNK]) -> Self {
        let mut live = Self::EMPTY;
        for id in members.iter().flatten() {
            if let Ok(thread) = thread_ref(arena, *id)
                && thread.state == ThreadLife::Live
                && let Some(slot) = live.places.get_mut(live.len)
            {
                *slot = thread.place;
                live.len += 1;
            }
        }
        live
    }

    fn as_slice(&self) -> &[ThreadPlace] {
        self.places.get(..self.len).unwrap_or(&[])
    }

    const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Visits the live thread places of the process `id` in batches of at most
/// `MEMBER_CHUNK`, without placing a 256-entry array on the kernel stack.
pub(crate) fn for_each_live_batch(
    arena: &ObjectArena,
    id: ObjectId,
    mut f: impl FnMut(&[ThreadPlace]),
) {
    let chunks =
        process_ref(arena, id).map_or(0, |process| process.lock_handles().local.installed_chunks());
    for chunk in 0..chunks {
        let members = process_ref(arena, id).map_or([None; MEMBER_CHUNK], |process| {
            process.lock_handles().local.chunk_threads(chunk)
        });
        let live = LiveBatch::from_members(arena, &members);
        if !live.is_empty() {
            f(live.as_slice());
        }
    }
}

/// Tells a process that a handle has left its table `handles`, or lost
/// rights. Each of its threads may wait on that handle, so all of them check
/// again (S6), except those that wait for a word, which needs no handle. Without a
/// handle to read the console with, the process gives up its claim to the input.
#[inline(never)]
pub(crate) fn handles_changed(
    arena: &ObjectArena,
    (handles, local): (&ProcessHandles, &mut ProcessLocal),
) {
    local.update_input_claim(handles);
    if local.live_count() == 0 {
        return;
    }

    for chunk in 0..local.installed_chunks() {
        let to_wake = LiveBatch::from_members(arena, &local.chunk_threads(chunk));
        if !to_wake.is_empty() {
            scheduler::wake_handle_waiters(to_wake.as_slice());
        }
    }
}

/// Immutable identity for the scheduler's runnable slot. `member_index` is the
/// place of `thread` in the member table of `process`.
pub(crate) fn caller_identity(
    arena: &ObjectArena,
    (process, member_index, thread): (ObjectId, MemberIndex, ObjectId),
) -> Result<scheduler::CallerIdentity, AxiomError> {
    let owner = process_ref(arena, process)?;
    let space = owner.address_space.ok_or(AxiomError::InvalidHandle)?;
    let root = arena
        .get(space)
        .map_err(arena_error)?
        .as_address_space()?
        .registered_root();
    Ok(scheduler::CallerIdentity {
        process,
        thread,
        member_index,
        space,
        root,
        label: owner.label,
        version: owner.version,
    })
}

/// Ends the process `id`: stores the first reason, stops its created threads,
/// and marks the live ones, all in this hold. The threads stop before they
/// return to their program. Without a live thread the reaper gets the process at
/// once, and otherwise when it has taken the last one.
pub(crate) fn end(arena: &mut ObjectArena, id: ObjectId, reason: ProcessState) {
    let Ok(process) = process_mut(arena, id) else {
        return;
    };
    if matches!(process.state, ProcessState::Ready | ProcessState::Running) {
        let job = process.job;
        process.lock_handles().ended = true;
        process.state = reason;
        let Some(space) = process.address_space else {
            panic!("a live process lost its address space");
        };
        let Ok(Object::AddressSpace(space)) = arena.get_mut(space) else {
            panic!("a process lost the object of its address space");
        };
        space.lock().end();
        fault_port::end_process(arena, objects::fault_port::process_id(id));
        arena.adjust_processes(job, -1);
    }

    // By chunk of 16, because a thread that stops leaves the table and a full
    // copy does not fit on the kernel stack. `ended = true` and `process.state`
    // above stop any thread creation between batches.
    let chunks =
        process_ref(arena, id).map_or(0, |process| process.lock_handles().local.installed_chunks());
    for chunk in 0..chunks {
        let mut refunds = ThreadRefunds::default();
        let members = process_ref(arena, id).map_or([None; MEMBER_CHUNK], |process| {
            process.lock_handles().local.chunk_threads(chunk)
        });
        let mut live = [ThreadPlace::NONE; MEMBER_CHUNK];
        let mut len = 0;
        for thread in members.into_iter().flatten() {
            let Ok(Thread { state, place, .. }) = thread_ref(arena, thread) else {
                continue;
            };
            match state {
                ThreadLife::Created => {
                    forget_thread_into(arena, (id, thread, ThreadEnd::WithProcess), &mut refunds)
                }
                ThreadLife::Live => {
                    if let Some(slot) = live.get_mut(len) {
                        *slot = *place;
                        len += 1;
                    }
                }
                ThreadLife::Stopped(_) => {}
            }
        }
        if let Some(places) = live.get(..len)
            && !places.is_empty()
        {
            scheduler::mark_places(places, ThreadEnd::WithProcess);
        }
        refunds.settle(arena);
        #[cfg(feature = "test-threads")]
        crate::tests::threads::after_end_batch(arena, id, chunk);
    }

    if !has_live_threads(arena, id) {
        reaper::begin(arena, id);
    }
}

/// Takes a thread that has stopped, or never started, off the process `id`,
/// stores how it ended, and wakes those who wait for that. No CPU owns its
/// slot. The refund returns the stack to the cache before another thread uses it.
pub(crate) fn forget_thread(
    arena: &mut ObjectArena,
    id: ObjectId,
    (thread, end): (ObjectId, ThreadEnd),
) {
    let mut refunds = ThreadRefunds::default();
    forget_thread_into(arena, (id, thread, end), &mut refunds);
    refunds.settle(arena);
}

fn forget_thread_into(
    arena: &mut ObjectArena,
    (id, thread, end): (ObjectId, ObjectId, ThreadEnd),
    refunds: &mut ThreadRefunds,
) {
    let info = thread_ref(arena, thread)
        .ok()
        .map(|record| (record.member_index, record.state));
    let removed = info.is_some_and(|(index, state)| {
        process_ref(arena, id)
            .is_ok_and(|owner| owner.lock_handles().local.forget((index, thread), state))
    });
    if let Ok(stopped) = thread_mut(arena, thread) {
        assert!(stopped.word.is_none(), "a thread stopped inside a call");
        let was_created = stopped.state == ThreadLife::Created;
        stopped.state = ThreadLife::Stopped(end);
        let stack_slot = stopped.stack_slot;
        let place = core::mem::replace(&mut stopped.place, ThreadPlace::NONE);
        let charge = stopped
            .stack_charge
            .take()
            .unwrap_or_else(|| panic!("a live or created thread owns its stack"));
        let slot_charge = stopped
            .slot_charge
            .take()
            .unwrap_or_else(|| panic!("a live or created thread owns its scheduler slot"));
        let fault = stopped.fault.take();
        if was_created {
            scheduler::release_created(place);
        } else {
            assert!(
                scheduler::claimed_on_place(place).is_none(),
                "freeing kernel stack while leaving claim holds"
            );
        }
        let stacks = if stack_slot < usermode::USER_STACK_SLOTS {
            &mut refunds.stacks
        } else {
            &mut refunds.freed
        };
        ThreadRefunds::merge(stacks, charge);
        let next = refunds.stack_slots.iter_mut().find(|slot| slot.is_none());
        *next.unwrap_or_else(|| panic!("thread refund exceeds a member chunk")) = Some(stack_slot);
        ThreadRefunds::merge(&mut refunds.slots, slot_charge);
        if let Some(fault) = fault {
            ThreadRefunds::merge(&mut refunds.freed, fault.deallocate());
        }
    }
    conditions::changed(arena, thread, Conditions::SETTLED);
    if removed {
        drop_reference(arena, thread);
    }
}

/// `thread_exit`: ends the running thread with `code`, on its way back to user
/// mode. The reaper ends the process if no other thread is live then.
pub(crate) fn exit_thread(code: u64) {
    scheduler::mark_place(scheduler::current_place(), ThreadEnd::Exited(code));
}

/// `exit`: ends the running process with `code`. Its threads, the caller too,
/// stop on their way back to user mode.
pub(crate) fn exit(id: ObjectId, code: u64) {
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::peer_before_objects();
    objects::with_objects(|arena, _| {
        scheduler::mark_place(scheduler::current_place(), ThreadEnd::Exited(code));
        end(arena, id, ProcessState::Finished(UserReturn::Exited(code)));
    });
}

/// Names and fault copied while the process and thread still exist. The
/// diagnostic is written after the object hold, with interrupts enabled.
pub(crate) struct FaultDiagnostic {
    process: (u64, Name),
    thread: (u64, Name),
    fault: UserFault,
}

impl FaultDiagnostic {
    pub(crate) fn write(self) {
        debug_assert!(
            crate::arch::interrupts_enabled(),
            "a fault diagnostic needs interrupts on"
        );

        let (process, process_name) = self.process;
        let (thread, thread_name) = self.thread;
        let fault = self.fault;
        crate::console::log(format_args!(
            "Axiom: fault in process {process} \"{}\", thread {thread} \"{}\" at {:#x}: {:?}\n",
            process_name.as_str(),
            thread_name.as_str(),
            fault.instruction_pointer,
            fault.class,
        ));
    }
}

/// Ends the process of a faulting thread if it has no earlier exit reason.
pub(crate) fn end_fault(
    arena: &mut ObjectArena,
    thread: ObjectId,
    fault: UserFault,
) -> Option<FaultDiagnostic> {
    let thread = thread_ref(arena, thread).ok()?;
    let owner = thread.process;
    let process = process_ref(arena, owner).ok()?;
    if !matches!(process.state, ProcessState::Ready | ProcessState::Running) {
        return None;
    }

    let diagnostic = FaultDiagnostic {
        process: (process.label, process.name),
        thread: (thread.label, thread.name),
        fault,
    };
    scheduler::mark_place(thread.place, ThreadEnd::Faulted);
    end(
        arena,
        owner,
        ProcessState::Finished(UserReturn::Fault(fault)),
    );
    Some(diagnostic)
}

/// A return that the CPU refused has no resumable frame.
pub(crate) fn contain_fault(fault: UserFault) {
    let thread = scheduler::current_thread();
    if let Some(diagnostic) = objects::with_objects(|arena, _| end_fault(arena, thread, fault)) {
        diagnostic.write();
    }
}

/// Returns the fault if the page tables cannot answer it. A change of mapping
/// can make the thread wait on its kernel stack with interrupts enabled.
pub(crate) fn page_fault(fault: UserFault, access: Permissions) -> Option<UserFault> {
    debug_assert!(
        crate::arch::interrupts_enabled(),
        "a page fault that may wait runs with interrupts off (I8)"
    );

    let decision = match (scheduler::running_caller(), fault.address) {
        (Some(caller), Some(address)) => page_fault::decide(caller.space, (address, access)),
        _ => Fault::Real(page_fault::FaultCause::NoMapping),
    };
    match decision {
        Fault::Real(cause) => Some(fault.with_memory_cause(cause, access)),
        Fault::Retry => None,
    }
}

/// The rights of a copy after the named rights have been validated. The
/// compatibility rule in ADR 0046 can only preserve an existing right.
pub(crate) const fn copied_rights(version: Version, source: Rights, named: Rights) -> Rights {
    if !version.has_provisional_calls()
        && named.contains(Rights::DUPLICATE)
        && source.contains(Rights::TRANSFER)
    {
        return named.union(Rights::TRANSFER);
    }

    named
}

/// Checks a user spawn grant without taking a reference. The final grant
/// and the check before a page wait both follow this rule.
pub(crate) fn resolve_spawn_grant(
    table: &ProcessHandles,
    version: Version,
    grant: (Handle, Rights),
) -> Result<(Access, ObjectId), AxiomError> {
    let (handle, rights) = grant;
    let (kind, held, object) = table.resolve(handle)?;
    let required = Rights::DUPLICATE | Rights::TRANSFER | rights;
    if !held.contains(required) {
        return Err(AxiomError::AccessDenied);
    }
    check_can_leave(kind)?;

    Ok((
        Access::new(kind, copied_rights(version, held, rights)),
        object,
    ))
}

/// Kinds shared by the legacy and native transfer paths. Native transfers
/// and installs also accept started processes and transferable address
/// spaces. Channel references in messages follow the queue checks in X5.
pub(crate) const fn check_can_leave(kind: ObjectKind) -> Result<(), AxiomError> {
    match kind {
        ObjectKind::Channel
        | ObjectKind::Console
        | ObjectKind::MemoryRegion
        | ObjectKind::File
        | ObjectKind::Directory
        | ObjectKind::NetDevice
        | ObjectKind::MediatedPorts
        | ObjectKind::DevicesRoot
        | ObjectKind::Device
        | ObjectKind::FaultPort
        | ObjectKind::Job => Ok(()),
        ObjectKind::Task
        | ObjectKind::Process
        | ObjectKind::Thread
        | ObjectKind::AddressSpace
        | ObjectKind::WaitSet
        | ObjectKind::Interrupt => Err(AxiomError::Unsupported),
    }
}

/// Gives back a reference taken a moment ago, so it is not the last and
/// destroys nothing.
#[cfg(feature = "qemu-test")]
fn unretain(arena: &mut ObjectArena, id: ObjectId) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the reference was just taken, so releasing it cannot fail"
    )]
    let _ = arena.release(id);
}

/// Makes a process that has not run yet runnable. Needs READ on the process
/// handle. Starting a process that already started is `Busy`.
pub(crate) fn start(process: Handle) -> Result<(), AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, Rights::READ))?;
        start_locked(arena, id)
    })
}

/// `start`, closing the handle if starting fails. Returns the handle on
/// success.
pub(crate) fn start_owned(process: Handle) -> Result<Handle, LoadError> {
    if let Err(error) = start(process) {
        close_quietly(process);
        return Err(LoadError::Map(error));
    }
    Ok(process)
}

/// `start` under the `OBJECTS` lock; the scheduler lock is taken inside it
/// and never switches (S2).
pub(crate) fn start_locked(arena: &mut ObjectArena, id: ObjectId) -> Result<(), AxiomError> {
    let process = process_ref(arena, id)?;
    if process.state != ProcessState::Ready {
        return Err(AxiomError::Busy);
    }
    let control = Arc::clone(&process.control);
    let mut owner = control.lock();
    let first = owner.local.chunk_threads(0)[0].ok_or(AxiomError::Busy)?;
    let entry = thread_ref(arena, first)?
        .first_entry
        .ok_or(AxiomError::Busy)?;

    owner.admit()?;
    start_thread(arena, (id, first), (Some(&entry), Some(&mut owner.local)))
}

/// Makes the thread `id` runnable at its native entry or foreign start report.
/// From here on it holds a reference to its process.
///
/// # Errors
///
/// `AlreadyExists` if the thread is live, and `NotFound` if it has stopped or its
/// process has ended. `Busy` if a native process other than the caller is already running.
pub(crate) fn start_thread(
    arena: &mut ObjectArena,
    (caller, id): (ObjectId, ObjectId),
    (entry, own): (Option<&UserEntry>, Option<&mut ProcessLocal>),
) -> Result<(), AxiomError> {
    let &Thread {
        process,
        place,
        member_index,
        stack_slot,
        state,
        limits,
        is_foreign,
        ..
    } = thread_ref(arena, id)?;
    match state {
        ThreadLife::Created => {}
        ThreadLife::Live if is_foreign && scheduler::is_place_marked(place) => {
            return Err(AxiomError::NotFound);
        }
        ThreadLife::Live => return Err(AxiomError::AlreadyExists),
        ThreadLife::Stopped(_) => return Err(AxiomError::NotFound),
    }
    check_thread_target(arena, (caller, process))?;
    let identity = caller_identity(arena, (process, member_index, id))?;
    let owner = process_ref(arena, process)?;
    let Object::AddressSpace(space) = arena.get(identity.space).map_err(arena_error)? else {
        return Err(AxiomError::WrongKind);
    };
    // SAFETY: the thread takes a process reference before publication. The
    // process owns the space until the last thread and claim are reaped.
    let anchors = unsafe { scheduler::Anchors::new(&owner.control, space.anchor()) };
    let ports = objects::ports::ranges(owner.ports);
    let control = (caller != process || own.is_none()).then(|| Arc::clone(&owner.control));
    let mut target = control.as_ref().map(|control| control.lock());
    if let Some(target) = &mut target {
        target.admit()?;
    }

    arena.retain(process).map_err(arena_error)?;
    #[cfg(feature = "test-linux-stop")]
    if is_foreign {
        crate::tests::linux_probe::before_foreign_start(place.index());
    }
    #[cfg(feature = "qemu-test")]
    if stack_slot < usermode::USER_STACK_SLOTS {
        stack_room::arm_user_stack(stack_slot);
    }
    let started = scheduler::start(NewThread {
        place,
        stack_top: usermode::kernel_stack_top(stack_slot),
        identity,
        anchors,
        limits,
        entry,
        ports,
    });
    if let Err(error) = started {
        #[cfg(feature = "qemu-test")]
        if stack_slot < usermode::USER_STACK_SLOTS {
            stack_room::disarm_user_stack(stack_slot);
        }
        drop_reference(arena, process);
        return Err(error);
    }

    let marked = if let Some(target) = &mut target {
        target.local.mark_live(member_index, id)
    } else if let Some(own) = own {
        own.mark_live(member_index, id)
    } else {
        panic!("self start lost its process guard")
    };
    assert!(marked, "started thread lost its process slot");
    fault_port::start(arena, objects::fault_port::thread_id(id));
    thread_mut(arena, id)?.state = ThreadLife::Live;
    let process = process_mut(arena, process)?;
    process.state = ProcessState::Running;
    process.started = true;
    Ok(())
}

/// Drops the only reference to a process that never ran and has no handle, as
/// the last handle would be. The reaper destroys it, and `dropper` is not gone
/// before that.
pub(crate) fn drop_unstarted(id: ObjectId, dropper: Option<ObjectId>) {
    let released = objects::with_objects(|arena, _| {
        objects::release_in(arena, HandleRef::new(id, Rights::NONE), dropper)
    });
    // It names the process itself.
    released.finish();
}

/// Whether the process `id` is settled: it has ended, its handles and its memory are
/// gone, and its exit can be read. The one place that decides it, for `wait` and
/// `object_wait`.
pub(crate) fn is_settled(arena: &ObjectArena, id: ObjectId) -> bool {
    process_ref(arena, id).is_ok_and(|process| process.teardown.is_settled())
}

/// How the process `id` ended, once it is settled. `None` before.
///
/// # Errors
///
/// `InvalidHandle` if the process is gone.
pub(crate) fn ended(arena: &ObjectArena, id: ObjectId) -> Result<Option<UserReturn>, AxiomError> {
    let process = process_ref(arena, id)?;
    match process.state {
        ProcessState::Finished(result) => Ok(process.teardown.is_settled().then_some(result)),
        ProcessState::Killed => Ok(process.teardown.is_settled().then_some(UserReturn::Ended)),
        ProcessState::Ready | ProcessState::Running => Ok(None),
    }
}

/// The exit status if the process has finished, without blocking; starts
/// it first if it has not run yet. Needs READ on the process handle.
pub(crate) fn try_wait(process: Handle) -> Result<Option<UserReturn>, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, Rights::READ))?;
        if process_ref(arena, id)?.state == ProcessState::Ready {
            start_locked(arena, id)?;
        }

        ended(arena, id)
    })
}

/// Runs user threads until the process finishes (starting it first if it
/// has not run yet), and returns its exit status. For the kernel thread
/// only; no lock is held while other threads run (S2). Test kernels only:
/// the shell polls `try_wait`, and user programs use the `wait` syscall.
#[cfg(feature = "qemu-test")]
pub(crate) fn wait(process: Handle) -> Result<UserReturn, AxiomError> {
    loop {
        if let Some(result) = try_wait(process)? {
            return Ok(result);
        }
        // Only the reaper settles a process, so nothing changes before the wait.
        scheduler::kernel_wait(|| false);
    }
}

/// The kernel stack slot (and scheduler slot) of the process's thread (test
/// kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn thread_slot(process: Handle) -> Result<usize, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(thread_ref(arena, first_thread(arena, id)?)?.slot)
    })
}

#[cfg(feature = "test-smp")]
pub(crate) fn thread_place(process: Handle) -> Result<ThreadPlace, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(thread_ref(arena, first_thread(arena, id)?)?.place)
    })
}

/// The thread of a process that has not ended (test kernels).
#[cfg(feature = "qemu-test")]
fn first_thread(arena: &ObjectArena, id: ObjectId) -> Result<ObjectId, AxiomError> {
    process_ref(arena, id)?
        .lock_handles()
        .local
        .first_thread()
        .ok_or(AxiomError::NotFound)
}

/// The scheduler slot of the thread behind `thread` in the process's own table.
#[cfg(any(feature = "proxy-siblings", feature = "test-performance"))]
pub(crate) fn slot_behind(process: Handle, thread: Handle) -> Result<usize, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        let (_, _, thread) = process_ref(arena, id)?
            .lock_handles()
            .handles
            .resolve(thread)?;
        Ok(thread_ref(arena, thread)?.slot)
    })
}

/// A new kernel handle to the thread behind `thread` in the process's own table. It
/// outlives the table.
#[cfg(any(feature = "test-threads", feature = "test-delegate-end"))]
pub(crate) fn handle_behind(process: Handle, thread: Handle) -> Result<Handle, AxiomError> {
    with_process(process, Rights::READ, |arena, kernel, id| {
        let (_, _, thread) = process_ref(arena, id)?
            .lock_handles()
            .handles
            .resolve(thread)?;
        kernel.ensure(arena, 1)?;
        arena.retain(thread).map_err(arena_error)?;
        kernel
            .insert(Access::new(ObjectKind::Thread, THREAD_RIGHTS), thread)
            .inspect_err(|_| unretain(arena, thread))
    })
}

/// How the thread behind a kernel handle ended.
#[cfg(any(feature = "test-threads", feature = "test-delegate-end"))]
pub(crate) fn thread_end(thread: Handle) -> Result<Option<ThreadEnd>, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let (_, _, thread) = kernel.resolve(thread)?;
        Ok(match thread_ref(arena, thread)?.state {
            ThreadLife::Created | ThreadLife::Live => None,
            ThreadLife::Stopped(end) => Some(end),
        })
    })
}

/// Settled processes that a handle keeps (test kernels).
#[cfg(feature = "test-user-copy")]
pub(crate) fn settled_processes() -> usize {
    objects::with_objects(|arena, _| {
        arena
            .iter()
            .filter(|&(id, _)| is_settled(arena, id))
            .count()
    })
}

/// Closes the kernel's handle to a process; the last reference destroys it
/// and everything it owns.
pub(crate) fn close(process: Handle) -> Result<(), AxiomError> {
    objects::close_kernel_handle(process)
}

/// Closes a kernel handle on a cleanup path, where a failed close cannot be
/// acted on.
pub(crate) fn close_quietly(handle: Handle) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a failed close on a cleanup path cannot be acted on"
    )]
    let _ = close(handle);
}

/// Runs `f` on the process behind a kernel handle that holds `rights`.
#[cfg(feature = "qemu-test")]
fn with_process<R>(
    process: Handle,
    rights: Rights,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles, ObjectId) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    objects::with_objects(|arena, kernel| {
        let id = kernel.get(process, Access::new(ObjectKind::Process, rights))?;
        f(arena, kernel, id)
    })
}

/// Sets where a not-yet-run process starts and its first four argument registers. The
/// embedded test programs take what a case gives them, and no start record.
#[cfg(feature = "qemu-test")]
pub(crate) fn configure(process: Handle, entry: u64, args: [u64; 4]) -> Result<(), AxiomError> {
    let [a0, a1, a2, a3] = args;
    with_process(process, Rights::ADMIN, |arena, _, id| {
        let process = process_ref(arena, id)?;
        if process.state != ProcessState::Ready {
            return Err(AxiomError::Busy);
        }

        let thread = first_thread(arena, id)?;
        let thread = thread_mut(arena, thread)?;
        let first = thread.first_entry.as_mut().ok_or(AxiomError::Busy)?;
        first.instruction_pointer = entry;
        first.args = [a0, a1, a2, a3, 0, 0];
        Ok(())
    })
}

/// Delegates the kernel handle `source` into the process's table.
#[cfg(feature = "qemu-test")]
pub(crate) fn delegate_into(
    process: Handle,
    source: Handle,
    rights: Rights,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, id| {
        let entry = kernel.attenuate(source, rights)?;
        with_admitted_handles(arena, id, |arena, handles| {
            objects::delegate_resolved(arena, entry, handles)
        })
    })
}

/// What a process was started with. It can have ended when a case asks.
#[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
#[derive(Clone, Copy)]
struct StartedWith {
    /// Kind and rights of each handle that its start names.
    grants: [Option<(ObjectKind, Rights)>; MAX_GRANTS],
    /// All handles in its table.
    handles: usize,
}

#[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
impl StartedWith {
    /// Looks up `granted`, which the start names, in the new process's `table`.
    fn new(table: &ProcessHandles, granted: &[Handle]) -> Result<Self, AxiomError> {
        let mut grants = [None; MAX_GRANTS];
        for (grant, &handle) in grants.iter_mut().zip(granted) {
            let (kind, rights, _) = table.resolve(handle)?;
            *grant = Some((kind, rights));
        }

        Ok(Self {
            grants,
            handles: table.stats().in_use,
        })
    }
}

/// The process created last, for [`child_grants`].
#[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
static LAST_CREATED: crate::synchronization::Lock<Option<(ObjectId, StartedWith)>> =
    crate::synchronization::Lock::new(crate::synchronization::LockName::Test, None);

/// The kind and rights of each handle a child was started with, and how many
/// handles its table had then (test kernels). `child` is a handle in `parent`'s own
/// table, and the process created last.
#[cfg(any(feature = "test-spawn", feature = "test-shm-negative"))]
pub(crate) fn child_grants(
    parent: Handle,
    child: Handle,
) -> Result<(alloc::vec::Vec<(ObjectKind, Rights)>, usize), AxiomError> {
    let (_, started) = with_process(parent, Rights::READ, |arena, _, id| {
        let child = process_ref(arena, id)?
            .lock_handles()
            .handles
            .get(child, Access::new(ObjectKind::Process, Rights::READ))?;
        LAST_CREATED
            .lock()
            .filter(|&(process, _)| process == child)
            .ok_or(AxiomError::NotFound)
    })?;
    Ok((
        started.grants.into_iter().flatten().collect(),
        started.handles,
    ))
}

/// The process's address space object, which the process keeps alive.
#[cfg(feature = "qemu-test")]
pub(crate) fn address_space_object(process: Handle) -> Result<ObjectId, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        address_space_id(arena, id)
    })
}

/// Physical root of the process's address space.
#[cfg(feature = "qemu-test")]
pub(crate) fn address_space_root(process: Handle) -> Result<u64, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(address_space(arena, id)?.root())
    })
}

/// Makes a not-yet-run process one whose program was built for `version`.
#[cfg(feature = "qemu-test")]
pub(crate) fn set_version(process: Handle, version: Version) -> Result<(), AxiomError> {
    with_process(process, Rights::ADMIN, |arena, _, id| {
        let process = process_mut(arena, id)?;
        if process.state != ProcessState::Ready {
            return Err(AxiomError::Busy);
        }
        process.version = version;
        Ok(())
    })
}

/// The ABI version of the process's program.
#[cfg(feature = "qemu-test")]
pub(crate) fn program_version(process: Handle) -> Result<Version, AxiomError> {
    with_process(process, Rights::READ, |arena, _, id| {
        Ok(process_ref(arena, id)?.version)
    })
}

/// A new kernel handle to the process's thread (READ only; test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn thread_handle(process: Handle) -> Result<Handle, AxiomError> {
    with_process(process, Rights::READ, |arena, kernel, id| {
        let thread = first_thread(arena, id)?;
        kernel.ensure(arena, 1)?;
        arena.retain(thread).map_err(arena_error)?;
        kernel
            .insert(Access::new(ObjectKind::Thread, THREAD_RIGHTS), thread)
            .inspect_err(|_| unretain(arena, thread))
    })
}

#[cfg(any(
    feature = "test-delegate-negative",
    feature = "test-delegate-spawn",
    feature = "test-fs-negative",
    feature = "test-futex",
    feature = "test-ipc",
    feature = "test-last-close",
    feature = "test-limits",
    feature = "test-linux-stop",
    feature = "test-mem-negative",
    feature = "test-mem-program",
    feature = "test-msg-call",
    feature = "test-msg-negative",
    feature = "test-netd",
    feature = "test-services",
    feature = "test-shm-negative",
    feature = "test-smp-files",
    feature = "test-spawn",
    feature = "test-stop",
    feature = "test-thread-program",
    feature = "test-threads-negative",
    feature = "test-udev-negative",
    feature = "test-waitset"
))]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "test switch for one failure"
)]
pub(crate) fn refuse_handle_growth(process: Handle, refuse: bool) {
    with_process(process, Rights::ADMIN, |arena, _, id| {
        process_ref(arena, id)?
            .lock_handles()
            .handles
            .refuse_growth(refuse);
        Ok(())
    })
    .unwrap_or_else(|_| panic!("test process missing"));
}

/// The arena id behind a kernel handle (test kernels, for stale-id checks).
#[cfg(feature = "qemu-test")]
pub(crate) fn object_id(handle: Handle) -> Result<ObjectId, AxiomError> {
    objects::with_objects(|_, kernel| Ok(kernel.resolve(handle)?.2))
}

/// Whether the arena id still names a live object (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn is_live(id: ObjectId) -> bool {
    objects::with_objects(|arena, _| arena.get(id).is_ok())
}

/// Closes a handle in the process's own table (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn close_in(process: Handle, handle: Handle) -> Result<(), AxiomError> {
    let released = with_process(process, Rights::ADMIN, |arena, _, pid| {
        objects::close_process_handle(arena, pid, handle)
    })?;
    released.finish();
    Ok(())
}

/// Inserts a handle with arbitrary kind and rights to the object behind the
/// kernel handle `source` into the process's table (test kernels: builds
/// wrong-kind handles).
#[cfg(feature = "qemu-test")]
pub(crate) fn grant_in(
    process: Handle,
    access: Access,
    source: Handle,
) -> Result<Handle, AxiomError> {
    with_process(process, Rights::ADMIN, |arena, kernel, pid| {
        let (_, _, object) = kernel.resolve(source)?;
        objects::check_copy(arena, object, access.rights)?;
        arena.retain(object).map_err(arena_error)?;
        let control = Arc::clone(&process_ref(arena, pid)?.control);
        let mut state = control.lock();
        let inserted = state.handles.insert(access, object);
        if inserted.is_err() {
            unretain(arena, object);
        } else {
            ipc::add_copy(arena, (object, access.rights), ipc::ReferencePlace::Table);
        }
        inserted
    })
}
