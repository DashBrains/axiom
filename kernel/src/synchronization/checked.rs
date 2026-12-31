//! The checker of the lock order, for debug builds.
//!
//! It takes no lock and allocates nothing. The panic path takes no lock either,
//! so it never comes here, and a report cannot start a second panic.

use core::sync::atomic::{AtomicU32, Ordering};

use super::order::LockName;
use crate::arch;
use crate::scheduler::cpu;

/// What the checker knows about one CPU. Only that CPU uses it. A handler can set and
/// clear the bit of the lock of an interrupt source in `held`, and has put back the old
/// value when it returns. So no access needs an ordering.
pub(crate) struct CpuLocks {
    /// The locks that the CPU holds: a [`bit`] for each.
    held: AtomicU32,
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
            held: AtomicU32::new(0),
            handlers: AtomicU32::new(0),
        }
    }

    /// A lock that the CPU holds and that has at least this rank.
    fn held_from(&self, rank: u8) -> Option<LockName> {
        let held = self.held.load(Ordering::Relaxed);
        LockName::ALL
            .iter()
            .copied()
            .find(|&name| held & bit(name) != 0 && name.rank() >= rank)
    }
}

/// The bit of a lock in [`CpuLocks::held`].
const fn bit(name: LockName) -> u32 {
    1 << name as u32
}

fn interrupt_source(name: LockName) -> bool {
    name.rank() == LockName::InterruptSource.rank()
}

/// The place of one lock in the order.
pub(super) struct Place {
    name: LockName,
    rank: u8,
    /// Its bit in [`CpuLocks::held`].
    bit: u32,
}

impl Place {
    pub(super) const fn of(name: LockName) -> Self {
        Self {
            name,
            rank: name.rank(),
            bit: bit(name),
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
        if let Some(held) = cpu.held_from(self.rank) {
            panic!("lock {name:?} asked for while this CPU holds {held:?} (A6)");
        }
    }

    /// Notes that this CPU has the lock.
    pub(super) fn hold(&self) -> Held {
        this_cpu().held.fetch_or(self.bit, Ordering::Relaxed);
        Held { name: self.name }
    }

    #[cfg(any(feature = "user-page-hooks", feature = "device-hooks"))]
    pub(super) fn is_held(&self) -> bool {
        this_cpu().held.load(Ordering::Relaxed) & self.bit != 0
    }
}

/// Stands for a lock that this CPU holds.
pub(super) struct Held {
    name: LockName,
}

impl Drop for Held {
    /// Interrupts that are on now were on when the lock was released.
    fn drop(&mut self) {
        let name = self.name;
        if interrupt_source(name) && arch::interrupts_enabled() {
            panic!("lock {name:?} released with interrupts on (I3)");
        }
        this_cpu().held.fetch_and(!bit(name), Ordering::Relaxed);
    }
}

/// Panics if this CPU holds a lock at `point`, where it may hold none.
#[track_caller]
pub(crate) fn assert_no_lock(point: &str) {
    if let Some(held) = this_cpu().held_from(0) {
        panic!("lock {held:?} held at {point} (S2)");
    }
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
