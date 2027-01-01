//! Observe the root job's allocations under OBJECTS.

use abi::AxiomError;
use alloc::boxed::Box;
use job_accounting::{Batch, Committed, Ledger, Reserved, Usage};

use super::{ObjectArena, with_objects};

/// The sole job is installed with the boot arena. Every charge has this payer.
pub(super) struct Root(Ledger<1>);

pub(crate) type Charge = Committed<1>;
pub(super) type Reservation = Reserved<1>;

impl Root {
    pub(super) const fn new() -> Self {
        Self(Ledger::new())
    }

    pub(super) fn reserve(&mut self, bytes: usize) -> Reservation {
        self.0
            .reserve(Batch::root(Usage::memory(bytes)))
            .unwrap_or_else(|| panic!("bounded root usage overflowed"))
    }

    pub(super) fn commit(&mut self, reserved: Reservation) -> Charge {
        self.0.commit(reserved)
    }

    pub(super) fn cancel(&mut self, reserved: Reservation) {
        self.0.cancel(reserved);
    }

    pub(super) fn give_back(&mut self, charge: Charge) {
        self.0.give_back(charge);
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
    pub(crate) fn commit(self, arena: &mut ObjectArena) -> Charged<T> {
        Charged {
            value: self.value,
            charge: arena.job.commit(self.reserved),
        }
    }

    /// Cancel only after the allocation owner returns the prepared backing.
    pub(crate) fn cancel_in(self, arena: &mut ObjectArena) {
        arena.job.cancel(self.reserved);
    }

    pub(crate) fn cancel(self, free: impl FnOnce(T)) {
        free(self.value);
        with_objects(|arena, _| arena.job.cancel(self.reserved));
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

    pub(crate) fn give_back(&mut self, charge: Charge) {
        self.job.give_back(charge);
    }
}

/// Rebuild the totals from actual slots and their backing at a test
/// rendezvous. The fixture supplies any private draft it deliberately holds.
#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-stop"
))]
pub(crate) fn assert_recount((staged, detached): (usize, usize)) -> job_accounting::Totals {
    use core::mem::size_of_val;
    use job_accounting::{JobId, Totals};

    use super::{Object, ThreadLife};
    use crate::{memory, process::usermode, scheduler};

    with_objects(|arena, _| {
        let mut committed = Usage::memory(detached);
        let mut stacks = 0;
        for (_, object) in arena.iter() {
            let backing = match object {
                Object::Process(process) => size_of_val(process.as_ref()),
                Object::Thread(thread) => {
                    let [record] = thread.as_ref();
                    let fault = record.fault.as_deref().map_or(0, size_of_val);
                    let stack = if matches!(record.state, ThreadLife::Stopped(_)) {
                        0
                    } else {
                        stacks += 1;
                        usermode::KERNEL_STACK_BYTES + scheduler::THREAD_SLOT_BYTES
                    };
                    size_of_val(thread.as_ref()) + fault + stack
                }
                Object::WaitSet(set) => size_of_val(set.as_ref()),
                Object::AddressSpace(space) if space.resident_root().is_some() => {
                    memory::SPACE_RECORD_BYTES
                }
                Object::AddressSpace(_)
                | Object::Console
                | Object::KernelTask
                | Object::Heap
                | Object::Memory(_)
                | Object::File(_)
                | Object::Directory(_)
                | Object::Channel(_)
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

        let reserved =
            Usage::memory(staged + arena.objects.reserved_slots() * ObjectArena::SLOT_BYTES);
        let totals = arena.job.0.totals(JobId::ROOT);
        let expected = Totals {
            reserved,
            committed,
        };
        assert_eq!(
            totals,
            Some(expected),
            "root charge differs from the live recount"
        );
        assert_eq!(
            usermode::kernel_stacks_in_use(),
            stacks,
            "recount missed a claimed stack"
        );
        expected
    })
}
