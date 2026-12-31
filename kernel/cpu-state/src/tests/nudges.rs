//! CPUs that go idle beside those that wake them, in every order of their steps. The
//! bits are those of a real [`IdleMask`], and the steps are those of its functions, with
//! `take` as two steps.

use super::{cpu, reaches};
use crate::{IdleMask, Left};

/// How one kernel differs from the record.
#[derive(Clone, Copy, PartialEq)]
enum Kernel {
    Right,
    /// A waker nudges the CPU that it chose, also if the bit is clear by now.
    ClearsWithoutClaim,
    /// A CPU that somebody has woken wakes no other one.
    PassesNothingOn,
    /// A CPU sets its bit again before the look that follows its halt.
    SetsBitBeforeLook,
    /// A CPU does not look whether its bit was clear when it sets it.
    SetHidesClaim,
    /// The boot CPU wakes nobody when it leaves for the kernel thread's work.
    WorkPassesNothingOn,
    /// It halts directly after it has set its bit.
    LooksOnce,
    /// A waker wakes one CPU, however many threads it has made ready.
    WakesOne,
    /// The kernel thread's work is stored without a nudge.
    WorkIsSilent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum At {
    /// The look after `hlt`, the bit, the look after it, and `hlt`.
    Look,
    Set,
    LookAgain {
        was_taken: bool,
    },
    Halted,
    Leave {
        was_taken: bool,
        for_kernel: bool,
    },
    /// Makes these threads ready, and then wakes this many CPUs.
    Store {
        threads: u8,
        wakes: u8,
    },
    /// Stores work for the kernel thread, and then nudges the boot CPU if it is idle.
    StoreKernelWork,
    NudgeBoot,
    /// Reads the mask, and then takes the bit that it chose.
    Choose {
        wakes: u8,
    },
    Take {
        bit: usize,
        wakes: u8,
    },
    Done,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    at: Vec<At>,
    mask: u64,
    nudged: u8,
    ready: u8,
    kernel_work: bool,
}

fn step(kernel: Kernel, state: &State, index: usize) -> Option<State> {
    let mut next = state.clone();
    let mask = mask_of(state.mask);
    let at = state.at[index];
    next.at[index] = match at {
        // One hold of the scheduler lock: look, and claim the lowest thread.
        At::Look | At::LookAgain { .. } => {
            let was_taken = at == At::LookAgain { was_taken: true };
            if index == 0 && state.kernel_work {
                next.kernel_work = false;
                At::Leave {
                    was_taken,
                    for_kernel: true,
                }
            } else if state.ready != 0 {
                next.ready &= state.ready - 1;
                At::Leave {
                    was_taken,
                    for_kernel: false,
                }
            } else if at == At::Look {
                At::Set
            } else {
                At::Halted
            }
        }
        At::Set => {
            let was_taken = !mask.set(cpu(index)) && kernel != Kernel::SetHidesClaim;
            if kernel == Kernel::LooksOnce {
                At::Halted
            } else {
                At::LookAgain { was_taken }
            }
        }
        At::Halted if state.nudged & (1 << index) == 0 => return None,
        At::Halted => {
            next.nudged &= !(1 << index);
            if kernel == Kernel::SetsBitBeforeLook {
                mask.set(cpu(index));
            }
            At::Look
        }
        At::Leave {
            was_taken,
            for_kernel,
        } => {
            let seen = if was_taken {
                Left::Woken
            } else {
                Left::ByItself
            };
            let passes_on = mask.leave(cpu(index), seen) == Left::Woken
                && kernel != Kernel::PassesNothingOn
                && !(for_kernel && kernel == Kernel::WorkPassesNothingOn);
            if passes_on {
                At::Choose { wakes: 1 }
            } else {
                At::Done
            }
        }
        At::Store { threads, wakes } => {
            next.ready |= threads;
            let wakes = if kernel == Kernel::WakesOne { 1 } else { wakes };
            At::Choose { wakes }
        }
        At::StoreKernelWork => {
            next.kernel_work = true;
            if kernel == Kernel::WorkIsSilent {
                At::Done
            } else {
                At::NudgeBoot
            }
        }
        At::NudgeBoot => {
            if mask.needs_nudge(cpu(0)) {
                next.nudged |= 1;
            }
            At::Done
        }
        At::Choose { wakes: 0 } => At::Done,
        At::Choose { wakes } => match mask.first() {
            None => At::Done,
            Some(chosen) => At::Take {
                bit: chosen.get(),
                wakes,
            },
        },
        At::Take { bit, wakes } => {
            if mask.clear(cpu(bit)) || kernel == Kernel::ClearsWithoutClaim {
                next.nudged |= 1 << bit;
                At::Choose { wakes: wakes - 1 }
            } else {
                At::Choose { wakes }
            }
        }
        At::Done => return None,
    };
    next.mask = bits_of(&mask);
    Some(next)
}

fn mask_of(bits: u64) -> IdleMask {
    let mask = IdleMask::new();
    for index in (0..crate::MAX_CPUS).filter(|index| bits & (1 << index) != 0) {
        mask.set(cpu(index));
    }
    mask
}

fn bits_of(mask: &IdleMask) -> u64 {
    (0..crate::MAX_CPUS)
        .filter(|&index| mask.contains(cpu(index)))
        .fold(0, |bits, index| bits | 1 << index)
}

/// Whether some order ends with work left while a CPU that can do it sleeps.
fn loses_work(kernel: Kernel, start: State) -> bool {
    let steps = |state: &State| {
        (0..state.at.len())
            .filter_map(|index| step(kernel, state, index))
            .collect()
    };
    reaches(start, steps, |state, next| {
        let sleeps = state.at.contains(&At::Halted);
        let is_missed = sleeps && state.ready != 0;
        next == 0 && (is_missed || state.at[0] == At::Halted && state.kernel_work)
    })
}

/// `idle` CPUs sleep, and those in `nudged` have a nudge for another reason.
fn start(idle: usize, nudged: u8, wakers: &[At]) -> State {
    let mut at = vec![At::Halted; idle];
    at.extend(wakers);
    State {
        at,
        mask: (1 << idle) - 1,
        nudged,
        ready: 0,
        kernel_work: false,
    }
}

/// A handler does not know who waits, so it wakes one CPU.
const fn handler(threads: u8) -> At {
    At::Store { threads, wakes: 1 }
}

fn fails(kernel: Kernel, idle: usize, wakers: &[At]) -> bool {
    (0..1 << idle).any(|nudged| loses_work(kernel, start(idle, nudged, wakers)))
}

#[test]
fn one_interrupt_that_makes_two_threads_ready() {
    for idle in 2..=3 {
        let wakers = [handler(0b11)];
        assert!(!fails(Kernel::Right, idle, &wakers));
        assert!(fails(Kernel::ClearsWithoutClaim, idle, &wakers));
        assert!(fails(Kernel::PassesNothingOn, idle, &wakers));
        assert!(fails(Kernel::SetsBitBeforeLook, idle, &wakers));
        assert!(fails(Kernel::SetHidesClaim, idle, &wakers));
        assert!(fails(Kernel::LooksOnce, idle, &wakers));
    }
}

#[test]
fn two_wakers_at_once() {
    for idle in 2..=3 {
        assert!(!fails(Kernel::Right, idle, &[handler(0b01), handler(0b10)]));
        assert!(!fails(
            Kernel::Right,
            idle,
            &[handler(0b011), handler(0b100)]
        ));
        assert!(fails(
            Kernel::ClearsWithoutClaim,
            idle,
            &[handler(0b01), handler(0b10)]
        ));
    }
}

/// The wake itself takes a bit for each thread, and does not leave that to the CPUs
/// that it wakes.
#[test]
fn a_wake_of_three_threads_takes_three_cpus() {
    let wake = At::Store {
        threads: 0b111,
        wakes: 3,
    };
    let taken = |kernel| {
        let mut state = start(3, 0, &[wake]);
        while let Some(next) = step(kernel, &state, 3) {
            state = next;
        }
        (state.mask, state.nudged)
    };
    assert_eq!(taken(Kernel::Right), (0, 0b111));
    assert_eq!(taken(Kernel::WakesOne), (0b110, 0b001));
    assert!(!fails(Kernel::Right, 3, &[wake]));
}

/// The boot CPU has a nudge for the kernel thread and keeps its bit.
#[test]
fn work_for_the_kernel_thread_hides_no_thread() {
    let with_work = |kernel, idle, wakers: &[At]| {
        let mut state = start(idle, 1, wakers);
        state.kernel_work = true;
        loses_work(kernel, state)
    };
    for wakers in [
        &[handler(0b01)][..],
        &[handler(0b11)],
        &[handler(0b01), handler(0b10)],
    ] {
        for idle in 2..=3 {
            assert!(!with_work(Kernel::Right, idle, wakers));
        }
    }
    assert!(with_work(Kernel::WorkPassesNothingOn, 2, &[handler(0b01)]));
}

#[test]
fn work_for_the_kernel_thread_reaches_the_boot_cpu() {
    let wakers = [At::StoreKernelWork, handler(0b1)];
    for idle in 1..=3 {
        assert!(!fails(Kernel::Right, idle, &wakers));
        assert!(!fails(Kernel::Right, idle, &wakers[..1]));
        // Without another wake, so that nothing else ends the halt.
        assert!(fails(Kernel::WorkIsSilent, idle, &wakers[..1]));
    }
}
