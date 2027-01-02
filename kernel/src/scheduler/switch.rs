//! The switch from one thread to the next (S2, S4, I7, ADR 0062).
//!
//! 1. [`choose`] has one hold of the scheduler lock. It promotes ready polled/timed
//!    waiters, takes the last look at the running thread, gives it its new state,
//!    and claims the next one from the FIFO runnable queue.
//! 2. [`perform`] exchanges registers, changes the address space and port bitmap,
//!    and switches stacks. The return to user mode restores the new process's port grants.
//! 3. [`finish`] is the first thing on the new stack. It drops the generational claim
//!    on the thread that the CPU has left, and enqueues it on `runnable` or `stopped`.

use core::sync::atomic::Ordering;

use cpu_state::{CpuIndex, Next, Old, ThreadPlace, Turn};

use super::cpu;
use super::idle::{Wake, work_for_kernel_thread};
use super::{
    Block, HAS_STOPPED, QueueKind, SCHEDULER, ThreadSlot, ThreadState, has_ports_slot, kernel_slot,
    slot_ref,
};
use crate::arch::{self, user};
use crate::objects::ports;
use crate::synchronization;
#[cfg(feature = "test-smp-ipc")]
use crate::tests::smp_ipc::{Point, at};

/// How the running thread leaves the CPU.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Leave {
    Ready,
    Parks(Block),
    Stops,
}

/// A thread that this CPU has claimed, and the one that it leaves for it.
#[must_use = "the next thread is claimed, and this CPU has to switch to it"]
pub(super) struct Switch {
    cpu: CpuIndex,
    from: ThreadPlace,
    from_slot: Option<&'static ThreadSlot>,
    comes_back: bool,
    to: ThreadPlace,
    to_slot: Option<&'static ThreadSlot>,
    root: u64,
}

/// Chooses the thread that runs next on this CPU. Interrupts must be off.
pub(super) fn choose(leave: Leave) -> Option<Switch> {
    synchronization::assert_no_lock("a switch");
    #[cfg(feature = "test-smp-ipc")]
    if matches!(leave, Leave::Parks(_)) {
        at(Point::Park);
    }

    let (index, cpu) = cpu::here();
    let from = cpu.current();
    let from_slot = cpu.current_slot();
    let mut scheduler = SCHEDULER.lock();
    scheduler.promote_ready_waiters();

    let old = match leave {
        Leave::Ready if from == ThreadPlace::IDLE => Old::IsLeft,
        Leave::Ready => Old::GoesOn,
        Leave::Parks(block) => {
            let slot = from_slot?;
            let inner = scheduler.slot_inner_mut(slot);
            if inner.is_over(slot, block) {
                return None;
            }
            inner.state = ThreadState::Blocked(block);
            scheduler.enqueue_blocked(from.index(), block);
            #[cfg(feature = "test-shm")]
            crate::tests::shm::record_park(from.index());
            Old::Leaves
        }
        Leave::Stops => {
            let slot = from_slot?;
            let inner = scheduler.slot_inner_mut(slot);
            let Some(end) = inner.mark else {
                panic!("a thread stops without a mark (S4)");
            };
            inner.state = ThreadState::Stopped(end);
            Old::Leaves
        }
    };

    let turn = Turn { cpu: index, old };
    let candidate = if index == CpuIndex::BOOT
        && from != ThreadPlace::KERNEL
        && scheduler.should_run_kernel()
    {
        Some(ThreadPlace::KERNEL)
    } else {
        scheduler.first_runnable(index).or_else(|| {
            (index == CpuIndex::BOOT && from != ThreadPlace::KERNEL).then_some(ThreadPlace::KERNEL)
        })
    };
    let to = match scheduler.claims.claim_next(turn, candidate) {
        Next::Thread(to) => to,
        Next::Same => return None,
        Next::Idle if from == ThreadPlace::IDLE => return None,
        Next::Idle if index == CpuIndex::BOOT => panic!("the kernel thread is not ready (S3)"),
        Next::Idle => ThreadPlace::IDLE,
    };

    if index == CpuIndex::BOOT {
        if from == ThreadPlace::KERNEL {
            scheduler.boot_turns = 1;
            scheduler.kernel_left_tick = super::clock::ticks();
        } else if to != ThreadPlace::KERNEL {
            scheduler.boot_turns += 1;
        }
    }
    if leave == Leave::Ready
        && let Some(slot) = from_slot
    {
        scheduler.slot_inner_mut(slot).state = ThreadState::Runnable;
    }
    let to_slot = if to.is_user() {
        slot_ref(to.index())
    } else {
        None
    };
    if let Some(slot) = to_slot {
        let to_node = super::Scheduler::node_of(to);
        scheduler.unlink(to_node);
        scheduler.slot_inner_mut(slot).state = ThreadState::Running;
    }
    // SAFETY: `SCHEDULER` keeps this slot from changing.
    let root = to_slot
        .and_then(|slot| unsafe { slot.caller.get() })
        .map_or(scheduler.kernel_root, |caller| caller.root.root());
    cpu.leave(from);
    Some(Switch {
        cpu: index,
        from,
        from_slot,
        comes_back: leave != Leave::Stops,
        to,
        to_slot,
        root,
    })
}

/// Switches to the chosen thread. Interrupts must be off, and no lock is held (I7).
pub(super) fn perform(switch: Switch) {
    let Switch {
        cpu,
        from,
        from_slot,
        comes_back,
        to,
        to_slot,
        root,
    } = switch;

    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::switched(
        if from.is_user() {
            from.index()
        } else {
            super::KERNEL_THREAD
        },
        if to.is_user() {
            to.index()
        } else {
            super::KERNEL_THREAD
        },
    );

    if comes_back && let Some(slot) = from_slot {
        // SAFETY: interrupts are disabled and `from` stays claimed until `finish`.
        unsafe { slot.save_area.save() };
    }
    #[cfg(feature = "test-smp-ipc")]
    at(Point::Saved);
    if let Some(slot) = to_slot {
        // SAFETY: interrupts are disabled and this CPU claimed `to`.
        unsafe { slot.save_area.load() };
        let stack_top = slot.stack_top.load(Ordering::Relaxed);
        // SAFETY: `stack_top` is mapped and owned by `to`; interrupts are off.
        unsafe { arch::set_kernel_entry_stack(cpu, stack_top) };
    }
    // SAFETY: `root` is the kernel's table or the live address space of `to` (S5, P6).
    unsafe { arch::switch_address_space(cpu, root) };

    let running = cpu::of(cpu);
    if ports::active() {
        // SAFETY: this CPU holds its claims on both `from` and `to`.
        let previous = from_slot
            .and_then(|slot| unsafe { slot.caller.get() })
            .map_or(0, |caller| caller.process.to_raw());
        // SAFETY: as above.
        let process = to_slot
            .and_then(|slot| unsafe { slot.caller.get() })
            .map_or(0, |caller| caller.process.to_raw());
        if process != previous {
            if arch::ports_enabled(cpu) {
                arch::invalidate_ports(cpu);
            }
            if let Some(slot) = to_slot
                && has_ports_slot(slot, process)
            {
                arch::mark_ports_dirty(cpu);
            }
        }
    }
    running.set_running(to, to_slot);
    #[cfg(feature = "qemu-test")]
    if let Some(slot) = to_slot {
        slot.switch_ins.fetch_add(1, Ordering::Relaxed);
    } else if to == ThreadPlace::KERNEL {
        kernel_slot().switch_ins.fetch_add(1, Ordering::Relaxed);
    }

    let save = if let Some(slot) = from_slot {
        &slot.context
    } else if from == ThreadPlace::IDLE {
        &running.idle_context
    } else {
        &kernel_slot().context
    };
    let next = if let Some(slot) = to_slot {
        &slot.context
    } else if to == ThreadPlace::IDLE {
        &running.idle_context
    } else {
        &kernel_slot().context
    };
    // SAFETY: interrupts are off; `save` belongs to `from`, `next` holds the saved
    // stack pointer of claimed thread `to`, and entry stack + CR3 are set above.
    unsafe { user::switch_context(save.as_ptr(), next.load(Ordering::Acquire)) };

    finish();
}

enum Left {
    CanRun(Wake),
    HasStopped,
    Nothing,
}

/// The last step of a switch, on the stack of the new thread. Interrupts are off.
pub(super) fn finish() {
    #[cfg(feature = "test-smp-ipc")]
    at(Point::LastStep);

    let (index, cpu) = cpu::here();
    let Some(left) = cpu.take_left() else {
        panic!("a switch without a thread that was left (S4)");
    };
    if left == ThreadPlace::IDLE {
        return;
    }
    let found = {
        let mut scheduler = SCHEDULER.lock();
        if scheduler.claims.release(left, index).is_err() {
            panic!("this CPU left place {left:?} without a matching claim (S4)");
        }
        #[cfg(feature = "test-delegate-smp")]
        if left.is_user() {
            crate::tests::delegate_smp::claim_released(left.index());
        }
        if left == ThreadPlace::KERNEL {
            Left::Nothing
        } else {
            let state = scheduler.slot_for_place(left).map(|slot| {
                let inner = scheduler.slot_inner_mut(slot);
                (inner.state, inner.can_run(slot))
            });
            let node = super::Scheduler::node_of(left);
            match state {
                Some((ThreadState::Stopped(_), _)) => {
                    scheduler.push_back(QueueKind::Stopped, node);
                    HAS_STOPPED.store(true, Ordering::Release);
                    Left::HasStopped
                }
                Some((_, true)) => {
                    scheduler.push_back(QueueKind::Runnable, node);
                    Left::CanRun(Wake::for_place(&scheduler, left))
                }
                _ => Left::Nothing,
            }
        }
    };

    match found {
        Left::CanRun(wake) => wake.send(),
        Left::HasStopped => work_for_kernel_thread(),
        Left::Nothing => {}
    }
}
