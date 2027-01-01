//! The checker of the lock order, for debug builds.
//!
//! It takes no lock and allocates nothing. The panic path takes no lock either,
//! so it never comes here, and a report cannot start a second panic.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::order::LockName;
use crate::arch;
use crate::scheduler::cpu;

/// What the checker knows about one CPU. A handler can use the interrupt-source
/// count and restores it before returning. Only this CPU reads these counts.
pub(crate) struct CpuLocks {
    held: [AtomicUsize; LockName::ALL.len()],
    /// How many interrupt handlers the CPU is in, one inside the other.
    handlers: AtomicU32,
}

/// The state of the running CPU.
fn this_cpu() -> &'static CpuLocks {
    &cpu::this().locks
}

impl CpuLocks {
    pub(crate) const fn new() -> Self {
        Self {
            held: [const { AtomicUsize::new(0) }; LockName::ALL.len()],
            handlers: AtomicU32::new(0),
        }
    }

    /// A lock that the CPU holds and that has at least this rank.
    fn held_from(&self, rank: u8) -> Option<LockName> {
        LockName::ALL
            .iter()
            .copied()
            .find(|&name| name.rank() >= rank && self.count(name).load(Ordering::Relaxed) != 0)
    }

    fn count(&self, name: LockName) -> &AtomicUsize {
        self.held
            .get(name as usize)
            .unwrap_or_else(|| panic!("lock {name:?} has no entry in the checker"))
    }
}

fn interrupt_source(name: LockName) -> bool {
    name.rank() == LockName::InterruptSource.rank()
}

/// The place of one lock in the order.
pub(super) struct Place {
    name: LockName,
    /// CPU index while held, or `usize::MAX` before acquisition and after release.
    holder: AtomicUsize,
}

impl Place {
    pub(super) const fn of(name: LockName) -> Self {
        Self {
            name,
            holder: AtomicUsize::new(usize::MAX),
        }
    }

    /// Panics if this CPU may not take the lock now. It has not asked for it yet,
    /// so a CPU that wants a lock again which it holds gets here, and not into an
    /// endless wait.
    #[track_caller]
    pub(super) fn check(&self) {
        let cpu = this_cpu();
        let name = self.name;
        let is_for_handlers = interrupt_source(name);

        if is_for_handlers && arch::interrupts_enabled() {
            panic!("lock {name:?} asked for with interrupts on (I3)");
        }
        if !is_for_handlers && cpu.handlers.load(Ordering::Relaxed) != 0 {
            match cpu.held_from(0) {
                Some(held) => {
                    panic!("a handler asks for lock {name:?} while this CPU holds {held:?} (I3)")
                }
                None => panic!("a handler asks for lock {name:?} (I3)"),
            }
        }
        let permits_peer =
            name.is_object_owner() && cpu.count(LockName::Objects).load(Ordering::Relaxed) != 0;
        let conflict = if self.holder.load(Ordering::Relaxed) == arch::cpu_index().get() {
            Some(name)
        } else {
            cpu.held_from(name.rank() + u8::from(permits_peer))
        };
        if let Some(held) = conflict {
            panic!("lock {name:?} asked for while this CPU holds {held:?} (A6)");
        }
    }

    /// Notes that this CPU has the lock.
    pub(super) fn hold(&self) -> Held<'_> {
        self.holder
            .store(arch::cpu_index().get(), Ordering::Relaxed);
        this_cpu().count(self.name).fetch_add(1, Ordering::Relaxed);
        Held(self)
    }

    pub(super) fn is_held(&self) -> bool {
        self.holder.load(Ordering::Relaxed) == arch::cpu_index().get()
    }

    pub(super) fn release(&self) {
        drop(Held(self));
    }
}

/// Stands for a lock that this CPU holds.
pub(super) struct Held<'a>(&'a Place);

impl Drop for Held<'_> {
    /// Interrupts that are on now were on when the lock was released.
    fn drop(&mut self) {
        let name = self.0.name;
        if interrupt_source(name) && arch::interrupts_enabled() {
            panic!("lock {name:?} released with interrupts on (I3)");
        }
        let cpu = this_cpu();
        if matches!(name, LockName::Objects)
            && let Some(owner) = LockName::ALL.iter().copied().find(|&owner| {
                owner.is_object_owner() && cpu.count(owner).load(Ordering::Relaxed) > 1
            })
        {
            panic!("lock Objects released while this CPU holds several {owner:?} locks (A6)");
        }
        cpu.count(name).fetch_sub(1, Ordering::Relaxed);
        self.0.holder.store(usize::MAX, Ordering::Relaxed);
    }
}

/// Panics if this CPU holds a lock or running claim borrow at `point`, where it may hold none.
#[track_caller]
pub(crate) fn assert_no_lock(point: &str) {
    if let Some(held) = this_cpu().held_from(0) {
        panic!("lock {held:?} held at {point} (S2)");
    }
    cpu::this().assert_no_claim_borrow(point);
}

/// Every interrupt handler that returns has one of these from its start until
/// it has acknowledged the interrupt. Meanwhile it can take only the lock of an
/// interrupt source.
#[must_use = "the handler ends for the checker when this is dropped"]
pub(crate) struct Handler(());

pub(crate) fn enter_handler() -> Handler {
    this_cpu().handlers.fetch_add(1, Ordering::Relaxed);
    Handler(())
}

impl Drop for Handler {
    fn drop(&mut self) {
        this_cpu().handlers.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(feature = "test-smp-lock")]
pub(crate) fn is_in_handler() -> bool {
    this_cpu().handlers.load(Ordering::Relaxed) != 0
}
