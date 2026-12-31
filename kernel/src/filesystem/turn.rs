//! File turns and the turn of the namespace and its disk. The kernel lock
//! serializes changes to owners and waiters. The disk owner is also read by
//! the scheduler and by the kernel thread's idle look.

use core::cell::{RefCell, UnsafeCell};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicUsize, Ordering};

use abi::AxiomError;
use object_arena::ObjectId;

use crate::objects::{self, Object, ObjectArena};
use crate::scheduler::{self, Block, ThreadSet};
use crate::synchronization;

const NO_OWNER: usize = usize::MAX;
static DISK_OWNER: AtomicUsize = AtomicUsize::new(NO_OWNER);
// Only the owner updates this count, and it must be zero at handover.
static DISK_BORROWS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    File(ObjectId),
    Disk,
}

#[derive(Clone, Copy)]
struct Waiter {
    target: Target,
    order: u64,
}

/// One position per scheduler slot, including the boot kernel thread.
pub(crate) struct Waiters {
    waiting: [Option<Waiter>; scheduler::USER_THREADS + 1],
    next: u64,
}

impl Waiters {
    pub(crate) const fn new() -> Self {
        Self {
            waiting: [None; scheduler::USER_THREADS + 1],
            next: 0,
        }
    }

    fn register(&mut self, target: Target, slot: usize) {
        let Some(entry) = self.waiting.get_mut(slot) else {
            panic!("a turn waiter has no scheduler slot");
        };
        if entry.is_none() {
            let order = self.next;
            let Some(next) = order.checked_add(1) else {
                panic!("file turn ticket overflow");
            };
            self.next = next;
            *entry = Some(Waiter { target, order });
        }
    }

    fn remove(&mut self, slot: usize) {
        let Some(entry) = self.waiting.get_mut(slot) else {
            panic!("a turn waiter has no scheduler slot");
        };
        *entry = None;
        if self.waiting.iter().all(Option::is_none) {
            self.next = 0;
        }
    }

    fn hand_over(&mut self, arena: &mut ObjectArena, target: Target) {
        let next = self
            .waiting
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                let entry = (*entry)?;
                (entry.target == target).then_some((entry.order, slot))
            })
            .min()
            .map(|(_, slot)| slot);

        set_owner(arena, target, next);
        if let Some(slot) = next {
            self.remove(slot);
            if slot == scheduler::USER_THREADS {
                scheduler::work_for_kernel_thread();
            } else {
                let mut threads = ThreadSet::EMPTY;
                threads.insert(slot);
                scheduler::wake(threads);
            }
        }
    }
}

// A retained reference outlives every turn for this file.
fn file_owner(arena: &mut ObjectArena, id: ObjectId) -> &mut Option<usize> {
    let Ok(Object::File(file)) = arena.get_mut(id) else {
        panic!("a file turn must name a retained file");
    };
    &mut file.turn_owner
}

fn owner(arena: &mut ObjectArena, target: Target) -> Option<usize> {
    match target {
        Target::File(id) => *file_owner(arena, id),
        Target::Disk => {
            let slot = DISK_OWNER.load(Ordering::Relaxed);
            (slot != NO_OWNER).then_some(slot)
        }
    }
}

fn set_owner(arena: &mut ObjectArena, target: Target, slot: Option<usize>) {
    match target {
        Target::File(id) => *file_owner(arena, id) = slot,
        Target::Disk => DISK_OWNER.store(slot.unwrap_or(NO_OWNER), Ordering::Release),
    }
}

/// Whether this slot owns the namespace and disk. This look takes no lock.
pub(crate) fn owns_disk(slot: usize) -> bool {
    DISK_OWNER.load(Ordering::Acquire) == slot
}

#[derive(Clone, Copy)]
enum Wait {
    Call,
    Cleanup,
}

impl Wait {
    fn cancelled(self) -> bool {
        matches!(self, Self::Call) && scheduler::is_marked()
    }
}

/// A turn held by the running thread. It can move CPUs with the thread.
#[must_use]
pub(crate) struct Turn {
    target: Target,
    slot: usize,
    local: PhantomData<*mut ()>,
}

impl Turn {
    /// Takes a turn unless the calling thread has to stop.
    pub(crate) fn take(target: Target) -> Result<Self, AxiomError> {
        Self::wait(target, Wait::Call).ok_or(AxiomError::NotFound)
    }

    /// Takes the disk turn to finish releasing a node even in a marked thread.
    pub(crate) fn cleanup() -> Self {
        let Some(turn) = Self::wait(Target::Disk, Wait::Cleanup) else {
            panic!("cleanup turn was cancelled");
        };
        turn
    }

    fn wait(target: Target, wait: Wait) -> Option<Self> {
        synchronization::assert_no_lock("waiting for a file turn");
        let slot = scheduler::current_slot();
        let mut queued = false;

        loop {
            let acquired = objects::with_turns(|arena, waiters| {
                let owner = owner(arena, target);
                assert!(
                    queued || owner != Some(slot),
                    "a thread already holds the requested turn"
                );
                if wait.cancelled() {
                    if owner == Some(slot) {
                        waiters.hand_over(arena, target);
                    } else if queued {
                        waiters.remove(slot);
                    }
                    return None;
                }
                if owner.is_none() {
                    set_owner(arena, target, Some(slot));
                    return Some(true);
                }
                if owner == Some(slot) {
                    return Some(true);
                }

                if matches!(wait, Wait::Call) && !scheduler::is_kernel_thread() {
                    scheduler::clear_wake();
                }
                waiters.register(target, slot);
                Some(false)
            })?;

            if acquired {
                let turn = Self {
                    target,
                    slot,
                    local: PhantomData,
                };
                #[cfg(feature = "test-smp-files")]
                if target == Target::Disk {
                    crate::tests::smp_files::at(crate::tests::smp_files::Point::DiskAcquired);
                }
                #[cfg(feature = "test-udev-reset")]
                if target == Target::Disk {
                    crate::tests::devices::reset::disk_acquired();
                }
                return Some(turn);
            }
            queued = true;

            #[cfg(feature = "test-smp-files")]
            if target == Target::Disk {
                crate::tests::smp_files::at(crate::tests::smp_files::Point::DiskQueued);
            }

            if scheduler::is_kernel_thread() {
                assert_eq!(target, Target::Disk, "the kernel only waits for the disk");
                #[cfg(feature = "test-udev-reset")]
                crate::tests::devices::reset::kernel_disk_queued();
                scheduler::kernel_wait_for_disk(slot);
            } else {
                scheduler::park(match wait {
                    Wait::Call => Block::Turn,
                    Wait::Cleanup => Block::CleanupTurn { slot },
                });
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        assert_eq!(self.slot, scheduler::current_slot(), "turn left its thread");
        if self.target == Target::Disk {
            assert_eq!(
                DISK_BORROWS.load(Ordering::Relaxed),
                0,
                "disk state still borrowed"
            );
        }
        objects::with_turns(|arena, waiters| {
            assert_eq!(
                owner(arena, self.target),
                Some(self.slot),
                "turn lost its owner"
            );
            waiters.hand_over(arena, self.target);
        });
        #[cfg(feature = "test-smp-files")]
        if self.target == Target::Disk {
            crate::tests::smp_files::at(crate::tests::smp_files::Point::DiskReleased);
        }
    }
}

/// State used only by the owner of the disk turn. The dynamic borrow also
/// rejects a nested access to the same state by that owner.
pub(crate) struct DiskState<T>(UnsafeCell<RefCell<T>>);

struct DiskBorrow(usize);

impl Drop for DiskBorrow {
    fn drop(&mut self) {
        DISK_BORROWS.store(self.0, Ordering::Relaxed);
    }
}

// SAFETY: only the running slot that owns the disk accesses the cell. The
// release and acquire of its owner order accesses across handovers. When more
// CPUs start, their idle slot values must differ from every possible disk owner
// and from `NO_OWNER`.
unsafe impl<T: Send> Sync for DiskState<T> {}

impl<T> DiskState<T> {
    pub(crate) const fn new(state: T) -> Self {
        Self(UnsafeCell::new(RefCell::new(state)))
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        assert!(
            owns_disk(scheduler::current_slot()),
            "disk state needs its turn"
        );
        let before = DISK_BORROWS.load(Ordering::Relaxed);
        DISK_BORROWS.store(before + 1, Ordering::Relaxed);
        let _borrow = DiskBorrow(before);

        // SAFETY: the current thread owns the disk for this borrow. It cannot
        // hand the turn over before DiskBorrow drops, and RefCell checks reentrancy.
        let cell = unsafe { &*self.0.get() };
        f(&mut cell.borrow_mut())
    }
}
