//! The checker of the lock order, for debug builds.
//!
//! It takes no lock and allocates nothing. The panic path takes no lock either,
//! so it never comes here, and a report cannot start a second panic.

use core::sync::atomic::{AtomicU32, Ordering};

use super::order::{LockName, ORDER};

/// What the checker knows about one CPU. Only that CPU uses it, and its handlers
/// leave `held` as it is, so no access needs an ordering.
struct CpuLocks {
    /// The locks that the CPU holds: a bit for each, by its index in [`ORDER`].
    held: AtomicU32,
    /// How many interrupt handlers the CPU is in, one inside the other.
    handlers: AtomicU32,
}

/// The state of the running CPU. There is one CPU.
fn this_cpu() -> &'static CpuLocks {
    static BOOT_CPU: CpuLocks = CpuLocks {
        held: AtomicU32::new(0),
        handlers: AtomicU32::new(0),
    };
    &BOOT_CPU
}

impl CpuLocks {
    /// A lock that the CPU holds and that has at least this rank.
    fn held_from(&self, rank: u8) -> Option<LockName> {
        let held = self.held.load(Ordering::Relaxed);
        (0..)
            .zip(ORDER)
            .find(|&(index, &(_, other))| held & (1 << index) != 0 && other >= rank)
            .map(|(_, &(name, _))| name)
    }
}

/// The place of one lock in the order.
pub(super) struct Place {
    name: LockName,
    rank: u8,
    /// Its bit in [`CpuLocks::held`].
    bit: u32,
}

impl Place {
    /// Every lock is a static, so a name without a rank does not compile.
    pub(super) const fn of(name: LockName) -> Self {
        let mut order = ORDER;
        let mut bit = 1;
        while let [(candidate, rank), rest @ ..] = order {
            if *candidate as u8 == name as u8 {
                return Self {
                    name,
                    rank: *rank,
                    bit,
                };
            }
            order = rest;
            bit <<= 1;
        }
        panic!("a lock without a rank");
    }

    /// Panics if this CPU may not take the lock now. It has not asked for it yet,
    /// so a CPU that wants a lock again which it holds gets here, and not into an
    /// endless wait.
    #[track_caller]
    pub(super) fn check(&self) {
        let cpu = this_cpu();
        let name = self.name;

        if cpu.handlers.load(Ordering::Relaxed) != 0 {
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
        Held { bit: self.bit }
    }

    #[cfg(any(feature = "user-page-hooks", feature = "device-hooks"))]
    pub(super) fn is_held(&self) -> bool {
        this_cpu().held.load(Ordering::Relaxed) & self.bit != 0
    }
}

/// Stands for a lock that this CPU holds.
pub(super) struct Held {
    bit: u32,
}

impl Drop for Held {
    fn drop(&mut self) {
        this_cpu().held.fetch_and(!self.bit, Ordering::Relaxed);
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
/// it has acknowledged the interrupt. No lock can be taken meanwhile.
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
