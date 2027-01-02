//! File turns and the turn of the namespace and its disk. The kernel lock
//! serializes changes to owners and waiters. The disk owner is also read by
//! the scheduler and by the kernel thread's idle look.

use core::cell::{RefCell, UnsafeCell};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use abi::AxiomError;
use object_arena::ObjectId;

use crate::objects::{self, File, Object, ObjectArena};
use crate::scheduler::{self, Block, ThreadPlace, WaitList};
use crate::synchronization;

static DISK_OWNER: AtomicU64 = AtomicU64::new(ThreadPlace::NONE.to_raw());
// Only the owner updates this count, and it must be zero at handover.
static DISK_BORROWS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    File(ObjectId),
    Disk,
}

/// Queue of waiters for the shared namespace and disk turn (guarded by `OBJECTS`).
pub(crate) struct Waiters {
    disk: WaitList,
}

impl Waiters {
    pub(crate) const fn new() -> Self {
        Self {
            disk: WaitList::EMPTY,
        }
    }

    fn queue<'a>(&'a mut self, arena: &'a mut ObjectArena, target: Target) -> &'a mut WaitList {
        match target {
            Target::File(id) => &mut file_mut(arena, id).turn_waiters,
            Target::Disk => &mut self.disk,
        }
    }

    fn register(
        &mut self,
        arena: &mut ObjectArena,
        (target, place, cleanup): (Target, ThreadPlace, bool),
    ) {
        self.queue(arena, target)
            .push_back_once(place, ObjectId::from_raw(u32::from(cleanup)));
    }

    fn remove(&mut self, arena: &mut ObjectArena, (target, place): (Target, ThreadPlace)) {
        self.queue(arena, target).remove_single(place);
    }

    fn hand_over(&mut self, arena: &mut ObjectArena, target: Target) {
        let mut next = ThreadPlace::NONE;
        let mut marked = [ThreadPlace::NONE; 16];
        let mut count = 0;
        while let Some((place, tag)) = self.queue(arena, target).pop_front() {
            let cleanup = tag.to_raw() != 0;
            if !cleanup && scheduler::is_place_marked(place) {
                if let Some(dst) = marked.get_mut(count) {
                    *dst = place;
                    count += 1;
                }
                if count == marked.len() {
                    scheduler::wake_places(&marked);
                    count = 0;
                }
                continue;
            }
            next = place;
            break;
        }

        set_owner(arena, target, next);
        if next == ThreadPlace::KERNEL || next == scheduler::REAPER_DISK {
            if let Some(slice) = marked.get(..count).filter(|slice| !slice.is_empty()) {
                scheduler::wake_places(slice);
            }
            scheduler::work_for_kernel_thread();
            return;
        }
        if next.is_user()
            && let Some(dst) = marked.get_mut(count)
        {
            *dst = next;
            count += 1;
        }
        if let Some(slice) = marked.get(..count).filter(|slice| !slice.is_empty()) {
            scheduler::wake_places(slice);
        }
    }
}

// A retained reference outlives every turn for this file.
fn file_mut(arena: &mut ObjectArena, id: ObjectId) -> &mut File {
    let Ok(Object::File(file)) = arena.get_mut(id) else {
        panic!("a file turn must name a retained file");
    };
    file
}

fn owner(arena: &mut ObjectArena, target: Target) -> ThreadPlace {
    match target {
        Target::File(id) => file_mut(arena, id).turn_owner,
        Target::Disk => ThreadPlace::from_raw(DISK_OWNER.load(Ordering::Relaxed)),
    }
}

fn set_owner(arena: &mut ObjectArena, target: Target, place: ThreadPlace) {
    match target {
        Target::File(id) => file_mut(arena, id).turn_owner = place,
        Target::Disk => DISK_OWNER.store(place.to_raw(), Ordering::Release),
    }
}

/// Whether `place` owns the namespace and disk. This look takes no lock.
pub(crate) fn owns_disk(place: ThreadPlace) -> bool {
    place != ThreadPlace::NONE && DISK_OWNER.load(Ordering::Acquire) == place.to_raw()
}

pub(crate) fn reaper_granted() -> bool {
    owns_disk(scheduler::REAPER_DISK)
}

/// Joins the same FIFO as file calls, using the reaper's prepaid node.
pub(crate) fn request_reaper() {
    let _queued = objects::with_turns(|arena, waiters| {
        if owner(arena, Target::Disk) == ThreadPlace::NONE {
            set_owner(arena, Target::Disk, scheduler::REAPER_DISK);
            false
        } else {
            waiters.register(arena, (Target::Disk, scheduler::REAPER_DISK, true));
            true
        }
    });
    #[cfg(feature = "test-smp-files")]
    if _queued {
        crate::tests::smp_files::at(crate::tests::smp_files::Point::DiskQueued);
    }
    #[cfg(feature = "test-udev-reset")]
    if _queued {
        crate::tests::devices::reset::kernel_disk_queued();
    }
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
    place: ThreadPlace,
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

    pub(crate) fn take_reaper() -> Self {
        assert!(scheduler::is_kernel_thread() && reaper_granted());
        objects::with_turns(|arena, _| set_owner(arena, Target::Disk, ThreadPlace::KERNEL));
        #[cfg(feature = "test-smp-files")]
        crate::tests::smp_files::at(crate::tests::smp_files::Point::DiskAcquired);
        Self {
            target: Target::Disk,
            place: ThreadPlace::KERNEL,
            local: PhantomData,
        }
    }

    fn wait(target: Target, wait: Wait) -> Option<Self> {
        synchronization::assert_no_lock("waiting for a file turn");
        let place = scheduler::current_place();
        let cleanup = matches!(wait, Wait::Cleanup);
        let mut queued = false;

        loop {
            let acquired = objects::with_turns(|arena, waiters| {
                let current = owner(arena, target);
                assert!(
                    queued || current != place,
                    "a thread already holds the requested turn"
                );
                if wait.cancelled() {
                    if current == place {
                        waiters.hand_over(arena, target);
                    } else if queued {
                        waiters.remove(arena, (target, place));
                    }
                    return None;
                }
                if current == ThreadPlace::NONE {
                    set_owner(arena, target, place);
                    return Some(true);
                }
                if current == place {
                    return Some(true);
                }

                if !cleanup && place.is_user() {
                    scheduler::clear_wake();
                }
                waiters.register(arena, (target, place, cleanup));
                Some(false)
            })?;

            if acquired {
                let turn = Self {
                    target,
                    place,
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

            if place == ThreadPlace::KERNEL {
                assert_eq!(target, Target::Disk, "the kernel only waits for the disk");
                #[cfg(feature = "test-udev-reset")]
                crate::tests::devices::reset::kernel_disk_queued();
                scheduler::kernel_wait_for_disk(place);
            } else {
                scheduler::park(match wait {
                    Wait::Call => Block::Turn,
                    Wait::Cleanup => Block::CleanupTurn { place },
                });
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        assert_eq!(
            self.place,
            scheduler::current_place(),
            "turn left its thread"
        );
        if self.target == Target::Disk {
            assert_eq!(
                DISK_BORROWS.load(Ordering::Relaxed),
                0,
                "disk state still borrowed"
            );
        }
        objects::with_turns(|arena, waiters| {
            assert_eq!(owner(arena, self.target), self.place, "turn lost its owner");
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

// SAFETY: only the running thread place that owns the disk accesses the cell.
// The release and acquire of its owner order accesses across handovers. Idle
// CPUs use `ThreadPlace::IDLE`, distinct from every owner and from `NONE`.
unsafe impl<T: Send> Sync for DiskState<T> {}

impl<T> DiskState<T> {
    pub(crate) const fn new(state: T) -> Self {
        Self(UnsafeCell::new(RefCell::new(state)))
    }

    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        assert!(
            owns_disk(scheduler::current_place()),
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
