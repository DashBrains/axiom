//! Charges follow the backing of a process or kernel handle table.

use alloc::alloc::{AllocError, Allocator, AllocatorClone, Global, Layout};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use core::mem::MaybeUninit;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::AtomicUsize;

use abi::{AxiomError, Handle, ObjectKind, Rights};
use handle_table::{Access, HandleTable, SLAB_SLOTS};
use object_arena::ObjectId;

use super::{
    ObjectArena, PROCESS_THREADS, arena_error,
    jobs::{Charge, IpcPayer, JobId, Reservation, Staged},
    with_objects,
};
use crate::console::InputClaim;
use crate::ipc::{
    BoundEnd, NativeBinding,
    calls::{Active, allocate_one},
};
use crate::memory::heap;
use crate::synchronization::{Lock, LockName};

pub(crate) type HandleControl = Arc<Lock<HandleState>, ControlAllocator>;

pub(crate) struct HandleState {
    pub(crate) handles: ProcessHandles,
    pub(crate) ended: bool,
    pub(crate) local: ProcessLocal,
}

pub(crate) struct CallCleanup {
    pub(crate) call: Active,
    pub(crate) slots: [Option<Handle>; abi::channel::MESSAGE_HANDLES],
}

pub(crate) const MEMBER_CHUNK: usize = 16;
const MEMBER_CHUNKS: usize = PROCESS_THREADS / MEMBER_CHUNK;
const _: () = assert!(PROCESS_THREADS.is_multiple_of(MEMBER_CHUNK));

/// Slot index inside a process's member table; every indexed lookup checks the
/// stored `ObjectId` so a late use cannot touch a new occupant of the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MemberIndex(u16);

impl MemberIndex {
    pub(crate) const FIRST: Self = Self(0);

    fn from_parts(chunk: usize, offset: usize) -> Self {
        let raw = chunk * MEMBER_CHUNK + offset;
        Self(u16::try_from(raw).unwrap_or_else(|_| panic!("member index fits u16")))
    }

    const fn parts(self) -> (usize, usize) {
        (
            self.0 as usize / MEMBER_CHUNK,
            self.0 as usize % MEMBER_CHUNK,
        )
    }
}

struct MemberChunk {
    threads: [Option<ObjectId>; MEMBER_CHUNK],
    /// One cleanup registration per member with a committed call.
    replies: [Option<CallCleanup>; MEMBER_CHUNK],
}

impl MemberChunk {
    const BYTES: usize = size_of::<Self>();

    #[inline(never)]
    fn allocate() -> Result<Box<Self>, AxiomError> {
        let mut chunk = heap::provision(Self::BYTES, Box::<Self>::try_new_uninit)
            .map_err(|_| AxiomError::OutOfMemory)?;
        let ptr = chunk.as_mut_ptr();
        // SAFETY: `ptr` points to uniquely owned uninitialized `MemberChunk` storage.
        let threads = unsafe { &raw mut (*ptr).threads }
            .cast::<[MaybeUninit<Option<ObjectId>>; MEMBER_CHUNK]>();
        // SAFETY: `threads` is uniquely owned uninitialized storage.
        unsafe { &mut *threads }.fill(MaybeUninit::new(None));
        // SAFETY: `ptr` points to uniquely owned uninitialized `MemberChunk` storage.
        let replies = unsafe { &raw mut (*ptr).replies }
            .cast::<[MaybeUninit<Option<CallCleanup>>; MEMBER_CHUNK]>();
        // SAFETY: `replies` is uniquely owned and disjoint from `threads`.
        for entry in unsafe { &mut *replies } {
            entry.write(None);
        }
        // SAFETY: both fields of `MemberChunk` were initialized above.
        Ok(unsafe { chunk.assume_init() })
    }
}

pub(crate) struct ProcessLocal {
    job: JobId,
    ipc_payer: IpcPayer,
    chunks: [Option<Box<MemberChunk>>; MEMBER_CHUNKS],
    installed: u8,
    count: u16,
    live_count: u16,
    chunk_charge: Option<Charge>,
    input_claim: Option<InputClaim>,
}

impl ProcessLocal {
    pub(crate) const INITIAL_MEMBER_BYTES: usize = MemberChunk::BYTES;
    #[cfg(feature = "test-jobs-root")]
    pub(crate) const MEMBER_CHUNK_BYTES: usize = MemberChunk::BYTES;

    fn new(first: Box<MemberChunk>, (job, ipc_payer): (JobId, IpcPayer)) -> Self {
        let mut chunks = [const { None }; MEMBER_CHUNKS];
        chunks[0] = Some(first);
        Self {
            job,
            ipc_payer,
            chunks,
            installed: 1,
            count: 0,
            live_count: 0,
            chunk_charge: None,
            input_claim: None,
        }
    }

    pub(crate) fn ipc_payer(&self) -> &IpcPayer {
        &self.ipc_payer
    }

    fn installed_chunks_slice(&self) -> &[Option<Box<MemberChunk>>] {
        self.chunks.get(..self.installed_chunks()).unwrap_or(&[])
    }

    fn find_entry(&self, target: Option<ObjectId>) -> Option<MemberIndex> {
        for (c, chunk) in self.installed_chunks_slice().iter().enumerate() {
            if let Some(chunk) = chunk.as_deref()
                && let Some(o) = chunk.threads.iter().position(|e| *e == target)
            {
                return Some(MemberIndex::from_parts(c, o));
            }
        }
        None
    }

    fn matching_chunk_mut(
        &mut self,
        index: MemberIndex,
        thread: ObjectId,
    ) -> Option<&mut MemberChunk> {
        let (c, o) = index.parts();
        let chunk = self.chunks.get_mut(c)?.as_deref_mut()?;
        (chunk.threads.get(o).copied().flatten() == Some(thread)).then_some(chunk)
    }

    pub(crate) fn claim_input(&mut self) {
        self.input_claim.get_or_insert_with(InputClaim::new);
    }

    pub(crate) fn update_input_claim(&mut self, handles: &ProcessHandles) {
        if self.input_claim.is_some() && !handles.can_read_console() {
            self.input_claim = None;
        }
    }

    pub(crate) fn has_member_room(&self) -> bool {
        usize::from(self.count) < PROCESS_THREADS
    }

    pub(crate) fn ensure_member_slot(
        &mut self,
        arena: &mut ObjectArena,
    ) -> Result<MemberIndex, AxiomError> {
        if !self.has_member_room() {
            return Err(AxiomError::OutOfMemory);
        }
        if let Some(free) = self.find_entry(None) {
            return Ok(free);
        }
        let next = usize::from(self.installed);
        if next >= MEMBER_CHUNKS {
            return Err(AxiomError::OutOfMemory);
        }
        let charged = arena
            .stage_in((self.job, MemberChunk::BYTES), MemberChunk::allocate)?
            .commit(arena);
        if let Some(slot) = self.chunks.get_mut(next) {
            *slot = Some(charged.value);
        }
        self.installed = u8::try_from(next + 1).unwrap_or_else(|_| panic!("chunk count fits u8"));
        match &mut self.chunk_charge {
            Some(existing) => existing.merge(charged.charge),
            None => self.chunk_charge = Some(charged.charge),
        }
        Ok(MemberIndex::from_parts(next, 0))
    }

    pub(crate) fn put_member(&mut self, index: MemberIndex, thread: ObjectId) {
        let (c, o) = index.parts();
        let chunk = self
            .chunks
            .get_mut(c)
            .and_then(Option::as_deref_mut)
            .unwrap_or_else(|| panic!("member chunk must be installed before insert"));
        assert!(
            chunk.threads.get(o).is_some_and(Option::is_none)
                && chunk.replies.get(o).is_some_and(Option::is_none),
            "member slot is already occupied"
        );
        if let Some(slot) = chunk.threads.get_mut(o) {
            *slot = Some(thread);
        }
        self.count += 1;
    }

    pub(crate) fn mark_live(&mut self, index: MemberIndex, thread: ObjectId) -> bool {
        let ok = self.matching_chunk_mut(index, thread).is_some();
        self.live_count += u16::from(ok);
        ok
    }

    pub(crate) fn live_count(&self) -> u32 {
        u32::from(self.live_count)
    }

    pub(crate) fn installed_chunks(&self) -> usize {
        usize::from(self.installed)
    }

    pub(crate) fn chunk_threads(&self, chunk: usize) -> [Option<ObjectId>; MEMBER_CHUNK] {
        self.chunks
            .get(chunk)
            .and_then(Option::as_deref)
            .map_or([None; MEMBER_CHUNK], |chunk| chunk.threads)
    }

    #[cfg(feature = "qemu-test")]
    pub(crate) fn first_thread(&self) -> Option<ObjectId> {
        self.installed_chunks_slice()
            .iter()
            .flatten()
            .find_map(|c| c.threads.iter().copied().flatten().next())
    }

    pub(crate) fn reply_cleanup_at(
        &mut self,
        (index, thread): (MemberIndex, ObjectId),
    ) -> Option<&mut Option<CallCleanup>> {
        self.matching_chunk_mut(index, thread)?
            .replies
            .get_mut(index.parts().1)
    }

    pub(crate) fn active_call_at(
        &self,
        (index, thread): (MemberIndex, ObjectId),
    ) -> Option<&Active> {
        let (c, o) = index.parts();
        let chunk = self.chunks.get(c)?.as_deref()?;
        if chunk.threads.get(o).copied().flatten() != Some(thread) {
            return None;
        }
        Some(&chunk.replies.get(o)?.as_ref()?.call)
    }

    #[cfg(feature = "test-msg-call")]
    pub(crate) fn reply_cleanup(&mut self, thread: ObjectId) -> &mut Option<CallCleanup> {
        let (c, o) = self
            .find_entry(Some(thread))
            .unwrap_or_else(|| panic!("a call lost its process membership"))
            .parts();
        let chunk = self.chunks.get_mut(c).and_then(Option::as_deref_mut);
        chunk
            .and_then(|chunk| chunk.replies.get_mut(o))
            .unwrap_or_else(|| panic!("a call lost its process membership"))
    }

    #[cfg(feature = "test-msg-call")]
    pub(crate) fn active_call(&self, thread: ObjectId) -> Option<&Active> {
        let (c, o) = self.find_entry(Some(thread))?.parts();
        let chunk = self.chunks.get(c)?.as_deref()?;
        Some(&chunk.replies.get(o)?.as_ref()?.call)
    }

    pub(crate) fn active_calls(&self) -> impl Iterator<Item = &Active> {
        self.installed_chunks_slice()
            .iter()
            .flatten()
            .flat_map(|chunk| chunk.replies.iter().flatten())
            .map(|cleanup| &cleanup.call)
    }

    pub(crate) fn forget(
        &mut self,
        (index, thread): (MemberIndex, ObjectId),
        state: super::ThreadLife,
    ) -> bool {
        let (_, o) = index.parts();
        let Some(chunk) = self.matching_chunk_mut(index, thread) else {
            return false;
        };
        assert!(
            chunk.replies.get(o).is_some_and(Option::is_none),
            "stopped inside a call"
        );
        if let Some(member) = chunk.threads.get_mut(o) {
            *member = None;
        }
        self.count -= 1;
        self.live_count -= u16::from(state == super::ThreadLife::Live);
        true
    }

    pub(crate) fn release_chunks(&mut self, arena: &mut ObjectArena) {
        self.chunks.iter_mut().skip(1).for_each(|s| *s = None);
        self.installed = 1;
        if let Some(charge) = self.chunk_charge.take() {
            arena.give_back(charge);
        }
    }

    #[cfg(feature = "test-smp-holds")]
    pub(crate) fn take_member(
        &mut self,
        (index, thread): (MemberIndex, ObjectId),
    ) -> Option<ObjectId> {
        let taken = self
            .matching_chunk_mut(index, thread)?
            .threads
            .get_mut(index.parts().1)?
            .take()?;
        self.count -= 1;
        Some(taken)
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn recount_members(&self, arena: &ObjectArena) {
        let (mut count, mut live) = (0u16, 0u16);
        for chunk in self.installed_chunks_slice().iter().flatten() {
            for &id in chunk.threads.iter().flatten() {
                count += 1;
                let is_live = crate::process::thread_ref(arena, id)
                    .is_ok_and(|t| t.state == super::ThreadLife::Live);
                live += u16::from(is_live);
            }
        }
        assert_eq!((count, live), (self.count, self.live_count));
        let charged = self.chunk_charge.as_ref().map_or(0, |c| c.usage().memory);
        assert_eq!(charged, (self.installed_chunks() - 1) * MemberChunk::BYTES);
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn members_backing_bytes(&self) -> usize {
        usize::from(self.installed) * MemberChunk::BYTES
    }
}

// The pinned Arc layout. The allocator verifies that the reservation covers the whole request.
#[repr(C)]
struct ControlBacking {
    counts: [AtomicUsize; 2],
    value: Lock<HandleState>,
}

pub(super) const CONTROL_BYTES: usize =
    size_of::<ControlBacking>() + ProcessLocal::INITIAL_MEMBER_BYTES;

#[derive(Clone, Copy)]
pub(crate) struct ControlAllocator;

// SAFETY: clones use the same global heap and the same layout check.
unsafe impl AllocatorClone for ControlAllocator {}

// SAFETY: allocation and deallocation use the same Global allocator and layout.
unsafe impl Allocator for ControlAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        assert_eq!(
            layout,
            Layout::new::<ControlBacking>(),
            "process control charge"
        );
        heap::provision(layout.size(), || Global.allocate(layout))
    }

    unsafe fn deallocate(&self, pointer: NonNull<u8>, layout: Layout) {
        // SAFETY: the caller returns a block obtained from Global with this layout.
        unsafe { Global.deallocate(pointer, layout) };
    }
}

impl HandleState {
    pub(crate) fn allocate(payer: (JobId, IpcPayer)) -> Result<HandleControl, AxiomError> {
        let first_chunk = MemberChunk::allocate()?;
        let mut control =
            Arc::try_new_uninit_in(ControlAllocator).map_err(|_| AxiomError::OutOfMemory)?;
        let slot = Arc::get_mut(&mut control)
            .unwrap_or_else(|| panic!("fresh process control has one owner"));
        Self::init_control(slot, first_chunk, payer);
        // SAFETY: the unique control allocation was initialized above.
        Ok(unsafe { control.assume_init() })
    }

    #[inline(never)]
    fn init_control(
        slot: &mut MaybeUninit<Lock<Self>>,
        first_chunk: Box<MemberChunk>,
        payer: (JobId, IpcPayer),
    ) {
        let job = payer.0;
        slot.write(Lock::new(
            LockName::Process,
            Self {
                handles: ProcessHandles {
                    job,
                    ..ProcessHandles::empty()
                },
                ended: false,
                local: ProcessLocal::new(first_chunk, payer),
            },
        ));
    }

    pub(crate) fn admit(&self) -> Result<(), AxiomError> {
        if self.ended || crate::scheduler::is_marked() {
            return Err(AxiomError::NotFound);
        }
        Ok(())
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn backing_bytes(&self) -> usize {
        size_of::<ControlBacking>()
            + self.local.members_backing_bytes()
            + self.handles.backing_bytes()
    }
}

#[derive(Clone, Copy)]
pub(super) struct Withdrawal {
    pub(super) object: ObjectId,
    pub(super) kind: ObjectKind,
    pub(super) readers: u32,
    pub(super) writers: u32,
    references: u32,
}

impl Withdrawal {
    fn add_counts(&mut self, added: Self) {
        self.references += added.references;
        self.readers += added.readers;
        self.writers += added.writers;
    }

    fn new(access: Access, object: ObjectId) -> Self {
        Self {
            object,
            kind: access.kind,
            readers: u32::from(access.rights.contains(Rights::READ)),
            writers: u32::from(access.rights.contains(Rights::WRITE)),
            references: 1,
        }
    }
}

static EMPTY: HandleTable<ObjectId> = HandleTable::empty();
const TABLE_LIMIT: usize = 1024;

enum Funding {
    Draft(Reservation),
    Live(Charge),
}

struct Backing {
    table: HandleTable<ObjectId>,
    charge: Option<Funding>,
    // A table with many copies of one writer still withdraws the writer count in
    // one operation. Sorted by full object identity, with one entry per object.
    withdrawals: Vec<Withdrawal>,
}

impl Backing {
    fn initial_bytes() -> Result<usize, AxiomError> {
        let (slab_and_directory, _) = EMPTY.growth_bytes()?;
        Ok(size_of::<Self>() + slab_and_directory)
    }

    fn allocate() -> Result<Box<[Self; 1]>, AxiomError> {
        let mut table = HandleTable::empty();
        heap::provision(table.growth_bytes()?.0, || table.grow())?;
        allocate_one(Self {
            table,
            charge: None,
            withdrawals: Vec::new(),
        })
    }

    fn staged(staged: Staged<Box<[Self; 1]>>) -> Box<[Self; 1]> {
        let (mut backing, reservation) = staged.into_parts();
        let [record] = backing.as_mut();
        record.charge = Some(Funding::Draft(reservation));
        backing
    }

    fn publish(&mut self, arena: &mut ObjectArena) {
        let Some(Funding::Draft(reservation)) = self.charge.take() else {
            panic!("only a draft handle table can publish");
        };
        self.charge = Some(Funding::Live(arena.commit_charge(reservation)));
    }

    fn free(mut backing: Box<[Self; 1]>, arena: &mut ObjectArena) {
        let [record] = backing.as_mut();
        let charge = record
            .charge
            .take()
            .unwrap_or_else(|| panic!("installed handle backing has a charge"));
        drop(backing);
        match charge {
            Funding::Draft(reservation) => reservation.cancel_in(arena),
            Funding::Live(charge) => arena.give_back(charge),
        }
    }
}

#[cold]
fn binding_in(arena: &ObjectArena, object: ObjectId) -> Result<NativeBinding, AxiomError> {
    arena
        .get(object)
        .map_err(arena_error)?
        .as_channel()?
        .native_binding()
}

const BINDINGS: usize = 4;

#[derive(Clone, Copy)]
struct CachedBinding {
    handle: Handle,
    object: ObjectId,
    binding: NativeBinding,
}

struct PreparedReference {
    handle: Handle,
    end: ObjectId,
    borrower: Option<ObjectId>,
}

impl PreparedReference {
    fn matches(&self, (handle, end): (Handle, ObjectId)) -> bool {
        self.handle == handle && self.end == end
    }

    fn evict(self, arena: &mut ObjectArena) {
        if self.borrower.is_none() {
            assert!(
                matches!(arena.release(self.end), Ok(None)),
                "an idle spare must still have its table reference"
            );
        }
    }
}

#[cfg(feature = "test-msg-call")]
static CACHE_HITS: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "test-msg-call")]
static CACHE_MISSES: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "test-msg-call")]
pub(crate) fn cache_counts() -> (usize, usize) {
    use core::sync::atomic::Ordering::Relaxed;
    (CACHE_HITS.load(Relaxed), CACHE_MISSES.load(Relaxed))
}

#[derive(Default)]
pub(crate) struct ProcessHandles {
    job: JobId,
    bindings: [Cell<Option<CachedBinding>>; BINDINGS],
    prepared: [Option<PreparedReference>; BINDINGS],
    backing: Option<Box<[Backing; 1]>>,
    #[cfg(feature = "qemu-test")]
    refuse_growth: bool,
}

impl ProcessHandles {
    pub(crate) const fn empty() -> Self {
        Self {
            job: JobId::Root,
            bindings: [const { Cell::new(None) }; BINDINGS],
            prepared: [const { None }; BINDINGS],
            backing: None,
            #[cfg(feature = "qemu-test")]
            refuse_growth: false,
        }
    }

    pub(crate) const fn job(&self) -> JobId {
        self.job
    }

    /// The first slab of a private native process, acquired outside OBJECTS.
    pub(crate) fn initial(job: JobId) -> Result<Self, AxiomError> {
        let bytes = Backing::initial_bytes()?;
        let reserved = with_objects(|arena, _| arena.reserve_charge_in(job, bytes));
        let staged = reserved.prepare(Backing::allocate)?;
        let backing = Backing::staged(staged);
        Ok(Self {
            job,
            backing: Some(backing),
            ..Self::empty()
        })
    }

    /// Resolves authority before consulting this table's non-owning native cache.
    #[inline]
    pub(crate) fn native(
        &self,
        arena: &ObjectArena,
        (handle, access): (Handle, Access),
    ) -> Result<(ObjectId, BoundEnd<'_>), AxiomError> {
        let object = self.get(handle, access)?;
        let slot = self.binding_slot(handle);
        let binding = if let Some(binding) = Self::cached_binding(slot, handle, object) {
            #[cfg(debug_assertions)]
            assert!(
                binding == binding_in(arena, object)?,
                "stale channel binding"
            );
            #[cfg(feature = "test-msg-call")]
            CACHE_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            binding
        } else {
            #[cfg(feature = "test-msg-call")]
            CACHE_MISSES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let binding = binding_in(arena, object)?;
            slot.set(Some(CachedBinding {
                handle,
                object,
                binding,
            }));
            binding
        };
        // SAFETY: the live slot keeps the endpoint alive. Close advances the
        // generation or retires the slot. This borrow excludes table edits.
        Ok((object, unsafe { binding.borrow() }))
    }

    pub(crate) fn native_cached(
        &self,
        (handle, access): (Handle, Access),
    ) -> Result<Option<(ObjectId, BoundEnd<'_>)>, AxiomError> {
        let object = self.get(handle, access)?;
        let binding = Self::cached_binding(self.binding_slot(handle), handle, object);
        #[cfg(feature = "test-msg-call")]
        if binding.is_some() {
            CACHE_HITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: the checked live slot retains the exact endpoint for this table borrow.
        Ok(binding.map(|binding| (object, unsafe { binding.borrow() })))
    }

    fn binding_slot(&self, handle: Handle) -> &Cell<Option<CachedBinding>> {
        self.bindings
            .get(Self::binding_index(handle))
            .unwrap_or_else(|| panic!("cache index"))
    }

    fn binding_index(handle: Handle) -> usize {
        usize::from(handle.index()) % BINDINGS
    }

    fn prepared_slot(&mut self, handle: Handle) -> &mut Option<PreparedReference> {
        self.prepared
            .get_mut(Self::binding_index(handle))
            .unwrap_or_else(|| panic!("prepared reference index"))
    }

    /// The caller has checked the exact live entry and holds Process.
    pub(crate) fn has_idle_reference(&self, binding: (Handle, ObjectId)) -> bool {
        self.prepared
            .get(Self::binding_index(binding.0))
            .and_then(Option::as_ref)
            .is_some_and(|entry| entry.matches(binding) && entry.borrower.is_none())
    }

    pub(crate) fn lend_idle_reference(&mut self, binding: (Handle, ObjectId), thread: ObjectId) {
        let entry = self
            .prepared_slot(binding.0)
            .as_mut()
            .filter(|entry| entry.matches(binding) && entry.borrower.is_none())
            .unwrap_or_else(|| panic!("the Process guard keeps the prepared reference idle"));
        entry.borrower = Some(thread);
    }

    /// Records a committed call's reference. A concurrent call on the same
    /// binding owns a fresh reference and leaves its predecessor's loan alone.
    pub(crate) fn lend_reference(
        &mut self,
        arena: &mut ObjectArena,
        (binding, thread): ((Handle, ObjectId), ObjectId),
    ) {
        let slot = self.prepared_slot(binding.0);
        if let Some(entry) = slot.as_mut().filter(|entry| entry.matches(binding)) {
            entry.borrower.get_or_insert(thread);
            return;
        }
        let entry = PreparedReference {
            handle: binding.0,
            end: binding.1,
            borrower: Some(thread),
        };
        if let Some(previous) = slot.replace(entry) {
            previous.evict(arena);
        }
    }

    /// Returns a loan after the call gave up its Pair owner. An evicted
    /// loan still belongs to the call and must take the regular release path.
    pub(crate) fn return_reference(
        &mut self,
        binding: (Handle, ObjectId),
        thread: ObjectId,
    ) -> bool {
        let slot = self.prepared_slot(binding.0);
        let Some(entry) = slot.as_mut() else {
            return false;
        };
        if !entry.matches(binding) || entry.borrower != Some(thread) {
            return false;
        }
        entry.borrower = None;
        true
    }

    pub(super) fn discard_prepared(&mut self, arena: &mut ObjectArena) {
        for entry in self.prepared.iter_mut().filter_map(Option::take) {
            assert!(entry.borrower.is_none(), "teardown still has a call loan");
            entry.evict(arena);
        }
    }

    #[cfg(feature = "job-recount")]
    pub(super) fn recount_prepared(&self, arena: &ObjectArena) {
        for entry in self.prepared.iter().flatten() {
            assert!(
                self.resolve(entry.handle).is_ok_and(|(kind, _, end)| {
                    kind == ObjectKind::Channel && end == entry.end
                }) && arena.references(entry.end).is_ok_and(|count| count >= 2),
                "a spare and its handle each retain the exact arena end"
            );
        }
    }

    fn cached_binding(
        slot: &Cell<Option<CachedBinding>>,
        handle: Handle,
        object: ObjectId,
    ) -> Option<NativeBinding> {
        slot.get()
            .filter(|entry| entry.handle == handle && entry.object == object)
            .map(|entry| entry.binding)
    }

    pub(crate) fn publish(&mut self, arena: &mut ObjectArena) {
        if let Some(backing) = self.backing_mut() {
            backing.publish(arena);
        }
    }

    fn backing(&self) -> Option<&Backing> {
        self.backing.as_deref().map(|[backing]| backing)
    }

    fn backing_mut(&mut self) -> Option<&mut Backing> {
        self.backing.as_deref_mut().map(|[backing]| backing)
    }

    /// Guarantees room for a syscall's entire batch in the current hold.
    /// A syscall batch is smaller than one slab, so acquiring room is atomic.
    #[inline]
    pub(crate) fn ensure(
        &mut self,
        arena: &mut ObjectArena,
        count: usize,
    ) -> Result<(), AxiomError> {
        if self.free_slots() >= count {
            return Ok(());
        }
        assert!(count <= SLAB_SLOTS, "a syscall batch fits in one slab");
        self.grow(arena)
    }

    /// Checks the slot limit without allocating when more validation follows.
    #[inline]
    pub(crate) fn check_room(&self, count: usize) -> Result<(), AxiomError> {
        if self.free_slots() < count {
            if self.capacity() == TABLE_LIMIT {
                return Err(AxiomError::OutOfMemory);
            }
            #[cfg(feature = "qemu-test")]
            if self.refuse_growth {
                return Err(AxiomError::OutOfMemory);
            }
        }
        Ok(())
    }

    #[cold]
    fn grow(&mut self, arena: &mut ObjectArena) -> Result<(), AxiomError> {
        self.check_room(self.free_slots() + 1)?;
        let job = self.job;
        let Some(backing) = self.backing_mut() else {
            let staged = arena.stage_in((job, Backing::initial_bytes()?), Backing::allocate)?;
            let mut backing = Backing::staged(staged);
            let [record] = backing.as_mut();
            record.publish(arena);
            self.backing = Some(backing);
            return Ok(());
        };
        let (bytes, reclaimed) = backing.table.growth_bytes()?;
        let index = backing.table.capacity() == SLAB_SLOTS;
        let size = if index {
            TABLE_LIMIT * size_of::<Withdrawal>()
        } else {
            0
        };
        let staged = arena.stage_in((job, bytes + size), || {
            let mut withdrawals = Vec::new();
            if index {
                heap::provision(size, || withdrawals.try_reserve_exact(TABLE_LIMIT))
                    .map_err(|_| AxiomError::OutOfMemory)?;
                for (access, object) in backing.table.iter() {
                    if tracked(access) {
                        withdrawals.push(Withdrawal::new(access, object));
                    }
                }
                withdrawals.sort_unstable_by_key(|entry| entry.object.to_raw());
                withdrawals.dedup_by(|later, first| {
                    if later.object != first.object {
                        return false;
                    }
                    first.add_counts(*later);
                    true
                });
            }
            heap::provision(bytes, || backing.table.grow())?;
            Ok::<_, AxiomError>(withdrawals)
        })?;
        let charged = staged.commit(arena);
        if index {
            backing.withdrawals = charged.value;
        }
        let Some(Funding::Live(charge)) = &mut backing.charge else {
            panic!("only a live handle table can grow");
        };
        charge.merge(charged.charge);
        arena.refund_part(charge, reclaimed);
        Ok(())
    }

    #[inline]
    pub(crate) fn insert(
        &mut self,
        access: Access,
        object: ObjectId,
    ) -> Result<Handle, AxiomError> {
        let backing = self.backing_mut().ok_or(AxiomError::OutOfMemory)?;
        let handle = backing.table.insert(access, object)?;
        if backing.withdrawals.capacity() != 0 && tracked(access) {
            add(&mut backing.withdrawals, access, object);
        }
        Ok(handle)
    }

    pub(crate) fn fill_reserved(&mut self, handle: Handle, entry: (Access, ObjectId)) -> Handle {
        let backing = self
            .backing_mut()
            .unwrap_or_else(|| panic!("a reserved handle has an installed slab"));
        let handle = backing.table.fill_reserved(handle, entry);
        if backing.withdrawals.capacity() != 0 && tracked(entry.0) {
            add(&mut backing.withdrawals, entry.0, entry.1);
        }
        handle
    }

    pub(crate) fn close(
        &mut self,
        arena: &mut ObjectArena,
        handle: Handle,
    ) -> Result<ObjectId, AxiomError> {
        let slot = self.prepared_slot(handle);
        if slot.as_ref().is_some_and(|entry| entry.handle == handle)
            && let Some(entry) = slot.take()
        {
            entry.evict(arena);
        }
        self.close_unpublished(handle)
    }

    /// An insert rolled back in its own round has no prepared reference.
    pub(super) fn close_unpublished(&mut self, handle: Handle) -> Result<ObjectId, AxiomError> {
        debug_assert!(
            !self
                .prepared_slot(handle)
                .as_ref()
                .is_some_and(|entry| entry.handle == handle)
        );
        let backing = self.backing_mut().ok_or(AxiomError::InvalidHandle)?;
        if backing.withdrawals.capacity() != 0 {
            let (kind, rights, object) = backing.table.resolve(handle)?;
            let access = Access::new(kind, rights);
            if tracked(access) {
                let index = locate(&backing.withdrawals, object)
                    .unwrap_or_else(|_| panic!("a tracked handle has a withdrawal record"));
                let entry = backing
                    .withdrawals
                    .get_mut(index)
                    .unwrap_or_else(|| panic!("the withdrawal index names a record"));
                entry.readers -= u32::from(rights.contains(Rights::READ));
                entry.writers -= u32::from(rights.contains(Rights::WRITE));
                entry.references -= 1;
                if entry.references == 0 {
                    backing.withdrawals.remove(index);
                }
            }
        }
        backing.table.close(handle)
    }

    pub(crate) fn reserve_one(&mut self, arena: &mut ObjectArena) -> Result<Handle, AxiomError> {
        self.ensure(arena, 1)?;
        let mut slots = [None];
        self.reserve(&mut slots)?;
        let [Some(slot)] = slots else {
            panic!("one reserved handle slot");
        };
        Ok(slot)
    }

    pub(crate) fn reserve(&mut self, slots: &mut [Option<Handle>]) -> Result<(), AxiomError> {
        if slots.is_empty() {
            return Ok(());
        }
        self.backing_mut()
            .ok_or(AxiomError::OutOfMemory)?
            .table
            .reserve(slots)
    }

    pub(crate) fn cancel_reserved(&mut self, slot: Handle) {
        self.backing_mut()
            .unwrap_or_else(|| panic!("a reserved handle has an installed slab"))
            .table
            .cancel_reserved(slot);
    }

    pub(super) fn withdrawal_limit(&self) -> usize {
        self.backing().map_or(0, |backing| {
            if backing.withdrawals.capacity() == 0 {
                backing.table.capacity()
            } else {
                backing.withdrawals.len()
            }
        })
    }

    pub(super) fn withdrawal_at(&self, index: usize) -> Option<Withdrawal> {
        let backing = self.backing()?;
        if backing.withdrawals.capacity() == 0 {
            let (_, access, object) = backing.table.live_at(index)?;
            return tracked(access).then(|| Withdrawal::new(access, object));
        }
        backing.withdrawals.get(index).copied()
    }

    pub(super) fn can_read_console(&self) -> bool {
        (0..self.withdrawal_limit()).any(|index| {
            self.withdrawal_at(index)
                .is_some_and(|entry| entry.kind == ObjectKind::Console && entry.readers != 0)
        })
    }

    pub(super) fn release_slab(&mut self, arena: &mut ObjectArena) {
        let Some(backing) = self.backing_mut() else {
            return;
        };
        let bytes = backing.table.release_slab();
        if backing.table.capacity() == 0 {
            if let Some(released) = self.backing.take() {
                Backing::free(released, arena);
            }
        } else if let Some(Funding::Live(charge)) = &mut backing.charge {
            arena.refund_part(charge, bytes);
        }
    }

    /// A draft that never published may still contain grants. The loader's undo
    /// owns their references, separate from its draft table backing.
    pub(crate) fn discard(self, arena: &mut ObjectArena) {
        if let Some(backing) = self.backing {
            Backing::free(backing, arena);
        }
    }

    #[cfg(feature = "job-recount")]
    pub(crate) fn backing_bytes(&self) -> usize {
        self.backing().map_or(0, |backing| {
            size_of::<Backing>()
                + backing.table.backing_bytes()
                + backing.withdrawals.capacity() * size_of::<Withdrawal>()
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
    pub(crate) fn refuse_growth(&mut self, refuse: bool) {
        self.refuse_growth = refuse;
    }
}

impl Deref for ProcessHandles {
    type Target = HandleTable<ObjectId>;

    fn deref(&self) -> &Self::Target {
        self.backing().map_or(&EMPTY, |backing| &backing.table)
    }
}

fn tracked(access: Access) -> bool {
    match access.kind {
        ObjectKind::Channel => {
            access.rights.intersection(Rights::READ | Rights::WRITE) != Rights::NONE
        }
        ObjectKind::FaultPort | ObjectKind::Console => access.rights.contains(Rights::READ),
        ObjectKind::WaitSet => true,
        ObjectKind::Task
        | ObjectKind::MemoryRegion
        | ObjectKind::Process
        | ObjectKind::Thread
        | ObjectKind::AddressSpace
        | ObjectKind::File
        | ObjectKind::Directory
        | ObjectKind::NetDevice
        | ObjectKind::Job
        | ObjectKind::DevicesRoot
        | ObjectKind::Device
        | ObjectKind::Interrupt
        | ObjectKind::MediatedPorts => false,
    }
}

fn locate(entries: &[Withdrawal], object: ObjectId) -> Result<usize, usize> {
    entries.binary_search_by_key(&object.to_raw(), |entry| entry.object.to_raw())
}

fn add(entries: &mut Vec<Withdrawal>, access: Access, object: ObjectId) {
    let added = Withdrawal::new(access, object);
    match locate(entries, object) {
        Ok(index) => {
            let entry = entries
                .get_mut(index)
                .unwrap_or_else(|| panic!("the withdrawal index names a record"));
            entry.add_counts(added);
        }
        Err(index) => {
            assert!(
                entries.len() < entries.capacity(),
                "one record per tracked handle at most"
            );
            entries.insert(index, added);
        }
    }
}
