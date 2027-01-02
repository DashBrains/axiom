//! Idle CPUs, those that wake them, and the waits of the kernel thread, which is the
//! idle context of the boot CPU (S3, S6, ADR 0062).
//!
//! Both the kernel thread and the secondary idle contexts use [`IdleMask`].

use cpu_state::{CpuIndex, IdleMask, Left, Steps, ThreadPlace};

use super::Scheduler;
use super::switch::{self, Leave, Switch};
use crate::objects::reaper;
use crate::{arch, console, synchronization};

static IDLE: IdleMask = IdleMask::new();

/// The idle CPUs to wake for threads that just became ready. Take it in the hold that
/// makes them ready, and send it after that hold.
pub(super) struct Wake {
    any: usize,
    /// The CPUs on which a test placed some of the threads.
    #[cfg(feature = "smp-user-hooks")]
    placed: u64,
}

impl Wake {
    #[inline]
    #[cfg(not(feature = "smp-user-hooks"))]
    pub(super) const fn for_place(_: &Scheduler, place: ThreadPlace) -> Self {
        Self {
            any: place.is_user() as usize,
        }
    }

    #[inline]
    #[cfg(feature = "smp-user-hooks")]
    pub(super) fn for_place(scheduler: &Scheduler, place: ThreadPlace) -> Self {
        if !place.is_user() {
            return Self { any: 0, placed: 0 };
        }
        if let Some(cpu) = scheduler
            .inner(place.index())
            .and_then(|inner| inner.placement)
        {
            Self {
                any: 0,
                placed: 1 << cpu.get(),
            }
        } else {
            Self { any: 1, placed: 0 }
        }
    }

    pub(super) const fn from_counts(
        any: usize,
        #[cfg(feature = "smp-user-hooks")] placed: u64,
    ) -> Self {
        Self {
            any,
            #[cfg(feature = "smp-user-hooks")]
            placed,
        }
    }

    pub(super) fn send(self) {
        #[cfg(feature = "smp-user-hooks")]
        nudge_placed(self.placed);
        wake_cpus(self.any);
    }
}

/// Leaves the idle bits set. Only these CPUs may run the threads, so the wake must not
/// go on to other CPUs.
#[cfg(feature = "smp-user-hooks")]
fn nudge_placed(mut cpus: u64) {
    while let Some(cpu) = CpuIndex::new(cpus.trailing_zeros() as usize) {
        if IDLE.needs_nudge(cpu) {
            nudge(cpu);
        }
        cpus &= cpus - 1;
    }
}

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
    #[cfg(feature = "test-serial-input")]
    crate::tests::serial_input::check_wake_order();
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
    #[cfg(feature = "test-serial-input")]
    crate::tests::serial_input::check_wake_order();
    #[cfg(feature = "test-smp-ipc")]
    if crate::tests::smp_ipc::nudged(cpu) {
        return;
    }

    arch::nudge(cpu);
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
        #[cfg(feature = "test-serial-input")]
        crate::tests::serial_input::before_halt();
        #[cfg(feature = "test-smp-ipc")]
        crate::tests::smp_ipc::before_halt();
        #[cfg(feature = "test-smp-files")]
        crate::tests::smp_files::before_halt();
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

/// Runs user threads on a secondary CPU from its private idle stack. Returns with
/// interrupts enabled when an architecture test has asked for work on that stack.
pub(crate) fn secondary_wait<W>(mut pending: impl FnMut() -> Option<W>) -> W {
    arch::disable_interrupts();
    loop {
        let next = wait(|| {
            if let Some(work) = pending() {
                Some(Ok(work))
            } else {
                switch::choose(Leave::Ready).map(Err)
            }
        });
        match next {
            Ok(work) => {
                arch::enable_interrupts();
                return work;
            }
            Err(next) => switch::perform(next),
        }
    }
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
/// tick. The scheduler lock is held for a few steps. The look reads device
/// reset deadlines from the publication without waiting for a hold of `PCI`.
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
        console::flush_log();
        return true;
    }
    do_work(found);
    false
}

/// Gives user threads and independent kernel work a turn without entering
/// the executor.
pub(crate) fn work_while_waiting() {
    synchronization::assert_no_lock("cooperative wait of the kernel thread");
    debug_assert!(super::is_kernel_thread() && arch::interrupts_enabled());

    arch::disable_interrupts();
    if let Some(next) = switch::choose(Leave::Ready) {
        switch::perform(next);
    }
    arch::enable_interrupts();
    reaper::run_while_waiting();
}

/// Waits for handover. On an idle CPU a tick opens another turn of work.
pub(crate) fn kernel_wait_for_disk(place: ThreadPlace) {
    synchronization::assert_no_lock("the kernel thread waits for the disk");
    reaper::assert_can_wait_for_disk();
    let owns = || crate::filesystem::turn::owns_disk(place);
    while !owns() {
        work_while_waiting();
        arch::disable_interrupts();
        let started = super::clock::ticks();
        let next = wait(|| {
            if owns()
                || crate::filesystem::turn::reaper_granted()
                || super::clock::ticks() != started
            {
                Some(None)
            } else {
                switch::choose(Leave::Ready).map(Some)
            }
        });

        if let Some(next) = next {
            switch::perform(next);
        }
        arch::enable_interrupts();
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
    console::flush_log();
}

/// One turn of the user threads and the reaper, without a halt. Returns `false` if they
/// have nothing to do.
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
#[cfg(any(
    feature = "test-smp",
    feature = "test-smp-ipc",
    feature = "test-serial-input"
))]
pub(crate) fn idle_mask() -> &'static IdleMask {
    &IDLE
}
