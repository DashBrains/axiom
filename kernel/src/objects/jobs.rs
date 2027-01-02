//! Job tree, per-job accounting, and lock-free IPC counters (ADR 0048, ADR 0067, ADR 0072).

use ::wait_set::Watchers;
use abi::AxiomError;
use abi::job::{JobInfo, JobLimits, POLICY_ALL, STATE_OPEN};
use alloc::alloc::{AllocError, Allocator, AllocatorClone, Global, Layout};
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering};
use job_accounting::{Committed, JobStore, Request, Reserved, Totals, Usage};
use object_arena::ObjectId;

use super::{Object, ObjectArena, with_objects};
use crate::ipc::PAYLOAD_LIMIT;
use crate::memory::heap;
use crate::scheduler::WaitList;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum JobId {
    #[default]
    Root,
    #[cfg_attr(
        not(feature = "test-jobs-root"),
        expect(dead_code, reason = "until programs can be placed in jobs")
    )]
    Child(ObjectId),
}

pub(crate) const MAX_DEPTH: u8 = 8;

// Use the existing payload allowance's cache line for the whole IPC batch.
// Payloads occupy the low word. Call records are bounded by the kernel heap.
const PAYLOAD_MASK: usize = u32::MAX as usize;
const _: () = assert!(PAYLOAD_LIMIT <= PAYLOAD_MASK / 2);
static IPC_USAGE: AtomicUsize = AtomicUsize::new(0);

/// Lock-free per-job IPC counter chain (ADR 0072). An `IpcCharge` holds an
/// `Arc` so an in-flight payload between lock drop and syscall return can still
/// refund live ancestors after its `Job` is gone. Transient uncharged chains
/// are bounded by active in-flight payloads (`<= MAX_CPUS * 7 * 32 = 1,792` B,
/// or one 224 B chain per preempted receiving thread), and 0 at recount.
struct IpcNode {
    usage: AtomicUsize,
    parent: Option<IpcNodeArc>,
}
type IpcNodeArc = Arc<IpcNode, IpcNodeAllocator>;
#[repr(C)]
struct IpcNodeBacking {
    counts: [AtomicUsize; 2],
    value: IpcNode,
}
const IPC_NODE_BYTES: usize = size_of::<IpcNodeBacking>();

#[derive(Clone, Copy)]
struct IpcNodeAllocator;
// SAFETY: every clone uses Global with the same checked IpcNodeBacking layout.
unsafe impl AllocatorClone for IpcNodeAllocator {}
// SAFETY: allocation and deallocation use Global with identical layouts.
unsafe impl Allocator for IpcNodeAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        assert_eq!(layout, Layout::new::<IpcNodeBacking>(), "ipc node charge");
        heap::provision(layout.size(), || Global.allocate(layout))
    }
    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: the block came from Global with this exact layout.
        unsafe { Global.deallocate(pointer, layout) };
    }
}

fn walk_ipc(mut current: Option<&IpcNode>, mut step: impl FnMut(&AtomicUsize)) {
    while let Some(node) = current {
        step(&node.usage);
        current = node.parent.as_deref();
    }
}

#[derive(Clone, Default)]
pub(crate) struct IpcPayer(Option<IpcNodeArc>);

impl IpcPayer {
    pub(crate) const ROOT: Self = Self(None);

    /// Resolves the job of the endpoint or calling thread that owns the backing.
    pub(crate) fn of(arena: &ObjectArena, owner: ObjectId) -> Self {
        arena.ipc_payer(arena.owner_job(owner))
    }

    #[cfg_attr(
        not(any(feature = "job-recount", feature = "test-jobs-root")),
        expect(dead_code, reason = "until job system calls land")
    )]
    fn usage(&self) -> IpcUsage {
        self.0.as_deref().map_or(IpcUsage::default(), |n| {
            IpcUsage::decode(n.usage.load(Ordering::Relaxed))
        })
    }
}

impl Drop for IpcPayer {
    fn drop(&mut self) {
        let mut current = self.0.take();
        while let Some(arc) = current {
            current = Arc::into_inner(arc).and_then(|mut node| node.parent.take());
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct IpcUsage {
    pub(crate) payload: usize,
    pub(crate) records: usize,
}

impl IpcUsage {
    pub(crate) const fn payload(bytes: usize) -> Self {
        Self {
            payload: bytes,
            records: 0,
        }
    }

    pub(crate) const fn record<T>() -> Self {
        Self {
            payload: 0,
            records: size_of::<T>(),
        }
    }

    const fn encode(self) -> usize {
        (self.records << u32::BITS) | self.payload
    }

    const fn decode(amount: usize) -> Self {
        Self {
            payload: amount & PAYLOAD_MASK,
            records: amount >> u32::BITS,
        }
    }
}

/// Owns one part of a committed IPC reservation.
pub(crate) struct IpcCharge {
    payer: IpcPayer,
    amount: usize,
}

impl IpcCharge {
    pub(crate) const EMPTY: Self = Self {
        payer: IpcPayer::ROOT,
        amount: 0,
    };

    /// Admits the entire batch in one update, then gives each owner its charge.
    #[inline]
    pub(crate) fn reserve<const N: usize>(
        requests: [(IpcPayer, IpcUsage); N],
    ) -> Result<[Self; N], AxiomError> {
        let total = requests
            .iter()
            .fold(IpcUsage::default(), |total, (_, usage)| IpcUsage {
                payload: total.payload + usage.payload,
                records: total.records + usage.records,
            });
        if total.payload > PAYLOAD_LIMIT {
            return Err(AxiomError::OutOfMemory);
        }
        let amount = total.encode();
        if amount != 0 {
            IPC_USAGE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(amount)
                        .filter(|&next| next & PAYLOAD_MASK <= PAYLOAD_LIMIT)
                })
                .map_err(|_| AxiomError::OutOfMemory)?;
        }

        Ok(requests.map(|(payer, usage)| {
            let amount = usage.encode();
            if amount != 0 {
                walk_ipc(payer.0.as_deref(), |u| {
                    u.fetch_add(amount, Ordering::Relaxed);
                });
            }
            Self { payer, amount }
        }))
    }

    pub(crate) const fn payload_bytes(&self) -> usize {
        self.amount & PAYLOAD_MASK
    }
}

impl Drop for IpcCharge {
    fn drop(&mut self) {
        if self.amount != 0 {
            let amount = self.amount;
            IPC_USAGE.fetch_sub(amount, Ordering::Relaxed);
            walk_ipc(self.payer.0.as_deref(), |u| {
                u.fetch_sub(amount, Ordering::Relaxed);
            });
        }
    }
}

#[cfg(any(
    feature = "job-recount",
    feature = "test-msg",
    feature = "test-msg-negative",
    feature = "test-msg-call",
    feature = "test-smp-ipc",
    feature = "test-smp-stress"
))]
pub(crate) fn ipc_usage() -> IpcUsage {
    IpcUsage::decode(IPC_USAGE.load(Ordering::Relaxed))
}

/// A child job stored in the object arena (depth 2..=8).
pub(crate) struct Job {
    pub(crate) parent: JobId,
    pub(crate) depth: u8,
    pub(crate) policy: u32,
    #[expect(dead_code, reason = "until job system calls expose labels")]
    pub(crate) label: u64,
    pub(crate) limits: JobLimits,
    pub(crate) totals: Totals,
    pub(crate) own_bytes: usize,
    pub(crate) processes: u32,
    pub(crate) child_jobs: u32,
    pub(crate) waiters: WaitList,
    pub(crate) watchers: Watchers,
    ipc: IpcPayer,
}

pub(crate) const JOB_BYTES: usize = size_of::<Job>() + IPC_NODE_BYTES;

impl Job {
    const fn is_active(&self) -> bool {
        self.processes != 0 || self.child_jobs != 0 || self.own_bytes != 0
    }
}

/// Inline root job on `ObjectArena` for a zero-lookup depth-1 fast path.
pub(super) struct Root {
    pub(super) totals: Totals,
    pub(super) processes: u32,
    pub(super) child_jobs: u32,
}

impl JobStore for Root {
    type Id = JobId;

    fn parent(&self, job: JobId) -> Option<Option<JobId>> {
        (job == JobId::Root).then_some(None)
    }

    fn totals(&mut self, job: JobId) -> Option<&mut Totals> {
        (job == JobId::Root).then_some(&mut self.totals)
    }
}

impl JobStore for ObjectArena {
    type Id = JobId;

    fn parent(&self, job: JobId) -> Option<Option<JobId>> {
        match job {
            JobId::Root => Some(None),
            JobId::Child(id) => {
                let Object::Job(entry) = self.get(id).ok()? else {
                    return None;
                };
                let [job] = entry.as_ref();
                Some(Some(job.parent))
            }
        }
    }

    fn totals(&mut self, job: JobId) -> Option<&mut Totals> {
        match job {
            JobId::Root => Some(&mut self.job.totals),
            JobId::Child(id) => {
                let Object::Job(entry) = self.get_mut(id).ok()? else {
                    return None;
                };
                let [job] = entry.as_mut();
                Some(&mut job.totals)
            }
        }
    }
}

pub(crate) type Charge = Committed<JobId>;

#[must_use = "prepare or cancel the charge"]
#[derive(Debug)]
pub(crate) struct Reservation(Reserved<JobId, 1>);

impl Root {
    pub(super) const fn new() -> Self {
        Self {
            totals: Totals::EMPTY,
            processes: 0,
            child_jobs: 0,
        }
    }

    pub(super) fn reserve(&mut self, bytes: usize) -> Reservation {
        let request = Request::new(JobId::Root, Usage::memory(bytes));
        Reservation(
            request
                .reserve(self)
                .unwrap_or_else(|| panic!("bounded root usage overflowed")),
        )
    }

    pub(super) fn commit(&mut self, reserved: Reservation) -> Charge {
        let [charge] = reserved.0.commit(self);
        charge
    }
}

impl Reservation {
    /// Acquires backing outside OBJECTS. Only a failure retakes the lock.
    pub(crate) fn prepare<T, E>(
        self,
        allocate: impl FnOnce() -> Result<T, E>,
    ) -> Result<Staged<T>, E> {
        match allocate() {
            Ok(value) => Ok(Staged {
                value,
                reserved: self,
            }),
            Err(error) => {
                self.cancel();
                Err(error)
            }
        }
    }

    pub(crate) fn cancel_part(&mut self, bytes: usize) {
        with_objects(|arena, _| self.cancel_part_in(arena, bytes));
    }

    pub(crate) fn cancel_part_in(&mut self, arena: &mut ObjectArena, bytes: usize) {
        let (payer, usage) = (self.0.payer(), Usage::memory(bytes));
        self.0.cancel_part(usage, arena);
        arena.update_own_bytes(payer, |n| n - bytes);
    }

    pub(crate) fn payer(&self) -> JobId {
        self.0.payer()
    }

    pub(super) fn commit_part(&mut self, bytes: usize, arena: &mut ObjectArena) -> Charge {
        self.0.commit_part(Usage::memory(bytes), arena)
    }

    pub(crate) fn finish(self, refused_bytes: usize) {
        if refused_bytes == 0 {
            self.0.finish();
        } else {
            assert_eq!(self.0.usage(), Usage::memory(refused_bytes));
            self.abandon();
        }
    }

    pub(crate) fn abandon(self) {
        self.0.abandon();
    }

    pub(crate) fn cancel(self) {
        with_objects(|arena, _| self.cancel_in(arena));
    }

    pub(crate) fn cancel_in(self, arena: &mut ObjectArena) {
        let (payer, bytes) = (self.0.payer(), usage_bytes(self.0.usage()));
        self.0.cancel(arena);
        arena.update_own_bytes(payer, |n| n - bytes);
    }
}

// The value drops first, including for lock-free IPC charges.
pub(crate) struct Charged<T, C = Charge> {
    pub(crate) value: T,
    pub(crate) charge: C,
}

pub(crate) struct Staged<T> {
    pub(crate) value: T,
    reserved: Reservation,
}

impl<T> Staged<T> {
    pub(crate) fn into_parts(self) -> (T, Reservation) {
        (self.value, self.reserved)
    }

    pub(crate) fn commit(self, arena: &mut ObjectArena) -> Charged<T> {
        Charged {
            value: self.value,
            charge: arena.commit_charge(self.reserved),
        }
    }

    pub(crate) fn cancel(self, free: impl FnOnce(T)) {
        free(self.value);
        self.reserved.cancel();
    }

    pub(crate) fn discard_in(self, arena: &mut ObjectArena) {
        drop(self.value);
        self.reserved.cancel_in(arena);
    }
}

impl<T: Copy> Staged<T> {
    pub(crate) fn cancel_part_in(&mut self, arena: &mut ObjectArena, bytes: usize) {
        self.reserved.cancel_part_in(arena, bytes);
    }

    pub(crate) fn finish(self, refused_bytes: usize) {
        self.reserved.finish(refused_bytes);
    }

    pub(crate) fn abandon(self) {
        self.reserved.abandon();
    }
}

pub(crate) fn finish_charge(charge: Charge, refused_bytes: usize) {
    if refused_bytes == 0 {
        charge.finish();
    } else {
        assert_eq!(charge.usage(), Usage::memory(refused_bytes));
        charge.abandon();
    }
}

pub(crate) type Record<T> = Charged<Box<[T; 1]>>;
pub(crate) type IpcRecord<T> = Charged<Box<[T; 1]>, IpcCharge>;

impl<T, C> Charged<Box<[T; 1]>, C> {
    pub(crate) fn as_ref(&self) -> &[T; 1] {
        self.value.as_ref()
    }

    pub(crate) fn as_mut(&mut self) -> &mut [T; 1] {
        self.value.as_mut()
    }
}

impl<T> IpcRecord<T> {
    pub(crate) fn allocate(
        value: T,
        charge: IpcCharge,
        growth: heap::Growth,
    ) -> Result<Self, AxiomError> {
        let value = Box::write(growth.allocate_uninit()?, [value]);
        Ok(Self { value, charge })
    }
}

impl<T> Record<T> {
    pub(crate) fn deallocate(self) -> Charge {
        let Self { value, charge } = self;
        drop(value);
        charge
    }

    pub(crate) fn free_in(self, arena: &mut ObjectArena) {
        let charge = self.deallocate();
        arena.give_back(charge);
    }

    pub(crate) fn free(self) {
        let charge = self.deallocate();
        with_objects(|arena, _| arena.give_back(charge));
    }
}

impl<T, C> core::ops::Deref for Charged<Box<[T; 1]>, C> {
    type Target = [T; 1];

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl<T, C> core::ops::DerefMut for Charged<Box<[T; 1]>, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut()
    }
}

const fn usage_bytes(usage: Usage) -> usize {
    usage.memory + usage.pinned
}

pub(super) fn finish_released(arena: &mut ObjectArena, mut job: Record<Job>) {
    for _ in 0..=MAX_DEPTH {
        let parent = {
            let [r] = job.as_ref();
            assert!(
                !r.is_active() && r.waiters.is_empty() && r.watchers.is_empty(),
                "live job destroyed"
            );
            r.parent
        };
        job.free_in(arena);
        let next = match parent {
            JobId::Root => {
                arena.job.child_jobs -= 1;
                None
            }
            JobId::Child(pid) => {
                let entry = arena.job_mut(pid);
                entry.child_jobs -= 1;
                (!entry.is_active()).then_some(pid)
            }
        };
        let Some(id) = next else { return };
        match arena.release(id) {
            Ok(Some(Object::Job(parent_job))) => job = parent_job,
            Ok(None) => return,
            Ok(Some(_)) | Err(_) => panic!("cascading job vanished"),
        }
    }
    panic!("job cascade exceeded MAX_DEPTH");
}

impl ObjectArena {
    fn job_mut(&mut self, id: ObjectId) -> &mut Job {
        let Ok(Object::Job(entry)) = self.get_mut(id) else {
            panic!("missing job")
        };
        let [job] = entry.as_mut();
        job
    }

    fn update_own_bytes(&mut self, job: JobId, edit: impl FnOnce(usize) -> usize) {
        let JobId::Child(id) = job else { return };
        let (was_active, now_active) = {
            let entry = self.job_mut(id);
            let before = entry.is_active();
            entry.own_bytes = edit(entry.own_bytes);
            (before, entry.is_active())
        };
        if !was_active && now_active {
            self.retain(id)
                .unwrap_or_else(|_| panic!("active job self-retain failed"));
        } else if was_active && !now_active {
            match self.release(id) {
                Ok(Some(Object::Job(released))) => finish_released(self, released),
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => panic!("inactive job vanished"),
            }
        }
    }

    pub(crate) fn adjust_processes(&mut self, mut job: JobId, delta: i32) {
        loop {
            let (procs, next) = match job {
                JobId::Root => (&mut self.job.processes, None),
                JobId::Child(id) => {
                    let e = self.job_mut(id);
                    debug_assert!(e.is_active(), "process count on inactive job");
                    (&mut e.processes, Some(e.parent))
                }
            };
            *procs = procs
                .checked_add_signed(delta)
                .unwrap_or_else(|| panic!("job process count underflow"));
            let Some(parent) = next else { return };
            job = parent;
        }
    }

    fn reserve_usage_in(&mut self, job: JobId, usage: Usage) -> Reservation {
        let reserved = Request::new(job, usage)
            .reserve(self)
            .unwrap_or_else(|| panic!("bounded job usage overflowed"));
        self.update_own_bytes(job, |n| n + usage_bytes(usage));
        Reservation(reserved)
    }

    pub(crate) fn reserve_charge(&mut self, bytes: usize) -> Reservation {
        self.reserve_charge_in(JobId::Root, bytes)
    }

    pub(crate) fn reserve_charge_in(&mut self, job: JobId, bytes: usize) -> Reservation {
        self.reserve_usage_in(job, Usage::memory(bytes))
    }

    pub(crate) fn reserve_pinned_in(&mut self, job: JobId, bytes: usize) -> Reservation {
        self.reserve_usage_in(job, Usage::pinned(bytes))
    }

    /// Reserves before acquiring backing. The resulting charge stays with the
    /// allocation even when the caller holds it outside the arena.
    pub(crate) fn stage<T, E>(
        &mut self,
        bytes: usize,
        allocate: impl FnOnce() -> Result<T, E>,
    ) -> Result<Staged<T>, E> {
        self.stage_in((JobId::Root, bytes), allocate)
    }

    pub(crate) fn stage_in<T, E>(
        &mut self,
        (job, bytes): (JobId, usize),
        allocate: impl FnOnce() -> Result<T, E>,
    ) -> Result<Staged<T>, E> {
        let reserved = self.reserve_charge_in(job, bytes);
        match allocate() {
            Ok(value) => Ok(Staged { value, reserved }),
            Err(error) => {
                reserved.cancel_in(self);
                Err(error)
            }
        }
    }

    pub(crate) fn allocate_record<T>(
        &mut self,
        job: JobId,
        allocate: impl FnOnce() -> Result<Box<[T; 1]>, AxiomError>,
    ) -> Result<Record<T>, AxiomError> {
        let staged = self.stage_in((job, size_of::<T>()), allocate)?;
        Ok(staged.commit(self))
    }

    pub(crate) fn commit_charge(&mut self, reservation: Reservation) -> Charge {
        let [charge] = reservation.0.commit(self);
        charge
    }

    pub(crate) fn refund_part(&mut self, charge: &mut Charge, bytes: usize) {
        let payer = charge.payer();
        charge.give_back_part(Usage::memory(bytes), self);
        self.update_own_bytes(payer, |n| n - bytes);
    }

    pub(crate) fn give_back(&mut self, charge: Charge) {
        let (payer, bytes) = (charge.payer(), usage_bytes(charge.usage()));
        charge.give_back(self);
        self.update_own_bytes(payer, |n| n - bytes);
    }
}

#[cfg_attr(
    not(feature = "test-jobs-root"),
    expect(dead_code, reason = "until job system calls land")
)]
impl ObjectArena {
    /// Creates a child job under `parent`, charging its slot and record to `parent` (ADR 0048).
    pub(crate) fn create_job(
        &mut self,
        parent: JobId,
        (limits, policy): (JobLimits, u32),
    ) -> Result<ObjectId, AxiomError> {
        let (depth, parent_policy, parent_ipc) = match parent {
            JobId::Root => (1_u8, POLICY_ALL, None),
            JobId::Child(id) => match self.get(id) {
                Ok(Object::Job(entry)) => {
                    let [j] = entry.as_ref();
                    (j.depth, j.policy, j.ipc.0.clone())
                }
                Ok(_) => return Err(AxiomError::WrongKind),
                Err(_) => return Err(AxiomError::InvalidHandle),
            },
        };
        if policy & !POLICY_ALL != 0
            || !(1..=10_000).contains(&limits.cpu_weight)
            || limits.cpu_limit == 0
            || !(1..=4).contains(&limits.highest_class)
        {
            return Err(AxiomError::InvalidArgument);
        }
        if policy & !parent_policy != 0 {
            return Err(AxiomError::AccessDenied);
        }
        if depth >= MAX_DEPTH || limits != JobLimits::UNLIMITED {
            return Err(AxiomError::Unsupported);
        }
        let label = crate::process::new_label()?;

        let record = self.ensure_slots(1, |arena| {
            let reserved = arena.reserve_charge_in(parent, JOB_BYTES);
            let value = (|| {
                let ipc = Arc::try_new_in(
                    IpcNode {
                        usage: AtomicUsize::new(0),
                        parent: parent_ipc.clone(),
                    },
                    IpcNodeAllocator,
                )
                .map_err(|_| AxiomError::OutOfMemory)?;
                let job = Job {
                    parent,
                    depth: depth + 1,
                    policy,
                    label,
                    limits,
                    totals: Totals::EMPTY,
                    own_bytes: 0,
                    processes: 0,
                    child_jobs: 0,
                    waiters: WaitList::EMPTY,
                    watchers: Watchers::EMPTY,
                    ipc: IpcPayer(Some(ipc)),
                };
                heap::allocate_uninit()
                    .map(|slot| Box::write(slot, [job]))
                    .map_err(|_| AxiomError::OutOfMemory)
            })();
            match value {
                Ok(value) => Ok(Charged {
                    value,
                    charge: arena.commit_charge(reserved),
                }),
                Err(error) => {
                    reserved.cancel_in(arena);
                    Err(error)
                }
            }
        })?;
        let slot = self.reserve_installed_in(parent);
        let id = self.fill_reserved(slot, Object::Job(record));
        match parent {
            JobId::Root => self.job.child_jobs += 1,
            JobId::Child(pid) => self.job_mut(pid).child_jobs += 1,
        }
        Ok(id)
    }

    pub(crate) fn job_info(&self, job: JobId) -> Result<JobInfo, AxiomError> {
        let (limits, committed, ipc, policy, processes) = match job {
            JobId::Root => (
                JobLimits::UNLIMITED,
                self.job.totals.committed,
                IpcUsage::decode(IPC_USAGE.load(Ordering::Relaxed)),
                POLICY_ALL,
                self.job.processes,
            ),
            JobId::Child(id) => {
                let Ok(Object::Job(entry)) = self.get(id) else {
                    return Err(AxiomError::WrongKind);
                };
                let [j] = entry.as_ref();
                (
                    j.limits,
                    j.totals.committed,
                    j.ipc.usage(),
                    j.policy,
                    j.processes,
                )
            }
        };
        Ok(JobInfo {
            limits,
            memory: committed.memory.saturating_add(ipc.payload + ipc.records) as u64,
            pinned: committed.pinned as u64,
            cpu_time_ns: 0,
            state: STATE_OPEN,
            policy,
            processes,
            reserved: 0,
        })
    }
}

impl ObjectArena {
    pub(crate) fn ipc_payer(&self, job: JobId) -> IpcPayer {
        match job {
            JobId::Root => IpcPayer::ROOT,
            JobId::Child(id) => {
                let Ok(Object::Job(entry)) = self.get(id) else {
                    panic!("missing job")
                };
                let [job] = entry.as_ref();
                job.ipc.clone()
            }
        }
    }
}

/// Backing deliberately held outside the arena at a test checkpoint.
#[cfg(feature = "job-recount")]
#[derive(Default)]
pub(crate) struct PrivateBacking<'a> {
    pub(crate) processes: usize,
    pub(crate) handle_backing: usize,
    pub(crate) staged_roots: usize,
    pub(crate) detached_roots: usize,
    pub(crate) pending_tables: u64,
    pub(crate) detached_ranges: usize,
    pub(crate) detached_queues: [Option<&'a crate::ipc::DetachedQueue>; 2],
    pub(crate) detached_payload: Option<&'a crate::ipc::Payload>,
    pub(crate) detached_wait_set_bytes: usize,
    pub(crate) source_bytes: usize,
    pub(crate) draft: Option<&'a crate::memory::Pages>,
    pub(crate) extra_charges: &'a [(JobId, Totals, IpcUsage)],
}

/// Rebuilds the totals while the fixture holds detached backing at a known state.
/// Close local admission and wait for active IPC refunds before taking `OBJECTS`.
#[cfg(feature = "job-recount")]
pub(crate) fn assert_recount(private: PrivateBacking<'_>) -> Totals {
    use core::mem::size_of_val;

    use super::{Object, PROCESS_BYTES, ThreadLife, fault_port};
    use crate::{memory, process::usermode, scheduler};

    let known_queues = private
        .detached_queues
        .into_iter()
        .flatten()
        .map(|queue| queue.chain_backing().2)
        .sum();
    let _stacks = usermode::RecountQuiet::close();
    crate::ipc::recount::with_quiet(known_queues, |arena, kernel| {
        let occupied = arena.objects.live() + arena.objects.reserved_slots();
        let vacant = (arena.objects.capacity() - occupied) * ObjectArena::SLOT_BYTES;
        assert_eq!(
            arena
                .vacant_backing
                .as_ref()
                .map_or(Usage::memory(0), Charge::usage),
            Usage::memory(vacant),
            "the kernel bucket differs from installed, unowned slots",
        );
        let scheduler_vacant = scheduler::vacant_slots() * scheduler::THREAD_SLOT_BYTES;
        assert_eq!(
            arena
                .scheduler_vacant
                .as_ref()
                .map_or(Usage::memory(0), Charge::usage),
            Usage::memory(scheduler_vacant),
            "the scheduler bucket differs from installed, unowned slots",
        );
        let retained_stacks = usermode::spare_stack_count();
        let stack_cache = retained_stacks * usermode::KERNEL_STACK_BYTES;
        assert_eq!(
            arena
                .stack_cache
                .as_ref()
                .map_or(Usage::memory(0), Charge::usage),
            Usage::memory(stack_cache),
            "the stack cache bucket differs from retained kernel stacks",
        );
        let mut committed =
            Usage::memory(kernel.backing_bytes() + vacant + scheduler_vacant + stack_cache);
        let mut ipc = IpcUsage {
            payload: private
                .detached_payload
                .map_or(0, crate::ipc::Payload::backing_bytes),
            records: 0,
        };
        let mut resident_roots = 0;
        let mut page_frames = 0;
        let mut stacks = 0;
        let mut root_procs = 0u32;
        let mut child_tables = 0u64;
        let mut child_entries = alloc::vec::Vec::new();
        for (_, entry) in arena.objects.iter() {
            let payer = entry.charge.payer();
            if matches!(entry.value, Object::Job(_)) {
                continue;
            }
            let mut entry_ipc = IpcUsage::default();
            let mut live_proc = 0u32;
            let backing = match &entry.value {
                Object::Process(process) => {
                    let [record] = process.as_ref();
                    assert_eq!(record.job, payer, "process job differs from slot payer");
                    live_proc = u32::from(matches!(
                        record.state,
                        super::ProcessState::Ready | super::ProcessState::Running
                    ));
                    let state = record.lock_handles();
                    state.handles.recount_prepared(arena);
                    state.local.recount_members(arena);
                    for call in state.local.active_calls() {
                        let (records, payload) = call.usage();
                        entry_ipc.records += records;
                        entry_ipc.payload += payload;
                    }
                    size_of_val(process.as_ref()) + state.backing_bytes()
                }
                Object::Thread(thread) => {
                    let [record] = thread.as_ref();
                    let holds_stack = !matches!(record.state, ThreadLife::Stopped(_));
                    assert_eq!(
                        record.fault.is_some(),
                        holds_stack,
                        "fault backing differs from thread life"
                    );
                    let stack_backing = if holds_stack {
                        stacks += 1;
                        usermode::KERNEL_STACK_BYTES
                            + scheduler::THREAD_SLOT_BYTES
                            + size_of::<fault_port::Saved>()
                    } else {
                        0
                    };
                    size_of_val(thread.as_ref()) + stack_backing
                }
                Object::WaitSet(set) => {
                    let [record] = set.as_ref();
                    record.backing_bytes()
                }
                Object::AddressSpace(space) => {
                    let (resident, mut bytes) = {
                        let state = space.lock();
                        (
                            state.resident_root(),
                            space.backing_bytes() + state.mappings().backing_bytes(),
                        )
                    };
                    if let Some(root) = resident {
                        resident_roots += 1;
                        if payer != JobId::Root {
                            let t = memory::user_table_count(root)
                                .unwrap_or_else(|| panic!("live space missing from root registry"));
                            child_tables += t;
                            bytes += memory::to_usize(t) * memory::frame::FRAME_BYTES;
                        }
                    }
                    bytes
                }
                Object::Memory(memory) => memory.pages().map_or(0, |pages| {
                    let (frames, list) = pages.backing();
                    page_frames += frames;
                    list + memory::to_usize(frames) * memory::frame::FRAME_BYTES
                }),
                Object::Channel(endpoint) => {
                    entry_ipc = endpoint.ipc_usage();
                    endpoint.backing_bytes()
                }
                Object::Job(_)
                | Object::Console
                | Object::KernelTask
                | Object::Heap
                | Object::File(_)
                | Object::Directory(_)
                | Object::NetDevice(_)
                | Object::DevicesRoot
                | Object::MediatedPorts
                | Object::Device(_)
                | Object::Interrupt(_)
                | Object::FaultPort(_) => 0,
            };
            let bytes = ObjectArena::SLOT_BYTES + backing;
            if payer == JobId::Root {
                committed = committed
                    .checked_add(Usage::memory(bytes))
                    .unwrap_or_else(|| panic!("live resource sizes fit"));
                ipc.payload += entry_ipc.payload;
                ipc.records += entry_ipc.records;
                root_procs += live_proc;
            } else {
                child_entries.push((payer, Usage::memory(bytes), entry_ipc, live_proc));
            }
        }

        let (draft_frames, draft_promised, draft_bytes) =
            private.draft.map_or((0, 0, 0), |pages| {
                let (frames, list) = pages.backing();
                (
                    frames,
                    pages.missing(),
                    memory::to_usize(pages.size()) + list,
                )
            });
        let (registered, tables) = memory::recount_frames(
            page_frames,
            (draft_frames, draft_promised, private.pending_tables),
        );
        assert_eq!(
            registered,
            resident_roots + private.staged_roots + private.detached_roots,
            "root registry differs from the arena and private roots"
        );
        #[cfg(any(
            feature = "test-jobs-root",
            feature = "test-limits",
            feature = "test-stop"
        ))]
        {
            let started = arena.iter().filter(|(_, object)| {
                matches!(object, Object::Thread(thread) if thread.as_ref().iter().any(|record| record.state == ThreadLife::Live))
            }).count();
            assert_eq!(
                scheduler::user_slots_in_use(),
                started,
                "scheduler slots differ from live threads"
            );
        }
        assert_eq!(
            usermode::kernel_stacks_in_use(),
            stacks,
            "recount missed a claimed stack"
        );
        assert_eq!(
            memory::kernel_stack_pages(),
            (usermode::IDLE_STACK_SLOTS + stacks as usize + retained_stacks)
                * (usermode::KERNEL_STACK_BYTES / memory::frame::FRAME_BYTES),
            "mapped kernel stack pages differ from idle, live, and retained stacks"
        );
        assert_eq!(
            scheduler::allocated_slots(),
            stacks as usize,
            "allocated scheduler slots differ from live and created threads"
        );
        assert_eq!(
            scheduler::allocated_slots() + scheduler::vacant_slots(),
            scheduler::installed_slabs() * scheduler::SLAB_THREADS,
            "scheduler slab slot sum differs from installed capacity"
        );

        super::wait_set::recount_closed(arena);
        let mut pinned_bytes = 0usize;
        crate::devices::registry::recount_devices(arena, |job, bytes| {
            if job == JobId::Root {
                pinned_bytes += bytes;
            } else {
                child_entries.push((job, Usage::pinned(bytes), IpcUsage::default(), 0));
            }
        });

        let root_backing = memory::root_registry_bytes();
        assert_eq!(
            arena
                .root_backing
                .as_ref()
                .map_or(Usage::memory(0), Charge::usage),
            Usage::memory(root_backing),
            "the root registry charge differs from its backing",
        );
        let root_bytes = root_backing
            + (memory::to_usize(tables - child_tables) - private.staged_roots)
                * memory::frame::FRAME_BYTES;
        let mut detached_queue_bytes = 0;
        for queue in private.detached_queues.into_iter().flatten() {
            let (fixed, payload, _) = queue.chain_backing();
            detached_queue_bytes += fixed;
            ipc.payload += payload;
        }
        let committed = committed
            .checked_add(Usage {
                memory: root_bytes
                    + private.detached_ranges
                    + detached_queue_bytes
                    + private.detached_wait_set_bytes
                    + private.source_bytes,
                pinned: pinned_bytes,
            })
            .unwrap_or_else(|| panic!("address space sizes fit"));
        let reserved = Usage::memory(
            private.processes * PROCESS_BYTES
                + private.handle_backing
                + private.staged_roots * super::address_space::ROOT_BYTES
                + draft_bytes
                + memory::to_usize(private.pending_tables) * memory::frame::FRAME_BYTES
                + arena.objects.reserved_slots() * ObjectArena::SLOT_BYTES,
        );
        recount_job_tree(
            arena,
            (
                Totals {
                    reserved,
                    committed,
                },
                ipc,
                root_procs,
            ),
            (&child_entries, private.extra_charges),
        )
    })
}

#[cfg(feature = "job-recount")]
type ChildEntry = (JobId, Usage, IpcUsage, u32);

#[cfg(feature = "job-recount")]
fn recount_job_tree(
    arena: &ObjectArena,
    (root_own, root_ipc, root_procs): (Totals, IpcUsage, u32),
    (children, extra): (&[ChildEntry], &[(JobId, Totals, IpcUsage)]),
) -> Totals {
    use alloc::vec::Vec;

    if arena.job.child_jobs == 0 && children.is_empty() && extra.is_empty() {
        assert!(
            arena.iter().all(|(_, o)| !matches!(o, Object::Job(_))),
            "uncounted child job in arena"
        );
        assert_eq!(
            (arena.job.totals, ipc_usage(), 0, arena.job.processes),
            (root_own, root_ipc, 0, root_procs)
        );
        let committed = root_own
            .committed
            .checked_add(Usage::memory(root_ipc.payload + root_ipc.records))
            .unwrap_or_else(|| panic!("fits"));
        return Totals {
            reserved: root_own.reserved,
            committed,
        };
    }

    #[derive(Default)]
    struct Row {
        id: JobId,
        parent: Option<JobId>,
        depth: u8,
        own_bytes: usize,
        totals: Totals,
        ipc: IpcUsage,
        children: u32,
        processes: u32,
    }
    impl Row {
        fn add(&mut self, t: Totals, (i, p): (IpcUsage, u32)) {
            let add_u = |a: Usage, b: Usage| a.checked_add(b).unwrap_or_else(|| panic!("fits"));
            self.totals = Totals {
                reserved: add_u(self.totals.reserved, t.reserved),
                committed: add_u(self.totals.committed, t.committed),
            };
            self.ipc.payload += i.payload;
            self.ipc.records += i.records;
            self.processes += p;
        }
    }
    fn find(rows: &mut [Row], job: JobId) -> &mut Row {
        rows.iter_mut()
            .find(|r| r.id == job)
            .unwrap_or_else(|| panic!("recount missing {job:?}"))
    }

    let mut rows = Vec::from([Row {
        depth: 1,
        totals: root_own,
        ipc: root_ipc,
        processes: root_procs,
        ..Row::default()
    }]);
    for (id, obj) in arena.iter() {
        if let Object::Job(j) = obj {
            let [j] = j.as_ref();
            rows.push(Row {
                id: JobId::Child(id),
                parent: Some(j.parent),
                depth: j.depth,
                ..Row::default()
            });
        }
    }
    let job_cost = ObjectArena::SLOT_BYTES + JOB_BYTES;
    for i in 1..rows.len() {
        if let Some(pid) = rows.get(i).and_then(|r| r.parent) {
            let p = find(&mut rows, pid);
            p.children += 1;
            p.own_bytes += job_cost;
            p.add(
                Totals {
                    reserved: Usage::memory(0),
                    committed: Usage::memory(job_cost),
                },
                (IpcUsage::default(), 0),
            );
        }
    }
    let credit = |rows: &mut [Row], job, t: Totals, ip| {
        let r = find(rows, job);
        r.own_bytes += usage_bytes(t.reserved) + usage_bytes(t.committed);
        r.add(t, ip);
    };
    let zero = Usage::memory(0);
    for &(job, committed, i, procs) in children {
        credit(
            &mut rows,
            job,
            Totals {
                reserved: zero,
                committed,
            },
            (i, procs),
        );
    }
    for &(job, t, i) in extra {
        credit(&mut rows, job, t, (i, 0));
    }
    rows.sort_unstable_by_key(|a| core::cmp::Reverse(a.depth));
    for i in 0..rows.len() {
        if let Some((pid, t, ipc, procs)) = rows
            .get(i)
            .and_then(|r| Some((r.parent?, r.totals, r.ipc, r.processes)))
        {
            find(&mut rows, pid).add(t, (ipc, procs));
        }
    }
    let mut root = Totals::EMPTY;
    for r in &rows {
        match r.id {
            JobId::Root => {
                assert_eq!(
                    (
                        arena.job.totals,
                        ipc_usage(),
                        arena.job.child_jobs,
                        arena.job.processes
                    ),
                    (r.totals, r.ipc, r.children, r.processes)
                );
                let committed = r
                    .totals
                    .committed
                    .checked_add(Usage::memory(r.ipc.payload + r.ipc.records))
                    .unwrap_or_else(|| panic!("fits"));
                root = Totals {
                    reserved: r.totals.reserved,
                    committed,
                };
            }
            JobId::Child(cid) => {
                let Ok(Object::Job(entry)) = arena.get(cid) else {
                    panic!("job missing")
                };
                let [e] = entry.as_ref();
                assert_eq!(
                    (
                        e.own_bytes,
                        e.totals,
                        e.ipc.usage(),
                        e.child_jobs,
                        e.processes
                    ),
                    (r.own_bytes, r.totals, r.ipc, r.children, r.processes)
                );
            }
        }
    }
    root
}
