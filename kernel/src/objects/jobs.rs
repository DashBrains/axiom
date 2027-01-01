//! Observe the root job's allocations under OBJECTS.

use abi::AxiomError;
use alloc::boxed::Box;
use job_accounting::{Committed, JobStore, Request, Reserved, Totals, Usage};

use super::{ObjectArena, with_objects};

/// The sole job is installed with the boot arena. Its payer has one value.
pub(super) struct Root(Totals);

impl JobStore for Root {
    type Id = ();

    fn parent(&self, (): ()) -> Option<Option<()>> {
        Some(None)
    }

    fn totals(&mut self, (): ()) -> Option<&mut Totals> {
        Some(&mut self.0)
    }
}

pub(crate) type Charge = Committed<()>;

#[must_use = "prepare or cancel the charge"]
#[derive(Debug)]
pub(crate) struct Reservation(Reserved<(), 1>);

impl Root {
    pub(super) const fn new() -> Self {
        Self(Totals::EMPTY)
    }

    pub(super) fn reserve(&mut self, bytes: usize) -> Reservation {
        self.reserve_usage(Usage::memory(bytes))
    }

    pub(super) fn reserve_pinned(&mut self, bytes: usize) -> Reservation {
        self.reserve_usage(Usage::pinned(bytes))
    }

    fn reserve_usage(&mut self, usage: Usage) -> Reservation {
        let request = Request::new((), usage);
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

    pub(super) fn cancel(&mut self, reserved: Reservation) {
        reserved.0.cancel(self);
    }

    pub(super) fn give_back(&mut self, charge: Charge) {
        charge.give_back(self);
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
        self.0.cancel_part(Usage::memory(bytes), &mut arena.job);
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
        arena.job.cancel(self);
    }
}

pub(crate) struct Charged<T> {
    pub(crate) value: T,
    pub(crate) charge: Charge,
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
            charge: arena.job.commit(self.reserved),
        }
    }

    pub(crate) fn cancel(self, free: impl FnOnce(T)) {
        free(self.value);
        self.reserved.cancel();
    }

    pub(crate) fn discard_in(self, arena: &mut ObjectArena) {
        drop(self.value);
        arena.job.cancel(self.reserved);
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

    /// Cancels after the caller frees the backing named by this copyable value.
    pub(crate) fn cancel_in(self, arena: &mut ObjectArena) {
        arena.job.cancel(self.reserved);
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

impl<T> Record<T> {
    pub(crate) fn as_ref(&self) -> &[T; 1] {
        self.value.as_ref()
    }

    pub(crate) fn as_mut(&mut self) -> &mut [T; 1] {
        self.value.as_mut()
    }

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

impl<T> core::ops::Deref for Record<T> {
    type Target = [T; 1];

    fn deref(&self) -> &Self::Target {
        self.as_ref()
    }
}

impl<T> core::ops::DerefMut for Record<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut()
    }
}

impl ObjectArena {
    pub(crate) fn reserve_charge(&mut self, bytes: usize) -> Reservation {
        self.job.reserve(bytes)
    }

    pub(crate) fn reserve_pinned(&mut self, bytes: usize) -> Reservation {
        self.job.reserve_pinned(bytes)
    }

    /// Reserves before acquiring backing. The resulting charge stays with the
    /// allocation even when the caller holds it outside the arena.
    pub(crate) fn stage<T, E>(
        &mut self,
        bytes: usize,
        allocate: impl FnOnce() -> Result<T, E>,
    ) -> Result<Staged<T>, E> {
        let reserved = self.job.reserve(bytes);
        match allocate() {
            Ok(value) => Ok(Staged { value, reserved }),
            Err(error) => {
                self.job.cancel(reserved);
                Err(error)
            }
        }
    }

    pub(crate) fn allocate_record<T>(
        &mut self,
        allocate: impl FnOnce() -> Result<Box<[T; 1]>, AxiomError>,
    ) -> Result<Record<T>, AxiomError> {
        let staged = self.stage(size_of::<T>(), allocate)?;
        Ok(staged.commit(self))
    }

    pub(crate) fn commit_charge(&mut self, reservation: Reservation) -> Charge {
        self.job.commit(reservation)
    }

    pub(crate) fn refund_part(&mut self, charge: &mut Charge, bytes: usize) {
        charge.give_back_part(Usage::memory(bytes), &mut self.job);
    }

    pub(crate) fn give_back(&mut self, charge: Charge) {
        self.job.give_back(charge);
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
    pub(crate) detached_ranges: usize,
    pub(crate) detached_queue_bytes: usize,
    pub(crate) detached_wait_set_bytes: usize,
    pub(crate) source_bytes: usize,
    pub(crate) draft: Option<&'a crate::memory::Pages>,
}

/// Rebuilds the totals while the fixture holds its resources at a known state.
#[cfg(feature = "job-recount")]
pub(crate) fn assert_recount(private: PrivateBacking<'_>) -> Totals {
    use core::mem::size_of_val;

    use super::{Object, Process, ThreadLife, fault_port};
    use crate::{memory, process::usermode, scheduler};

    with_objects(|arena, kernel| {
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
        let mut committed = Usage::memory(kernel.backing_bytes() + vacant);
        let mut resident_roots = 0;
        let mut page_frames = 0;
        let mut stacks = 0;
        for (_, object) in arena.iter() {
            let backing = match object {
                Object::Process(process) => {
                    let [record] = process.as_ref();
                    size_of_val(process.as_ref()) + record.handles.backing_bytes()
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
                    size_of_val(set.as_ref()) + record.entries.backing_bytes()
                }
                Object::AddressSpace(space) => {
                    resident_roots += usize::from(space.resident_root().is_some());
                    space.mappings().backing_bytes()
                }
                Object::Memory(memory) => memory.pages().map_or(0, |pages| {
                    let (frames, list) = pages.backing();
                    page_frames += frames;
                    list + memory::to_usize(frames) * memory::frame::FRAME_BYTES
                }),
                Object::Channel(endpoint) => endpoint.backing_bytes(),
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
                | Object::FaultPort(_) => 0,
            };
            committed = committed
                .checked_add(Usage::memory(ObjectArena::SLOT_BYTES + backing))
                .unwrap_or_else(|| panic!("live resource sizes fit"));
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
        let (registered, tables) =
            memory::recount_frames(page_frames, (draft_frames, draft_promised));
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

        super::wait_set::recount_closed(arena);
        let pinned_bytes = crate::devices::registry::recount_devices(arena);

        let root_bytes = (registered - private.staged_roots) * memory::SPACE_RECORD_BYTES
            + (memory::to_usize(tables) - private.staged_roots) * memory::frame::FRAME_BYTES;
        let committed = committed
            .checked_add(Usage {
                memory: root_bytes
                    + private.detached_ranges
                    + private.detached_queue_bytes
                    + private.detached_wait_set_bytes
                    + private.source_bytes,
                pinned: pinned_bytes,
            })
            .unwrap_or_else(|| panic!("address space sizes fit"));
        let reserved = Usage::memory(
            private.processes * size_of::<Process>()
                + private.handle_backing
                + private.staged_roots * super::address_space::ROOT_BYTES
                + draft_bytes
                + arena.objects.reserved_slots() * ObjectArena::SLOT_BYTES,
        );
        let expected = Totals {
            reserved,
            committed,
        };
        assert_eq!(
            arena.job.0, expected,
            "root charge differs from the live recount"
        );
        expected
    })
}
