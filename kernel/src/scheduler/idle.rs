//! Idle CPUs, those that wake them, and the waits of the kernel thread, which is the
//! idle context of the boot CPU (S3, S6, ADR 0062).
//!
//! The steps are in [`IdleMask`]. Only the boot CPU runs so far, and it nudges nobody:
//! an interrupt that wakes it ends its halt by itself.

use cpu_state::{CpuIndex, IdleMask, Left, Steps};

use super::switch::{self, Leave, Switch};
use crate::objects::reaper;
use crate::{arch, synchronization};

static IDLE: IdleMask = IdleMask::new();

/// Wakes up to `count` idle CPUs. The caller has made that many threads ready.
pub(super) fn wake_cpus(count: usize) {
    IDLE.wake(count, nudge);
}

/// The same for an interrupt handler, which does not know who waits for what it has
/// stored. If several threads do, each CPU that leaves its idle steps wakes the next one.
pub(crate) fn wake_one_cpu() {
    wake_cpus(1);
}

/// Tells the boot CPU that the kernel thread has something to do, which is stored. On the
/// boot CPU itself the kernel thread looks when its turn comes.
pub(crate) fn work_for_kernel_thread() {
    #[cfg(feature = "test-smp-ipc")]
    crate::tests::smp_ipc::has_kernel_work();
    #[cfg(feature = "test-smp-files")]
    crate::tests::smp_files::has_kernel_work();

    if arch::cpu_index() != CpuIndex::BOOT {
        nudge_kernel_thread();
    }
}

/// What another CPU does after it has stored work for the kernel thread. The bit of the
/// boot CPU stays, because a clear one means that a user thread is ready.
pub(crate) fn nudge_kernel_thread() {
    if IDLE.needs_nudge(CpuIndex::BOOT) {
        nudge(CpuIndex::BOOT);
    }
}

/// Interrupts `cpu`, so that it looks at what is in memory. The CPU that runs this looks
/// by itself: before it halts, or after the handler that ends its halt.
pub(super) fn nudge(cpu: CpuIndex) {
    #[cfg(feature = "test-smp-ipc")]
    if crate::tests::smp_ipc::nudged(cpu) {
        return;
    }

    if cpu != arch::cpu_index() {
        panic!("CPU {} runs no kernel code yet", cpu.get());
    }
}

/// Runs the idle steps of this CPU until `look` finds work. Interrupts must be off, and
/// they are off when it returns.
fn wait<W>(mut look: impl FnMut() -> Option<W>) -> W {
    let look = || {
        let found = look();
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::after_look(found.as_ref());
        found
    };
    let halt = || {
        arch::enable_interrupts_and_wait();
        arch::disable_interrupts();
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::after_halt();
    };

    let (work, left) = IDLE.wait(arch::cpu_index(), Steps { look, halt });
    if left == Left::Woken {
        // There can be more work than this CPU takes.
        wake_cpus(1);
    }
    work
}

/// What ends a wait of the kernel thread.
enum Found {
    Condition,
    Threads(Switch),
    Reaper,
}

/// Waits on the kernel thread until `condition` holds, and returns `true` then. If user
/// threads can run or the reaper has work, they get one turn first, and it returns
/// `false`. `condition` is looked at with interrupts off, before each halt and after it.
/// Interrupts are on afterward, and no lock is held.
///
/// `condition` may not take the kernel lock. The boot CPU counts the time, and its APIC
/// keeps one tick while interrupts are off, so two looks in a row have to end within a
/// tick. Every other CPU can hold that lock for about 1 ms before this one gets it. Of the
/// locks that [`other_work`] takes, that of the scheduler is held for much less. `PCI` is
/// not: a `device_start` reads up to 2,048 entries of a table in one hold, which took 2 ms
/// in emulation (ADR 0062). Only the boot CPU runs so far, so it never waits for that.
pub(crate) fn kernel_wait(mut condition: impl FnMut() -> bool) -> bool {
    synchronization::assert_no_lock("a wait of the kernel thread");
    arch::disable_interrupts();

    let found = wait(|| {
        if condition() {
            return Some(Found::Condition);
        }
        other_work()
    });

    if matches!(found, Found::Condition) {
        arch::enable_interrupts();
        return true;
    }
    do_work(found);
    false
}

/// Lets user threads run while the kernel thread waits for its disk turn.
/// The reaper can be the caller, and its next item can need the same turn.
pub(crate) fn kernel_wait_for_disk(slot: usize) {
    synchronization::assert_no_lock("the kernel thread waits for the disk");
    loop {
        arch::disable_interrupts();
        let next = wait(|| {
            if crate::filesystem::turn::owns_disk(slot) {
                Some(None)
            } else {
                switch::choose(Leave::Ready).map(Some)
            }
        });

        let Some(next) = next else {
            arch::enable_interrupts();
            return;
        };
        switch::perform(next);
    }
}

/// What the kernel thread does for others.
fn other_work() -> Option<Found> {
    if let Some(switch) = switch::choose(Leave::Ready) {
        return Some(Found::Threads(switch));
    }
    reaper::has_work().then_some(Found::Reaper)
}

/// Lets the kernel thread's turn go round: runs the user threads, and then the reaper.
fn do_work(found: Found) {
    if let Found::Threads(switch) = found {
        switch::perform(switch);
    }
    arch::enable_interrupts();
    reaper::run();
}

/// One turn of the user threads and the reaper, without a halt. Returns `false` if they
/// have nothing to do.
#[cfg(any(feature = "test-futex", feature = "test-smp-ipc"))]
pub(crate) fn run_ready() -> bool {
    arch::disable_interrupts();
    let Some(work) = other_work() else {
        arch::enable_interrupts();
        return false;
    };
    do_work(work);
    true
}

/// The idle CPUs.
#[cfg(feature = "test-smp-ipc")]
pub(crate) fn idle_mask() -> &'static IdleMask {
    &IDLE
}
