//! The switch from one thread to the next (S2, S4, I7, ADR 0062).
//!
//! 1. [`choose`] has one hold of the scheduler lock. It takes the last look at the
//!    running thread, gives it its new state, and claims the next one.
//! 2. [`perform`] exchanges registers, changes the address space and port bitmap,
//!    and switches stacks. The return to user mode restores the new process's port grants.
//! 3. [`finish`] is the first thing on the new stack. It drops the claim on the thread
//!    that the CPU has left, and looks whether that one can run again by now.
//!
//! Until the last step no CPU runs the old thread and nobody frees its stack. A wake
//! or a mark in this window finds the thread claimed, and the last step sees it.
//! Interrupts are off from the choice to the end of the last step.

use core::sync::atomic::Ordering;

use cpu_state::{CpuIndex, Next, Old, Turn};

#[cfg(feature = "qemu-test")]
use super::SWITCH_INS;
use super::cpu::{self, IDLE};
use super::idle::{Wake, work_for_kernel_thread};
use super::{
    Block, CONTEXTS, KERNEL_THREAD, SAVE_AREAS, SCHEDULER, STOPPED, Scheduler, ThreadSet,
    ThreadState, has_ports, identity,
};
use crate::arch::{self, user};
use crate::objects::ports;
use crate::process::usermode;
use crate::synchronization;
#[cfg(feature = "test-smp-ipc")]
use crate::tests::smp_ipc::{Point, at};

/// How the running thread leaves the CPU.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Leave {
    /// It can go on at any time.
    Ready,
    /// It waits.
    Parks(Block),
    /// It has a mark and never comes back.
    Stops,
}

/// A thread that this CPU has claimed, and the one that it leaves for it.
#[must_use = "the next thread is claimed, and this CPU has to switch to it"]
pub(super) struct Switch {
    /// The CPU that switches. It stays the same until the stack changes.
    cpu: CpuIndex,
    from: usize,
    /// Whether the old thread comes back and needs its registers.
    comes_back: bool,
    to: usize,
    /// The address-space root of the next thread.
    root: u64,
}

/// Chooses the thread that runs next on this CPU. `None` if the running one goes on,
/// because its wait is over, or because it can run and no other one can. Interrupts must
/// be off.
pub(super) fn choose(leave: Leave) -> Option<Switch> {
    synchronization::assert_no_lock("a switch");
    #[cfg(feature = "test-smp-ipc")]
    if matches!(leave, Leave::Parks(_)) {
        at(Point::Park);
    }

    let (index, cpu) = cpu::here();
    let from = cpu.current();
    let mut scheduler = SCHEDULER.lock();
    let Scheduler {
        slots,
        claims,
        kernel_root,
        #[cfg(feature = "smp-user-hooks")]
        placement,
        ..
    } = &mut *scheduler;
    let old = match leave {
        Leave::Ready if from == IDLE => Old::IsLeft,
        Leave::Ready => Old::GoesOn,
        Leave::Parks(block) => {
            let slot = slots.get_mut(from)?;
            if slot.is_over(block) {
                return None;
            }
            slot.state = ThreadState::Blocked(block);
            #[cfg(feature = "test-shm")]
            crate::tests::shm::record_park(from);
            Old::Leaves
        }
        Leave::Stops => {
            let slot = slots.get_mut(from)?;
            let Some(end) = slot.mark else {
                panic!("a thread stops without a mark (S4)");
            };
            slot.state = ThreadState::Stopped(end);
            Old::Leaves
        }
    };

    let turn = Turn {
        cpu: index,
        last: if from == IDLE {
            cpu.last_thread()
        } else {
            from
        },
        old,
    };
    let to = match claims.choose(turn, |slot| {
        #[cfg(feature = "smp-user-hooks")]
        if let Some(Some(target)) = placement.get(slot)
            && *target != index
        {
            return false;
        }
        slots.get(slot).is_some_and(|s| s.can_run())
    }) {
        Next::Thread(to) => to,
        Next::Same => return None,
        Next::Idle if from == IDLE => return None,
        Next::Idle if index == CpuIndex::BOOT => panic!("the kernel thread is not ready (S3)"),
        Next::Idle => IDLE,
    };
    if leave == Leave::Ready
        && let Some(slot) = slots.get_mut(from)
    {
        slot.state = ThreadState::Runnable;
    }
    if to != IDLE {
        let Some(next) = slots.get_mut(to) else {
            panic!("slot {to} is claimed and does not exist");
        };
        next.state = ThreadState::Running;
    }
    // SAFETY: the scheduler lock keeps this slot from being changed.
    let root = unsafe { identity::at(to) }.map_or(*kernel_root, |caller| caller.root.root());
    cpu.leave(from);
    Some(Switch {
        cpu: index,
        from,
        comes_back: leave != Leave::Stops,
        to,
        root,
    })
}

/// Switches to the chosen thread. Returns when the old one is switched in again, on
/// whichever CPU that is. Interrupts must be off, and no lock is held. The order of the
/// steps is part of I7.
pub(super) fn perform(switch: Switch) {
    let Switch {
        cpu,
        from,
        comes_back,
        to,
        root,
    } = switch;

    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::switched(from, to);

    if comes_back && let Some(area) = SAVE_AREAS.get(from) {
        // SAFETY: interrupts are disabled. The area belongs to the thread
        // that is switched out, which no CPU runs before the last step.
        unsafe { area.save() };
    }
    #[cfg(feature = "test-smp-ipc")]
    at(Point::Saved);
    if let Some(area) = SAVE_AREAS.get(to) {
        // SAFETY: interrupts are disabled. The area belongs to the thread
        // that is switched in, which this CPU has claimed, and the registers of
        // the last user thread are saved: above, or when that one was switched out.
        unsafe { area.load() };
        // SAFETY: the slot's kernel stack is mapped and belongs to the thread
        // being switched in; no user code runs until that thread resumes. `choose`
        // has read the index of this CPU, and interrupts were off since.
        unsafe { arch::set_kernel_entry_stack(cpu, usermode::kernel_stack_top(to)) };
    }
    // SAFETY: `root` is the kernel's table or the live address space of the
    // thread's process: a live thread keeps its process, and with it the
    // address space (S5), and every address space shares the
    // kernel half (P6), so this code stays mapped. `choose` has read the index of
    // this CPU, and interrupts were off since.
    unsafe { arch::switch_address_space(cpu, root) };

    // After the root publication, a grant missed here sees this CPU in
    // its confirmation scan. IRQs are still masked, and no user instruction
    // can run before we close the previous process's bitmap.
    let running = cpu::of(cpu);
    if ports::active() {
        // SAFETY: this CPU has not yet released the slot it is leaving.
        let previous = unsafe { identity::at(from) }.map_or(0, |caller| caller.process.to_raw());
        // SAFETY: this CPU claimed the next slot in choose().
        let process = unsafe { identity::at(to) }.map_or(0, |caller| caller.process.to_raw());
        if process != previous {
            if arch::ports_enabled(cpu) {
                arch::invalidate_ports(cpu);
            }
            if has_ports(to, process) {
                arch::mark_ports_dirty(cpu);
            }
        }
    }
    running.set_running(to);
    #[cfg(feature = "qemu-test")]
    if let Some(cell) = SWITCH_INS.get(to) {
        cell.fetch_add(1, Ordering::Relaxed);
    }

    let context = |slot| {
        if slot == IDLE {
            Some(&running.idle_context)
        } else {
            CONTEXTS.get(slot)
        }
    };
    let (Some(save), Some(next)) = (context(from), context(to)) else {
        panic!("a switch between slots {from} and {to}, which do not exist");
    };
    // SAFETY: interrupts are disabled; `save` is the current thread's cell,
    // and `next` holds a stack pointer saved by `switch_context` or prepared
    // by `prepare_user_stack` for a thread that is not running and that this CPU
    // has claimed. The kernel entry stack and address space are set for it above.
    unsafe { user::switch_context(save.as_ptr(), next.load(Ordering::Acquire)) };

    finish();
}

/// What the last step finds out about the old thread.
enum Left {
    CanRun(Wake),
    HasStopped,
    /// It waits, or it is the kernel thread, which gets its turn on this CPU.
    Nothing,
}

/// The last step of a switch, on the stack of the new thread. A thread that runs for the
/// first time calls it before it looks at its mark. Interrupts are off.
pub(super) fn finish() {
    #[cfg(feature = "test-smp-ipc")]
    at(Point::LastStep);

    let (index, cpu) = cpu::here();
    let Some(left) = cpu.take_left() else {
        panic!("a switch without a thread that was left (S4)");
    };
    if left == IDLE {
        return;
    }
    let found = {
        let mut scheduler = SCHEDULER.lock();
        if scheduler.claims.release(left, index).is_err() {
            panic!("this CPU left slot {left} without a claim on it (S4)");
        }
        #[cfg(feature = "test-delegate-smp")]
        crate::tests::delegate_smp::claim_released(left);
        match scheduler.slots.get(left) {
            Some(slot) if matches!(slot.state, ThreadState::Stopped(_)) => {
                STOPPED.fetch_or(1 << left, Ordering::Release);
                Left::HasStopped
            }
            Some(slot) if left != KERNEL_THREAD && slot.can_run() => {
                Left::CanRun(Wake::for_threads(&scheduler, ThreadSet::only(left)))
            }
            _ => Left::Nothing,
        }
    };

    match found {
        Left::CanRun(wake) => wake.send(),
        Left::HasStopped => work_for_kernel_thread(),
        Left::Nothing => {}
    }
}
