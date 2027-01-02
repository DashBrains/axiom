//! Kernel objects: a reference-counted arena of objects, the kernel's own
//! handle table, and the bootstrap handles for the objects that exist at
//! boot.
//!
//! - **Identity:** handle tables (the kernel's, and each process's) store
//!   `ObjectId`s. Every stored id owns one arena reference, as does a
//!   process's reference to its address space and thread.
//! - **Destruction:** releasing the last reference destroys the object. That
//!   work (freeing an address space's page tables, a memory object's frames, a
//!   file or directory's node pin, a channel endpoint's queued handles) runs
//!   after the `OBJECTS` lock is dropped (O3). A process belongs to its handles
//!   and its live threads, and [`reaper`] takes it apart once it has ended. If the
//!   last handle to a device ends its use, or goes while the device is reset, the
//!   reference of that handle stays until the end of the reset ([`device`]).
//! - **Context:** everything here runs in task or syscall context, never from
//!   interrupt or panic paths (H6). A fault ends its process here, because its
//!   thread was in user mode and so held no lock.

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, TableStats};
use object_arena::{Arena, ArenaError, ObjectId, Slab};
use spin::Once;
// The crate, and not the module below.
use ::wait_set::Watchers;

use crate::arch::user::UserEntry;
use crate::console;
use crate::filesystem;
use crate::ipc::{self, DetachedQueue, Endpoint};
use crate::memory::Pages;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, ThreadEnd, ThreadPlace, WaitList};
use crate::synchronization::{Lock, LockName};
use abi::version::Version;
use address_space::AddressSpace;
use device::{Device, Interrupt};
use jobs::{Charge, Charged, Job, JobId, Record, Root};
use memory_object::{Backing, MemoryObject};
use wait_set::WaitSet;
use word::WordWait;

pub(crate) mod address_space;
pub(crate) mod conditions;
pub(crate) mod device;
pub(crate) mod fault_port;
mod handles;
#[cfg(feature = "test-msg-call")]
pub(crate) use handles::cache_counts;
pub(crate) mod interrupt_entries;
pub(crate) mod jobs;
pub(crate) mod memory_object;
pub(crate) mod page_fault;
pub(crate) mod ports;
pub(crate) mod reaper;
pub(crate) mod wait;
pub(crate) mod wait_set;
pub(crate) mod word;

const SLAB_SLOTS: usize = 256;
const ARENA_SLABS: usize = 8;
pub(crate) const BOOT_OBJECT_SLOTS: usize = 1024;
pub(crate) const OBJECT_LIMIT: usize = ARENA_SLABS * SLAB_SLOTS;
type ObjectSlab = Slab<Charged<Object>, SLAB_SLOTS>;

/// Threads that a process has at once: created, live, and stopped until the
/// reaper has taken them. Capped at 256 until per-job quotas replace it.
pub(crate) const PROCESS_THREADS: usize = 256;
/// The arena that owns every kernel object.
pub(crate) struct ObjectArena {
    objects: Arena<Charged<Object>, ARENA_SLABS, SLAB_SLOTS>,
    vacant_backing: Option<Charge>,
    scheduler_vacant: Option<Charge>,
    stack_cache: Option<Charge>,
    root_backing: Option<Charge>,
    live_by_kind: [usize; ObjectKind::ALL.len()],
    #[cfg(feature = "qemu-test")]
    refuse_growth: bool,
    #[cfg(feature = "test-limits")]
    pub(crate) slab_stages: usize,
    job: Root,
    tickets: ::fault_port::Tickets,
    /// Stages one ticketed copy so physical aliases can overlap in any order.
    pub(crate) ticket_copy: [u8; abi::fault::MAX_MEMORY_COPY as usize],
}

/// A reserved place and its charge, kept together across holds.
#[must_use = "fill or cancel the reserved object slot"]
pub(crate) struct ObjectReservation {
    slot: object_arena::Reservation,
    charge: jobs::Reservation,
}

impl ObjectArena {
    #[cfg(feature = "test-limits")]
    pub(crate) const SLAB_BYTES: usize = ObjectSlab::BYTES;

    const SLOT_BYTES: usize = Arena::<Charged<Object>, ARENA_SLABS, SLAB_SLOTS>::SLOT_BYTES;

    pub(crate) fn has_free_slot(&self) -> bool {
        self.has_free_slots(1)
    }

    pub(crate) fn has_free_slots(&self, count: usize) -> bool {
        assert!(count <= SLAB_SLOTS, "an admission batch fits in one slab");
        if self.objects.has_free_slots(count) {
            return true;
        }
        #[cfg(feature = "qemu-test")]
        if self.refuse_growth {
            return false;
        }
        count <= self.objects.free_slots() + OBJECT_LIMIT - self.objects.capacity()
    }

    /// Prepares at most one slab before other fallible admission work.
    /// The callback can use the ledger, but must leave arena slots alone.
    pub(crate) fn ensure_slots<T>(
        &mut self,
        count: usize,
        prepare: impl FnOnce(&mut Self) -> Result<T, AxiomError>,
    ) -> Result<T, AxiomError> {
        if !self.has_free_slots(count) {
            return Err(AxiomError::OutOfMemory);
        }
        let slab = if self.objects.has_free_slots(count) {
            None
        } else {
            Some(self.stage_slab()?)
        };
        let slots = (self.objects.capacity(), self.objects.free_slots());
        let result = prepare(self);
        debug_assert_eq!(
            (self.objects.capacity(), self.objects.free_slots()),
            slots,
            "admission preparation must leave arena slots alone"
        );
        match (slab, &result) {
            (Some(slab), Ok(_)) => self.install_slab(slab),
            (Some(slab), Err(_)) => slab.discard_in(self),
            (None, _) => {}
        }
        result
    }

    fn stage_slab(&mut self) -> Result<jobs::Staged<ObjectSlab>, AxiomError> {
        let slab = self.stage(ObjectSlab::BYTES, || {
            crate::memory::heap::provision(ObjectSlab::BYTES, ObjectSlab::allocate)
                .map_err(|_| AxiomError::OutOfMemory)
        })?;
        #[cfg(feature = "test-limits")]
        {
            self.slab_stages += 1;
        }
        Ok(slab)
    }

    fn install_slab(&mut self, slab: jobs::Staged<ObjectSlab>) {
        let slab = slab.commit(self);
        self.objects.install(slab.value);
        self.add_vacant_backing(slab.charge);
    }

    // Both buckets use the root payer. Merging a committed charge keeps its
    // bytes in the ledger.
    fn add_vacant_backing(&mut self, charge: Charge) {
        if let Some(vacant) = &mut self.vacant_backing {
            vacant.merge(charge);
        } else {
            self.vacant_backing = Some(charge);
        }
    }

    fn add_scheduler_vacant(&mut self, charge: Charge) {
        if let Some(vacant) = &mut self.scheduler_vacant {
            vacant.merge(charge);
        } else {
            self.scheduler_vacant = Some(charge);
        }
    }

    pub(crate) fn install_boot_scheduler_slab(&mut self) -> Result<(), AxiomError> {
        let staged = self.stage(scheduler::Slab::BYTES, scheduler::stage_slab)?;
        let charged = staged.commit(self);
        if let Err(slab) = scheduler::publish_slab(charged.value) {
            drop(slab);
            self.give_back(charged.charge);
            return Err(AxiomError::Busy);
        }
        self.add_scheduler_vacant(charged.charge);
        Ok(())
    }

    #[cfg(feature = "test-smp-ipc")]
    pub(crate) fn reserve_scheduler_slot(
        &mut self,
    ) -> Result<(ThreadPlace, jobs::Reservation), AxiomError> {
        self.reserve_scheduler_slot_in(JobId::Root)
    }

    pub(crate) fn reserve_scheduler_slot_in(
        &mut self,
        job: JobId,
    ) -> Result<(ThreadPlace, jobs::Reservation), AxiomError> {
        if !scheduler::has_free_slot() {
            return Err(AxiomError::OutOfMemory);
        }
        if scheduler::needs_slab() {
            let staged = self.stage(scheduler::Slab::BYTES, scheduler::stage_slab)?;
            let charged = staged.commit(self);
            if let Err(slab) = scheduler::publish_slab(charged.value) {
                drop(slab);
                self.give_back(charged.charge);
                return Err(AxiomError::OutOfMemory);
            }
            self.add_scheduler_vacant(charged.charge);
        }
        let place = scheduler::allocate_slot()?;
        let vacant = self
            .scheduler_vacant
            .as_mut()
            .unwrap_or_else(|| panic!("every installed scheduler slot has backing"));
        vacant.give_back_part(
            job_accounting::Usage::memory(scheduler::THREAD_SLOT_BYTES),
            &mut self.job,
        );
        let reserved = self.reserve_charge_in(job, scheduler::THREAD_SLOT_BYTES);
        Ok((place, reserved))
    }

    pub(crate) fn cancel_scheduler_slot(
        &mut self,
        place: ThreadPlace,
        reserved: jobs::Reservation,
    ) {
        scheduler::release_created(place);
        let charge = self.commit_charge(reserved);
        self.return_scheduler_slot_charge(charge);
    }

    fn transfer_to_root(&mut self, charge: Charge) -> Charge {
        if charge.payer() == JobId::Root {
            return charge;
        }
        let bytes = charge.usage().memory;
        self.give_back(charge);
        let reserved = self.job.reserve(bytes);
        self.job.commit(reserved)
    }

    pub(crate) fn return_scheduler_slot_charge(&mut self, charge: Charge) {
        let charge = self.transfer_to_root(charge);
        self.add_scheduler_vacant(charge);
    }

    pub(crate) fn install_boot_stack_cache(&mut self) {
        let reserved = self.job.reserve(process::usermode::KERNEL_STACK_BYTES);
        let charge = self.job.commit(reserved);
        self.stack_cache = Some(charge);
    }

    pub(crate) fn reserve_kernel_stack_charge(
        &mut self,
        job: JobId,
        alloc: process::usermode::AllocatedStack,
    ) -> jobs::Reservation {
        if alloc.from_cache {
            self.give_back_stack_cache(process::usermode::KERNEL_STACK_BYTES);
        }
        self.reserve_charge_in(job, process::usermode::KERNEL_STACK_BYTES)
    }

    pub(crate) fn return_kernel_stack_charge(&mut self, slot: usize, charge: Charge) {
        if slot >= process::usermode::USER_STACK_SLOTS {
            self.give_back(charge);
            return;
        }
        let charge = self.transfer_to_root(charge);
        if let Some(cache) = &mut self.stack_cache {
            cache.merge(charge);
        } else {
            self.stack_cache = Some(charge);
        }
    }

    pub(crate) fn cancel_kernel_stack(&mut self, slot: usize, reserved: jobs::Reservation) {
        let charge = self.commit_charge(reserved);
        self.return_kernel_stack_charge(slot, charge);
        process::usermode::release_kernel_stack(slot);
    }

    pub(crate) fn give_back_stack_cache(&mut self, bytes: usize) {
        let cache = self
            .stack_cache
            .as_mut()
            .unwrap_or_else(|| panic!("every retained kernel stack has a bucket charge"));
        cache.give_back_part(job_accounting::Usage::memory(bytes), &mut self.job);
    }

    pub(crate) fn record_root_growth(&mut self, reserved: jobs::Reservation, old_bytes: usize) {
        let charge = self.commit_charge(reserved);
        let backing = self
            .root_backing
            .as_mut()
            .unwrap_or_else(|| panic!("the root registry has boot backing"));
        backing.merge(charge);
        backing.give_back_part(job_accounting::Usage::memory(old_bytes), &mut self.job);
    }

    fn count_kind(&mut self, kind: ObjectKind) -> &mut usize {
        let index = kind.index();
        self.live_by_kind
            .get_mut(index)
            .unwrap_or_else(|| panic!("every arena object has a known kind"))
    }

    #[cfg(any(
        feature = "test-delegate-negative",
        feature = "test-limits",
        feature = "test-smp-files",
        feature = "test-mem-program",
        feature = "test-spawn",
        feature = "test-stop",
        feature = "test-threads-negative",
        feature = "test-udev-negative",
        feature = "test-waitset",
        feature = "test-fs-negative",
        feature = "test-ipc",
        feature = "test-mem-negative",
        feature = "test-msg-negative",
        feature = "test-shm-negative",
    ))]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "test switch for one failure"
    )]
    pub(crate) fn refuse_growth(&mut self, refuse: bool) -> bool {
        core::mem::replace(&mut self.refuse_growth, refuse)
    }

    #[cfg(any(feature = "test-limits", feature = "test-stop"))]
    pub(crate) fn capacity(&self) -> usize {
        self.objects.capacity()
    }

    pub(crate) fn get(&self, id: ObjectId) -> Result<&Object, ArenaError> {
        self.objects.get(id).map(|entry| &entry.value)
    }

    pub(crate) fn get_mut(&mut self, id: ObjectId) -> Result<&mut Object, ArenaError> {
        self.objects.get_mut(id).map(|entry| &mut entry.value)
    }

    #[cfg(any(
        feature = "job-recount",
        feature = "test-linux-probe",
        feature = "test-linux-stop",
        feature = "test-performance",
        feature = "test-delegate-end",
        feature = "test-user-copy",
        feature = "thread-hooks"
    ))]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (ObjectId, &Object)> {
        self.objects.iter().map(|(id, entry)| (id, &entry.value))
    }

    pub(crate) fn retain(&mut self, id: ObjectId) -> Result<(), ArenaError> {
        self.objects.retain(id)
    }

    pub(crate) fn references(&self, id: ObjectId) -> Result<u32, ArenaError> {
        self.objects.references(id)
    }

    pub(crate) fn owner_job(&self, id: ObjectId) -> JobId {
        self.objects
            .get(id)
            .unwrap_or_else(|_| panic!("missing object for job lookup"))
            .charge
            .payer()
    }

    pub(crate) fn process_job(&self, id: ObjectId) -> Result<JobId, AxiomError> {
        Ok(self.get(id).map_err(arena_error)?.as_process()?.job)
    }

    #[cfg(feature = "test-jobs-root")]
    pub(crate) fn reserve(&mut self) -> Result<ObjectReservation, AxiomError> {
        self.reserve_in(JobId::Root)
    }

    pub(crate) fn reserve_in(&mut self, job: JobId) -> Result<ObjectReservation, AxiomError> {
        self.ensure_slots(1, |_| Ok(()))?;
        Ok(self.reserve_installed_in(job))
    }

    pub(crate) fn reserve_pair(&mut self, job: JobId) -> [ObjectReservation; 2] {
        assert!(
            self.objects.has_free_slots(2),
            "both object slots are ready"
        );
        [
            self.reserve_installed_in(job),
            self.reserve_installed_in(job),
        ]
    }

    pub(super) fn reserve_installed_in(&mut self, job: JobId) -> ObjectReservation {
        let slot = self
            .objects
            .reserve()
            .unwrap_or_else(|_| panic!("the checked object slot is ready"));
        let vacant = self
            .vacant_backing
            .as_mut()
            .unwrap_or_else(|| panic!("every installed slot has backing"));
        vacant.give_back_part(
            job_accounting::Usage::memory(Self::SLOT_BYTES),
            &mut self.job,
        );
        let charge = self.reserve_charge_in(job, Self::SLOT_BYTES);
        ObjectReservation { slot, charge }
    }

    pub(crate) fn fill_reserved(&mut self, reserved: ObjectReservation, value: Object) -> ObjectId {
        let charge = self.commit_charge(reserved.charge);
        *self.count_kind(value.kind()) += 1;
        self.objects
            .fill_reserved(reserved.slot, Charged { value, charge })
    }

    pub(crate) fn cancel_reserved(&mut self, reserved: ObjectReservation) {
        self.objects.cancel_reserved(reserved.slot);
        let charge = self.commit_charge(reserved.charge);
        self.return_slot_charge(charge);
    }

    fn return_slot_charge(&mut self, charge: Charge) {
        let charge = self.transfer_to_root(charge);
        self.add_vacant_backing(charge);
    }

    pub(crate) fn insert(&mut self, value: Object) -> Result<ObjectId, AxiomError> {
        self.insert_in(JobId::Root, value)
    }

    pub(crate) fn insert_in(&mut self, job: JobId, value: Object) -> Result<ObjectId, AxiomError> {
        match self.reserve_in(job) {
            Ok(reserved) => Ok(self.fill_reserved(reserved, value)),
            Err(error) => {
                self.drop_unshared(value);
                Err(error)
            }
        }
    }

    pub(crate) fn release(&mut self, id: ObjectId) -> Result<Option<Object>, ArenaError> {
        let Some(Charged { value, charge }) = self.objects.release_with(id, |record| {
            if let Object::Channel(end) = &mut record.value {
                end.mark_closed();
            }
        })?
        else {
            return Ok(None);
        };
        self.return_slot_charge(charge);
        *self.count_kind(value.kind()) -= 1;
        Ok(Some(value))
    }

    /// Drops a record that has no remaining references or work to finalize.
    pub(crate) fn drop_unshared(&mut self, object: Object) {
        match object {
            Object::Process(mut process) => {
                let [record] = process.as_mut();
                let handles = {
                    let mut state = record.lock_handles();
                    state.local.release_chunks(self);
                    core::mem::take(&mut state.handles)
                };
                handles.discard(self);
                assert_eq!(alloc::sync::Arc::strong_count(&record.control), 1);
                process.free_in(self);
            }
            Object::Thread(mut thread) => {
                let [record] = thread.as_mut();
                if let Some(fault) = record.fault.take() {
                    fault.free_in(self);
                }
                assert!(
                    record.stack_charge.is_none() && record.slot_charge.is_none(),
                    "the thread must return its stack and scheduler slot first"
                );
                thread.free_in(self);
            }
            Object::WaitSet(set) => set.free_in(self),
            Object::AddressSpace(space) => space.discard_unshared(self),
            Object::Memory(memory) => {
                assert!(memory.pages().is_none(), "dropping owned pages in OBJECTS");
            }
            Object::Channel(endpoint) => endpoint.discard_unshared(self),
            Object::Job(job) => jobs::finish_released(self, job),
            Object::Console
            | Object::KernelTask
            | Object::Heap
            | Object::File(_)
            | Object::Directory(_)
            | Object::NetDevice(_)
            | Object::DevicesRoot
            | Object::MediatedPorts
            | Object::Device(_)
            | Object::Interrupt(_)
            | Object::FaultPort(_) => drop(object),
        }
    }
}

/// A process's handle table.
pub(crate) use handles::{
    CallCleanup, HandleControl, HandleState, MEMBER_CHUNK, MemberIndex, ProcessHandles,
    ProcessLocal,
};

/// An open-file description and the thread place that has its turn.
pub(crate) struct File {
    pub(crate) description: vfs::OpenFile,
    pub(crate) turn_owner: ThreadPlace,
    pub(crate) turn_waiters: WaitList,
}

/// An owning reference, including the rights to withdraw if it is a handle.
#[derive(Clone, Copy)]
pub(crate) struct HandleRef {
    id: ObjectId,
    rights: Rights,
    /// A message or a reply had it. If it names an endpoint, that one counts as queued
    /// until the hold that drops this reference (X5).
    is_queued: bool,
}

impl HandleRef {
    pub(crate) const fn id(self) -> ObjectId {
        self.id
    }

    pub(crate) const fn new(id: ObjectId, rights: Rights) -> Self {
        Self {
            id,
            rights,
            is_queued: false,
        }
    }

    /// The reference of a handle in a message that was in a queue, or in a reply that has
    /// arrived.
    pub(crate) const fn queued(id: ObjectId, rights: Rights) -> Self {
        Self {
            id,
            rights,
            is_queued: true,
        }
    }

    const fn bare(id: ObjectId) -> Self {
        Self::new(id, Rights::NONE)
    }
}

/// A kernel object.
pub(crate) enum Object {
    Console,
    /// The kernel shell task.
    KernelTask,
    /// The kernel heap, as a memory region.
    Heap,
    /// Beside the arena, because it is far larger than most records, and the others
    /// would need as much room, also on a stack when they move.
    Process(Record<Process>),
    /// Beside the arena for the same reason.
    Thread(Record<Thread>),
    AddressSpace(AddressSpace),
    /// A memory object (ADR 0045).
    Memory(MemoryObject),
    /// An open-file description; it pins its node.
    File(File),
    /// An open directory; it pins its node.
    Directory(vfs::NodeId),
    /// One end of a channel, with the messages sent to it.
    Channel(Endpoint),
    /// The network device, with the entries that watch it. The driver itself is
    /// `devices::net`'s.
    NetDevice(Watchers),
    /// Beside the arena, like a process.
    WaitSet(Record<WaitSet>),
    /// The list of all devices. It names no state of its own.
    #[cfg_attr(
        not(any(
            feature = "test-udev-blk",
            feature = "test-udev-driver",
            feature = "test-udev-reset",
            feature = "test-udev-negative",
            feature = "test-udev-restart",
            feature = "test-udev-set",
            feature = "test-udev-stop"
        )),
        expect(dead_code, reason = "only test images hand it out")
    )]
    DevicesRoot,
    /// The serial receiver, with ownership tied to an interrupt object.
    #[cfg_attr(
        not(feature = "test-udev-negative"),
        expect(dead_code, reason = "only a test image hands it out")
    )]
    MediatedPorts,
    /// One assigned device; its state is the registry's.
    Device(Device),
    /// One interrupt of an assigned device; its count is the backend's.
    Interrupt(Interrupt),
    FaultPort(fault_port::Port),
    #[cfg_attr(
        not(feature = "test-jobs-root"),
        expect(dead_code, reason = "until job system calls land")
    )]
    Job(Record<Job>),
}

// The arena has room for `OBJECT_LIMIT` of these.
const _: () = assert!(size_of::<Object>() <= 96);

impl Object {
    pub(crate) fn kind(&self) -> ObjectKind {
        match self {
            Self::Console => ObjectKind::Console,
            Self::KernelTask => ObjectKind::Task,
            Self::Heap | Self::Memory(_) => ObjectKind::MemoryRegion,
            Self::Process(_) => ObjectKind::Process,
            Self::Thread(_) => ObjectKind::Thread,
            Self::AddressSpace(_) => ObjectKind::AddressSpace,
            Self::File(_) => ObjectKind::File,
            Self::Directory(_) => ObjectKind::Directory,
            Self::Channel(_) => ObjectKind::Channel,
            Self::NetDevice(_) => ObjectKind::NetDevice,
            Self::WaitSet(_) => ObjectKind::WaitSet,
            Self::DevicesRoot => ObjectKind::DevicesRoot,
            Self::MediatedPorts => ObjectKind::MediatedPorts,
            Self::Device(_) => ObjectKind::Device,
            Self::Interrupt(_) => ObjectKind::Interrupt,
            Self::FaultPort(_) => ObjectKind::FaultPort,
            Self::Job(_) => ObjectKind::Job,
        }
    }

    /// Checks that this is the console.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_console(&self) -> Result<(), AxiomError> {
        let Self::Console = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(())
    }

    /// The process.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_process(&self) -> Result<&Process, AxiomError> {
        let Self::Process(process) = self else {
            return Err(AxiomError::WrongKind);
        };

        let [process] = process.as_ref();
        Ok(process)
    }

    /// The process, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_process_mut(&mut self) -> Result<&mut Process, AxiomError> {
        let Self::Process(process) = self else {
            return Err(AxiomError::WrongKind);
        };

        let [process] = process.as_mut();
        Ok(process)
    }

    /// The thread.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_thread(&self) -> Result<&Thread, AxiomError> {
        let Self::Thread(thread) = self else {
            return Err(AxiomError::WrongKind);
        };

        let [thread] = thread.as_ref();
        Ok(thread)
    }

    /// The thread, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_thread_mut(&mut self) -> Result<&mut Thread, AxiomError> {
        let Self::Thread(thread) = self else {
            return Err(AxiomError::WrongKind);
        };

        let [thread] = thread.as_mut();
        Ok(thread)
    }

    /// The live address space.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object and `NotFound` after the process ends.
    pub(crate) fn as_address_space(
        &self,
    ) -> Result<crate::synchronization::LockGuard<'_, address_space::SpaceState>, AxiomError> {
        let Self::AddressSpace(space) = self else {
            return Err(AxiomError::WrongKind);
        };

        let state = space.lock();
        state.check_live()?;
        Ok(state)
    }

    /// The memory object.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object, the kernel heap included.
    pub(crate) fn as_memory(&self) -> Result<&MemoryObject, AxiomError> {
        let Self::Memory(memory) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(memory)
    }

    /// The open-file description.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_file(&self) -> Result<&vfs::OpenFile, AxiomError> {
        let Self::File(file) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(&file.description)
    }

    /// The open-file description, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_file_mut(&mut self) -> Result<&mut vfs::OpenFile, AxiomError> {
        let Self::File(file) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(&mut file.description)
    }

    /// The node behind an open file or directory.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_node(&self) -> Result<vfs::NodeId, AxiomError> {
        match self {
            Self::File(file) => Ok(file.description.node()),
            Self::Directory(node) => Ok(*node),
            Self::Console
            | Self::KernelTask
            | Self::Heap
            | Self::Process(_)
            | Self::Thread(_)
            | Self::AddressSpace(_)
            | Self::Memory(_)
            | Self::Channel(_)
            | Self::NetDevice(_)
            | Self::WaitSet(_)
            | Self::MediatedPorts
            | Self::DevicesRoot
            | Self::Device(_)
            | Self::FaultPort(_)
            | Self::Job(_)
            | Self::Interrupt(_) => Err(AxiomError::WrongKind),
        }
    }

    /// The device.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_device(&self) -> Result<&Device, AxiomError> {
        let Self::Device(device) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(device)
    }

    /// The interrupt of a device.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_interrupt(&self) -> Result<&Interrupt, AxiomError> {
        let Self::Interrupt(interrupt) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(interrupt)
    }

    /// The wait set, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_wait_set_mut(&mut self) -> Result<&mut WaitSet, AxiomError> {
        let Self::WaitSet(set) = self else {
            return Err(AxiomError::WrongKind);
        };

        let [set] = set.as_mut();
        Ok(set)
    }

    /// The entries of wait sets that watch this object. `None` if no set can.
    pub(crate) fn watchers(&mut self) -> Option<&mut Watchers> {
        match self {
            Self::Process(process) => {
                let [process] = process.as_mut();
                Some(&mut process.watchers)
            }
            Self::Thread(thread) => {
                let [thread] = thread.as_mut();
                Some(&mut thread.watchers)
            }
            Self::Channel(endpoint) => Some(endpoint.watchers()),
            Self::NetDevice(watchers) => Some(watchers),
            Self::Device(device) => Some(&mut device.watchers),
            Self::Interrupt(interrupt) => Some(&mut interrupt.watchers),
            Self::FaultPort(port) => Some(&mut port.watchers),
            Self::Job(job) => {
                let [job] = job.as_mut();
                Some(&mut job.watchers)
            }
            Self::Console
            | Self::KernelTask
            | Self::Heap
            | Self::AddressSpace(_)
            | Self::Memory(_)
            | Self::File(_)
            | Self::Directory(_)
            | Self::WaitSet(_)
            | Self::MediatedPorts
            | Self::DevicesRoot => None,
        }
    }

    /// The channel endpoint.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_channel(&self) -> Result<&Endpoint, AxiomError> {
        let Self::Channel(endpoint) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(endpoint)
    }

    /// The channel endpoint, to change it.
    ///
    /// # Errors
    ///
    /// `WrongKind` for any other object.
    pub(crate) fn as_channel_mut(&mut self) -> Result<&mut Endpoint, AxiomError> {
        let Self::Channel(endpoint) = self else {
            return Err(AxiomError::WrongKind);
        };

        Ok(endpoint)
    }
}

/// A user process: its own handle table, and one reference each to its address
/// space and to its created and live threads. Each live thread holds a
/// reference to it in turn, until the thread has stopped.
pub(crate) struct Process {
    pub job: JobId,
    pub control: HandleControl,
    /// `None` once the teardown has released it. No thread is left then.
    pub address_space: Option<ObjectId>,
    pub state: ProcessState,
    /// Whether the first thread started, including after the process ends.
    pub started: bool,
    /// The ABI version its program was built for, which decides the calls and
    /// the rights it can name.
    pub version: Version,
    pub label: u64,
    pub name: abi::process::Name,
    pub outlives_handles: bool,
    /// Fixed at creation. A foreign process has no handle table and reports its
    /// traps and starts to its fault port.
    pub is_foreign: bool,
    /// Granted by the kernel only to named boot programs; never inherited.
    pub can_create_foreign: bool,
    /// Threads that wait until it is settled, or until it is gone.
    pub waiters: WaitList,
    pub watchers: Watchers,
    /// Entries that its wait sets have room for.
    pub set_entries: u16,
    /// Closed wait sets of this process currently on the wait-set reaper list.
    pub closing_sets: u16,
    pub(crate) ports: ports::Ranges,
    pub teardown: reaper::Teardown,
    pub faults: ::fault_port::ProcessRecord,
    pub fault_binding: Option<::fault_port::PortId>,
}

pub(crate) const PROCESS_BYTES: usize = size_of::<Process>() + handles::CONTROL_BYTES;

impl Process {
    pub(crate) fn lock_handles(&self) -> crate::synchronization::LockGuard<'_, HandleState> {
        self.control.lock()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessState {
    /// Created, not yet run.
    Ready,
    /// Its first thread was started.
    Running,
    /// Its program ended it. Threads can still be on their way to a stop.
    Finished(UserReturn),
    /// A process handle ended it explicitly or closed last.
    Killed,
}

/// A thread of a process. Once started, its saved kernel context lives on the
/// slot's kernel stack and in the scheduler.
pub(crate) struct Thread {
    /// The owner, with no reference after this thread has stopped.
    pub process: ObjectId,
    pub fault_binding: Option<::fault_port::PortId>,
    pub last_receiver: Option<::fault_port::PortId>,
    pub fault_waiters: WaitList,
    /// Reserved while this thread has a kernel stack slot.
    pub fault: Option<Record<fault_port::Saved>>,
    pub stack_charge: Option<Charge>,
    pub slot_charge: Option<Charge>,
    /// Where the first thread of a process enters its program. `None` for every
    /// other one, which gets its entry from `thread_start`.
    pub first_entry: Option<UserEntry>,
    /// The index of its place. Tests read it after the thread has stopped.
    #[cfg(feature = "qemu-test")]
    pub slot: usize,
    /// Its generational place in the scheduler, until it stops.
    pub place: ThreadPlace,
    /// Its slot in the owning process's member table, checked against its id on each use.
    pub member_index: MemberIndex,
    /// Its place in the fixed boot kernel stack pool, until it stops.
    pub stack_slot: usize,
    pub state: ThreadLife,
    /// Copied from the owning process at creation so checks stay the same after
    /// the process is gone.
    pub is_foreign: bool,
    pub label: u64,
    pub name: abi::process::Name,
    pub limits: mapping_table::Span,
    /// Threads that wait for its end.
    pub waiters: WaitList,
    pub watchers: Watchers,
    /// Its wait for a word, from the registration until the thread has seen how
    /// the wait ended. A stopped thread has none.
    pub word: Option<WordWait>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThreadLife {
    /// Not started. It is not in the scheduler.
    Created,
    /// Started and not stopped, with or without a mark.
    Live,
    /// It never runs again, and its slot is free.
    Stopped(ThreadEnd),
}

/// Both tables have no slots until [`init`] makes them on the heap, so the
/// kernel image holds neither.
struct Objects {
    arena: ObjectArena,
    kernel: ProcessHandles,
    turns: filesystem::turn::Waiters,
}

static OBJECTS: Lock<Objects> = Lock::new(
    LockName::Objects,
    Objects {
        arena: ObjectArena {
            objects: Arena::empty(),
            vacant_backing: None,
            scheduler_vacant: None,
            stack_cache: None,
            root_backing: None,
            live_by_kind: [0; ObjectKind::ALL.len()],
            #[cfg(feature = "qemu-test")]
            refuse_growth: false,
            #[cfg(feature = "test-limits")]
            slab_stages: 0,
            job: Root::new(),
            tickets: ::fault_port::Tickets::new(),
            ticket_copy: [0; abi::fault::MAX_MEMORY_COPY as usize],
        },
        kernel: ProcessHandles::empty(),
        turns: filesystem::turn::Waiters::new(),
    },
);

/// Handles the kernel holds for its own objects, to delegate later.
#[cfg_attr(
    not(feature = "qemu-test"),
    expect(
        dead_code,
        reason = "only the console is delegated so far; tests read the others"
    )
)]
pub(crate) struct BootHandles {
    pub console: Handle,
    pub shell: Handle,
    pub heap: Handle,
    /// The file system's root directory.
    pub root: Handle,
}

static BOOT_HANDLES: Once<BootHandles> = Once::new();

/// The kernel's handle to the network device object, once one is bound
/// Only the kernel holds it; it hands it out by delegation.
static NET_DEVICE: Once<Handle> = Once::new();

/// Registers the network device object, once, after `devices::init` bound
/// a device.
pub(crate) fn register_net_device() -> Result<Handle, AxiomError> {
    if let Some(handle) = NET_DEVICE.get() {
        return Ok(*handle);
    }
    let handle = register(
        &mut OBJECTS.lock(),
        Object::NetDevice(Watchers::EMPTY),
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
    )?;
    Ok(*NET_DEVICE.call_once(|| handle))
}

/// The kernel's handle to the network device, if one is bound.
pub(crate) fn net_device() -> Option<Handle> {
    NET_DEVICE.get().copied()
}

pub(crate) fn arena_error(error: ArenaError) -> AxiomError {
    match error {
        ArenaError::Stale => AxiomError::InvalidHandle,
        ArenaError::Full | ArenaError::TooManyReferences => AxiomError::OutOfMemory,
    }
}

/// Stores a memory object that holds `pages`, with one reference. Without a
/// free slot the pages stay where they are, so the caller, who keeps them
/// outside the hold, frees them after it (O3).
///
/// # Errors
///
/// `OutOfMemory` if every slot is in use.
pub(crate) fn insert_memory(
    arena: &mut ObjectArena,
    pages: &mut Option<Pages>,
) -> Result<ObjectId, AxiomError> {
    let Some(staged) = pages.as_ref() else {
        return Err(AxiomError::OutOfMemory);
    };
    let reserved = arena.reserve_in(staged.payer())?;
    let mut pages = pages
        .take()
        .unwrap_or_else(|| panic!("the pages are staged"));
    pages.commit(arena);
    let memory = MemoryObject::new(Backing::Pages(pages));
    Ok(arena.fill_reserved(reserved, Object::Memory(memory)))
}

/// Whether this CPU holds the object lock. Only a debug build knows.
#[cfg(debug_assertions)]
pub(crate) fn is_held_here() -> bool {
    OBJECTS.is_held_here()
}

/// Makes the tables and registers the boot objects (the console, the shell task,
/// the heap, and the file system's root directory). Runs once, after memory and
/// `filesystem::init`, and before the shell.
pub(crate) fn init() -> Result<(), AxiomError> {
    if BOOT_HANDLES.get().is_some() {
        return Err(AxiomError::Busy);
    }
    let root = filesystem::open_root()?;
    let result = init_with_root(root);
    if result.is_err() {
        filesystem::close(root);
    }
    result
}

fn init_with_root(root: vfs::NodeId) -> Result<(), AxiomError> {
    let mut objects = OBJECTS.lock();
    for _ in 0..BOOT_OBJECT_SLOTS / SLAB_SLOTS {
        let slab = objects.arena.stage_slab()?;
        objects.arena.install_slab(slab);
    }
    let root_bytes = crate::memory::root_registry_bytes();
    let root_reserved = objects.arena.reserve_charge(root_bytes);
    objects.arena.root_backing = Some(objects.arena.commit_charge(root_reserved));

    let console = register(
        &mut objects,
        Object::Console,
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
    )?;
    let shell = register(
        &mut objects,
        Object::KernelTask,
        Rights::READ | Rights::ADMIN,
    )?;
    let heap = register(&mut objects, Object::Heap, Rights::READ | Rights::WRITE)?;
    let root = register(
        &mut objects,
        Object::Directory(root),
        Rights::READ | Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
    )?;
    BOOT_HANDLES.call_once(|| BootHandles {
        console,
        shell,
        heap,
        root,
    });
    Ok(())
}

/// Inserts a boot object into the arena and the kernel table, and checks
/// that its new handle resolves to it with every granted right.
fn register(objects: &mut Objects, object: Object, rights: Rights) -> Result<Handle, AxiomError> {
    let kind = object.kind();
    if !objects.arena.has_free_slot() {
        return Err(AxiomError::OutOfMemory);
    }
    objects.kernel.check_room(1)?;
    objects
        .arena
        .ensure_slots(1, |arena| objects.kernel.ensure(arena, 1))?;
    let id = objects.arena.insert(object)?;
    let handle = objects.kernel.insert(Access::new(kind, rights), id)?;
    if objects.kernel.get(handle, Access::new(kind, rights))? != id {
        return Err(AxiomError::InvalidHandle);
    }
    Ok(handle)
}

/// The kernel's bootstrap handles, once `init` has run.
pub(crate) fn boot_handles() -> Option<&'static BootHandles> {
    BOOT_HANDLES.get()
}

/// Kernel handle-table statistics and live objects per kind.
pub(crate) struct Stats {
    pub handles: TableStats,
    pub live_objects: usize,
    #[cfg_attr(
        not(feature = "qemu-test"),
        expect(dead_code, reason = "read by the test cases")
    )]
    live_by_kind: [usize; ObjectKind::ALL.len()],
}

impl Stats {
    #[cfg(feature = "qemu-test")]
    pub(crate) fn live(&self, kind: ObjectKind) -> usize {
        let counts = ObjectKind::ALL.iter().zip(&self.live_by_kind);
        for (counted, &count) in counts {
            if *counted == kind {
                return count;
            }
        }

        0
    }
}

/// References held on the object behind a kernel handle (test kernels).
#[cfg(feature = "qemu-test")]
pub(crate) fn references(handle: Handle) -> Result<u32, AxiomError> {
    let objects = OBJECTS.lock();
    let (_, _, id) = objects.kernel.resolve(handle)?;
    objects.arena.references(id).map_err(arena_error)
}

/// Statistics (no indices, generations, or addresses).
pub(crate) fn stats() -> Stats {
    let objects = OBJECTS.lock();
    let live_by_kind = objects.arena.live_by_kind;
    Stats {
        handles: objects.kernel.stats(),
        live_objects: live_by_kind.iter().sum(),
        live_by_kind,
    }
}

/// Runs `f` with the arena and the kernel table, under the `OBJECTS` lock.
/// Returns ids whose references `f` gave up, for `release` after the lock.
pub(crate) fn with_objects<R>(f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> R) -> R {
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::before_competing_lock();
    let mut objects = OBJECTS.lock();
    let Objects { arena, kernel, .. } = &mut *objects;
    f(arena, kernel)
}

/// One hold that changes an owner or the waiters for file turns.
pub(crate) fn with_turns<R>(
    f: impl FnOnce(&mut ObjectArena, &mut filesystem::turn::Waiters) -> R,
) -> R {
    let mut objects = OBJECTS.lock();
    let Objects { arena, turns, .. } = &mut *objects;
    f(arena, turns)
}

/// Inserts the result of a checked delegation and takes its reference.
pub(crate) fn delegate_resolved(
    arena: &mut ObjectArena,
    resolved: (Access, ObjectId),
    destination: &mut ProcessHandles,
) -> Result<Handle, AxiomError> {
    let (access, object) = resolved;
    check_copy(arena, object, access.rights)?;
    destination.ensure(arena, 1)?;
    let handle = destination.insert(access, object)?;
    if let Err(error) = arena.retain(object) {
        undo_insert(destination, handle);
        return Err(arena_error(error));
    }

    ipc::add_copy(arena, (object, access.rights), ipc::ReferencePlace::Table);
    Ok(handle)
}

/// Closes a handle that `insert` returned a moment ago, to undo it when a
/// later step fails. The handle cannot be stale, so a failure here breaks
/// the table's invariants and is only reported.
pub(crate) fn undo_insert(handles: &mut ProcessHandles, handle: Handle) {
    if let Err(error) = handles.close_unpublished(handle) {
        console::log(format_args!(
            "objects: undoing a handle insert failed: {error:?}\n"
        ));
    }
}

/// A copy can neither duplicate a native channel reader nor create a second
/// receiver of a fault port.
pub(crate) fn check_copy(
    arena: &ObjectArena,
    id: ObjectId,
    rights: Rights,
) -> Result<(), AxiomError> {
    if rights.contains(Rights::READ) && matches!(arena.get(id), Ok(Object::FaultPort(_))) {
        return Err(AxiomError::AccessDenied);
    }

    ipc::check_channel_copy(arena, id, rights)
}

/// Gives back a reference that was just taken or created, to undo it when a
/// later step fails. It drops an object whose last reference this was
/// without finalizing it, so the object must hold nothing to undo: an
/// endpoint with an empty queue, or a file whose pin the caller releases.
pub(crate) fn drop_reference(arena: &mut ObjectArena, id: ObjectId) {
    match arena.release(id) {
        Ok(Some(mut object)) => {
            drain_wait_lists(&mut object);
            arena.drop_unshared(object);
        }
        Ok(None) => {}
        Err(error) => {
            console::log(format_args!(
                "objects: giving back a reference to {id:?} failed: {error:?}\n"
            ));
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TakeHandle {
    Close,
    Transfer { rights: Rights, queued: bool },
}

/// Takes a handle out of the table of the process `owner`, or of the kernel if
/// there is none, and with it the entries of wait sets that name it (W2). The
/// caller gets the reference. Every handle that a call or a teardown takes out
/// passes here. One that only undoes an insert has no entries.
///
/// # Errors
///
/// `InvalidHandle` if the handle is stale.
pub(crate) fn take_handle(
    arena: &mut ObjectArena,
    handles: &mut ProcessHandles,
    (handle, owner, action): (Handle, Option<(ObjectId, &ProcessLocal)>, TakeHandle),
) -> Result<(HandleRef, Option<DetachedQueue>, Rights), AxiomError> {
    let (kind, rights, id) = handles.resolve(handle)?;
    let channel = ipc::endpoint(arena, id)
        .and_then(|end| end.pair_owner().ok().map(|pair| (pair, end.peer())));
    let mut pair = channel.as_ref().map(|(owner, peer)| (owner.lock(), *peer));
    #[cfg(feature = "test-smp-ipc")]
    let ticket = pair.as_ref().map(|(pair, _)| pair.ticket());
    handles.close(arena, handle)?;
    if let Some((_, local)) = owner
        && kind == ObjectKind::Channel
        && rights.contains(Rights::READ)
        && let Some((pair, _)) = &mut pair
    {
        ipc::calls::revoke(pair, (local, handle));
    }
    let Some((mut pair, peer)) = pair.take() else {
        if let Some((owner, _)) = owner {
            wait_set::forget(arena, owner, (handle, id));
        }
        return Ok((HandleRef::new(id, rights), None, Rights::NONE));
    };
    let lost = match action {
        TakeHandle::Close => {
            if arena.references(id) == Ok(1) {
                pair.here_mut().closed = true;
            }
            rights
        }
        TakeHandle::Transfer {
            rights: kept,
            queued,
        } => {
            if queued {
                pair.here_mut().enter_queue();
            }
            rights.difference(kept)
        }
    };
    let queue = pair.lose_rights((id, peer), (lost, None));
    let lost = pair.last_rights_lost(lost);
    if matches!(action, TakeHandle::Close) {
        pair.wake_loss(lost);
    }
    #[cfg(feature = "test-smp-ipc")]
    if let Some(ticket) = ticket {
        pair.check_commit(ticket);
    }
    drop(pair);
    if let Some((owner, _)) = owner {
        wait_set::forget(arena, owner, (handle, id));
    }
    if matches!(action, TakeHandle::Close) {
        ipc::signal_loss(arena, peer, lost);
    }
    Ok((HandleRef::bare(id), queue, lost))
}

pub(crate) fn release_taken(
    arena: &mut ObjectArena,
    (reference, queue, _): (HandleRef, Option<DetachedQueue>, Rights),
    dropper: Option<ObjectId>,
) -> Released {
    let mut released = release_in(arena, reference, dropper);
    if queue.is_some() {
        assert!(
            released.queue.is_none(),
            "the native close already detached its queue"
        );
        released.queue = queue;
    }
    released
}

/// Closes an entry in the kernel table and withdraws its rights in this hold.
///
/// # Errors
///
/// `InvalidHandle` if the handle is stale.
pub(crate) fn close_handle(
    arena: &mut ObjectArena,
    handles: &mut ProcessHandles,
    handle: Handle,
) -> Result<Released, AxiomError> {
    let reference = take_handle(arena, handles, (handle, None, TakeHandle::Close))?;
    Ok(release_taken(arena, reference, None))
}

#[cfg(feature = "qemu-test")]
pub(crate) fn close_process_handle(
    arena: &mut ObjectArena,
    owner: ObjectId,
    handle: Handle,
) -> Result<Released, AxiomError> {
    let reference = process::with_handle_state(arena, owner, |arena, state| {
        take_handle(
            arena,
            &mut state.handles,
            (handle, Some((owner, &state.local)), TakeHandle::Close),
        )
    })?;
    Ok(release_taken(arena, reference, Some(owner)))
}

/// Closes a handle in the kernel's table. If it was the last handle to a
/// process, the kernel thread runs the teardown and lets user threads run in
/// between, so that the process is gone when this returns.
///
/// # Errors
///
/// `InvalidHandle` if the handle is stale.
pub(crate) fn close_kernel_handle(handle: Handle) -> Result<(), AxiomError> {
    let released = with_objects(|arena, handles| close_handle(arena, handles, handle))?;
    match released.finish() {
        Some(Ending::Process(process)) => reaper::drive_until_gone(process),
        Some(Ending::DevicePorts(ports)) => ports.complete(),
        Some(Ending::WaitSet(_)) | None => {}
    }
    Ok(())
}

/// What lost its last handle and is not gone yet. The reaper sees to its end.
#[derive(Clone, Copy)]
pub(crate) enum Ending {
    Process(ObjectId),
    /// A wait set, which is on the list of the closed ones.
    WaitSet(ObjectId),
    /// Port withdrawal can finish on a closing thread outside the object lock.
    DevicePorts(device::PortWithdrawal),
}

/// What a released reference kept alive. It is destroyed after the hold (O3).
#[must_use = "the object and the queue still have to be destroyed"]
pub(crate) struct Released {
    object: Option<Object>,
    queue: Option<DetachedQueue>,
    ending: Option<Ending>,
    space: Option<address_space::SpaceState>,
}

impl Released {
    pub(super) const NOTHING: Self = Self {
        object: None,
        queue: None,
        ending: None,
        space: None,
    };

    /// Destroys the object and the messages, and what only they kept alive.
    /// Returns what lost its last handle here and is not gone yet, if there is
    /// such an object.
    pub(crate) fn finish(self) -> Option<Ending> {
        let ending = self.ending;
        self.destroy(None);
        ending
    }

    /// The same for a step in the teardown of the process `ending`. A process whose
    /// last handle was in the messages is linked to it.
    fn finish_for(self, ending: ObjectId) {
        self.destroy(Some(ending));
    }

    fn destroy(self, ending: Option<ObjectId>) {
        if let Some(space) = self.space {
            space.destroy();
        }
        if self.object.is_some() || self.queue.is_some() {
            release_all((self.object, self.queue), ending);
        }
    }
}

/// Drops one reference and the rights it carried. `dropper` counts only for a
/// process. A call drives the queue it detaches before returning.
pub(crate) fn release_in(
    arena: &mut ObjectArena,
    reference: HandleRef,
    dropper: Option<ObjectId>,
) -> Released {
    release_reference(arena, reference, ReleaseOrigin::Call(dropper))
}

/// One reference in a process teardown. Nested releases keep its completion.
fn release_for(arena: &mut ObjectArena, reference: HandleRef, process: ObjectId) -> Released {
    release_reference(arena, reference, ReleaseOrigin::Teardown(process))
}

enum ReleaseOrigin {
    Call(Option<ObjectId>),
    Teardown(ObjectId),
}

/// An endpoint counts as queued until this hold. If it goes with this reference,
/// its own queue leaves in the same hold.
fn release_reference(
    arena: &mut ObjectArena,
    HandleRef {
        id,
        rights,
        is_queued,
    }: HandleRef,
    origin: ReleaseOrigin,
) -> Released {
    let (dropper, completion) = match origin {
        ReleaseOrigin::Call(dropper) => (dropper, None),
        ReleaseOrigin::Teardown(process) => (Some(process), Some(process)),
    };

    if arena
        .get(id)
        .is_ok_and(|object| object.as_process().is_ok())
    {
        let process = reaper::drop_handle(arena, id, dropper).then_some(Ending::Process(id));
        return Released {
            ending: process,
            ..Released::NOTHING
        };
    }

    if wait_set::drop_last_handle(arena, id) {
        return Released {
            ending: Some(Ending::WaitSet(id)),
            ..Released::NOTHING
        };
    }

    if let Some(released) = device::drop_last_handle(arena, id) {
        return released;
    }

    device::close_if_last_handle(arena, id);
    process::stop_if_last_handle(arena, id);
    fault_port::withdraw_receiver(arena, id, rights);
    let queue = ipc::remove_rights(
        arena,
        (
            id,
            rights,
            if is_queued {
                ipc::ReferencePlace::Queue
            } else {
                ipc::ReferencePlace::Table
            },
        ),
        completion,
    );
    release_object(arena, id, queue)
}

fn release_object(arena: &mut ObjectArena, id: ObjectId, queue: Option<DetachedQueue>) -> Released {
    let mut object = arena.release(id).unwrap_or_else(|error| {
        console::log(format_args!(
            "objects: release of {id:?} failed: {error:?}\n"
        ));
        None
    });
    if let Some(object) = object.as_mut() {
        drain_wait_lists(object);
        if let Some(watchers) = object.watchers() {
            assert_unwatched(watchers);
        }
    }
    if let Some(Object::Job(job)) = object {
        jobs::finish_released(arena, job);
        return Released {
            queue,
            ..Released::NOTHING
        };
    }
    Released {
        object,
        queue,
        ..Released::NOTHING
    }
}

/// Drains every `WaitList` owned by `object` under its lock before `object`
/// leaves the arena and its storage is freed.
fn drain_wait_lists(object: &mut Object) {
    match object {
        Object::AddressSpace(space) => space.lock().wake_all_waiters(),
        Object::Memory(memory) => memory.word_waiters.wake_all(),
        Object::Process(process) => {
            let [process] = process.as_mut();
            process.waiters.wake_all();
        }
        Object::Thread(thread) => {
            let [thread] = thread.as_mut();
            WaitList::wake_all_many(&mut [&mut thread.waiters, &mut thread.fault_waiters]);
        }
        Object::FaultPort(port) => {
            WaitList::wake_all_many(&mut [&mut port.readable, &mut port.closed]);
        }
        Object::Device(device) => device.waiters.wake_all(),
        Object::Interrupt(interrupt) => interrupt.waiters.wake_all(),
        Object::WaitSet(set) => {
            let [set] = set.as_mut();
            set.waiters.wake_all();
        }
        Object::Job(job) => {
            let [job] = job.as_mut();
            job.waiters.wake_all();
        }
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::File(_)
        | Object::Directory(_)
        | Object::Channel(_)
        | Object::NetDevice(_)
        | Object::DevicesRoot
        | Object::MediatedPorts => {}
    }
}

/// Checks that no entry of a wait set names an object that is gone.
///
/// # Panics
///
/// If one does (W2).
fn assert_unwatched(watchers: &Watchers) {
    assert!(
        watchers.is_empty(),
        "an entry of a wait set outlives its handle (W2)"
    );
}

/// Drops a queue detached from a surviving endpoint. Its references still own their
/// rights, and the endpoints among them count as queued, until released here.
pub(crate) fn release_queue(queue: DetachedQueue) {
    release_all((None, Some(queue)), None);
}

/// Drops references that no handle held, such as the one a call took. None is
/// the last one of a process.
pub(crate) fn release(ids: &[ObjectId]) {
    for &id in ids {
        release_handle(HandleRef::bare(id));
    }
}

/// Drops a reference that a handle or a message held, outside a table.
/// Returns what lost its last handle.
pub(crate) fn release_handle(reference: HandleRef) -> Option<Ending> {
    with_objects(|arena, _| release_in(arena, reference, None)).finish()
}

/// Destroys an object and the contents of its queues in depth-first order.
/// One reference is released in each hold. The queue records retain the rest.
#[inline(never)]
fn release_all((object, queue): (Option<Object>, Option<DetachedQueue>), ending: Option<ObjectId>) {
    let mut pending = Releases::new(ending);
    pending.add(object, queue);

    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Release);

    while let Some((reference, completion)) = pending.pop() {
        let Released { object, queue, .. } = with_objects(|arena, _| match completion {
            Some(process) => release_for(arena, reference, process),
            None => release_in(arena, reference, None),
        });
        pending.add(object, queue);
    }
}

struct Releases {
    current: Option<DetachedQueue>,
    completion: Option<ObjectId>,
    #[cfg(feature = "test-smp-holds")]
    waiting: usize,
}

impl Releases {
    const fn new(completion: Option<ObjectId>) -> Self {
        Self {
            current: None,
            completion,
            #[cfg(feature = "test-smp-holds")]
            waiting: 0,
        }
    }

    fn add(&mut self, object: Option<Object>, queue: Option<DetachedQueue>) {
        let final_queue = object.and_then(|object| finalize(object, self.completion));
        assert!(
            final_queue.is_none() || queue.is_none(),
            "one endpoint cannot own two release queues"
        );
        let Some(mut queue) = final_queue.or(queue) else {
            return;
        };

        #[cfg(feature = "test-smp-holds")]
        {
            self.waiting += queue.references();
            crate::tests::smp_holds::release_waits(self.waiting);
        }
        #[cfg(feature = "test-jobs-root")]
        crate::tests::jobs_root::before_queue_link(&queue, self.current.as_ref());
        queue.link(self.current.take());
        self.current = Some(queue);
    }

    fn pop(&mut self) -> Option<(HandleRef, Option<ObjectId>)> {
        while let Some(queue) = &mut self.current {
            #[cfg(feature = "test-jobs-root")]
            crate::tests::jobs_root::before_queue_release(queue);
            if let Some(next) = queue.pop() {
                #[cfg(feature = "test-smp-holds")]
                {
                    self.waiting -= 1;
                }
                return Some(next);
            }
            self.current = self.current.take().and_then(DetachedQueue::free);
        }
        None
    }
}

/// Drops a reference that a mapping held.
pub(super) fn release_mapped(object: ObjectId) {
    let released = with_objects(|arena, _| {
        let mut released = arena.release(object);
        if let Ok(Some(Object::Memory(memory))) = &mut released {
            // Its waiters stay parked. The last step of the unmap ends their waits.
            memory.word_waiters.drain_batches(|_| {});
        }
        released
    });
    // A memory object holds no other object.
    if let Ok(Some(Object::Memory(memory))) = released {
        drop(memory);
    }
}

/// Unpins the node of an open-file description that no object holds, which frees the
/// node if it has no name left. A description that wrote syncs its volume. That is
/// bounded block I/O, so this runs in thread context, never in an interrupt or
/// exception, and with no lock held.
fn close_file(file: &vfs::OpenFile) {
    if let Err(error) = filesystem::close_file(file) {
        console::log(format_args!("objects: sync on close failed: {error:?}\n"));
    }
}

/// Destroys an object that just lost its last reference, outside the lock.
/// Returns any queue backing that still holds references.
fn finalize(object: Object, completion: Option<ObjectId>) -> Option<DetachedQueue> {
    match object {
        Object::Process(_) => panic!("a process was destroyed outside the reaper"),
        Object::WaitSet(_) => panic!("a wait set was destroyed before its entries (W2)"),
        Object::Job(_) => panic!("a job was destroyed outside OBJECTS"),
        Object::AddressSpace(space) => space.destroy(),
        // No mapping is left, because each owns a reference (F2).
        Object::Memory(memory) => drop(memory),
        // The last handle to an open description or directory is gone.
        Object::File(file) => {
            assert!(
                file.turn_owner == ThreadPlace::NONE && file.turn_waiters.is_empty(),
                "an owned file turn lost its pin"
            );
            close_file(&file.description);
        }
        Object::Directory(node) => filesystem::close(node),
        // The handles in undelivered messages go with it; the peer learns
        // it is gone.
        Object::Channel(endpoint) => return ipc::finalize(endpoint, completion),
        // A thread without references has stopped, so its slot is free. A device
        // without references has left the registry, or is stuck there.
        Object::Thread(mut thread) => {
            let [record] = thread.as_mut();
            assert!(record.stack_charge.is_none(), "the thread must return its stack first");
            // An unpublished first thread can lose its reference during a failed spawn.
            if let Some(fault) = record.fault.take() {
                fault.free();
            }
            thread.free();
        }
        Object::Console
        | Object::KernelTask
        | Object::Heap
        | Object::NetDevice(_)
        | Object::MediatedPorts
        | Object::DevicesRoot
        | Object::Device(_)
        // Its source is masked, or it is no longer the source of this object.
        | Object::Interrupt(_)
        | Object::FaultPort(_) => {}
    }
    None
}
