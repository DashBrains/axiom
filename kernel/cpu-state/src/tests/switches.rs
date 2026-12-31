//! A thread that leaves CPU 0, beside CPU 1 that is idle and somebody who makes the
//! thread ready, marks it, or looks for stopped threads. The claims are real
//! [`Claims`], and the bits those of a real [`IdleMask`].

use super::{cpu, reaches};
use crate::{Claims, IdleMask, Left, Next, Old, Turn};

/// How one kernel differs from the record.
#[derive(Clone, Copy, PartialEq)]
enum Kernel {
    Right,
    /// The claim goes with the choice of the next thread, before the registers are saved.
    DropsClaimEarly,
    /// The last step wakes nobody.
    LastStepIsSilent,
    /// The last step looks whether the thread was made ready before the switch, and not
    /// at its wake flag and its mark.
    LastStepLooksAtState,
    /// The thread is made blocked in one hold, and the next one is chosen in another.
    ParksInTwoHolds,
    /// The reaper takes a thread that a CPU still claims.
    ReaperIgnoresClaims,
    /// The last step does not tell the reaper about a stopped thread.
    LastStepTellsNoReaper,
}

/// Slot 0 is the kernel thread, and slot 1 the thread that leaves.
const THREAD: usize = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Leaving {
    /// It has checked what it waits for, and parks.
    Parks,
    /// Only in the wrong kernel: it is blocked, and nothing is chosen yet.
    IsBlocked,
    /// The next context is chosen, and the registers are not saved.
    Saves,
    LastStep,
    Wakes,
    TellsReaper,
    Over,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Idle {
    Look,
    Set,
    LookAgain,
    Halted,
    /// It runs the thread.
    Runs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Other {
    /// Sets the wake flag or the mark, in one hold.
    Wakes,
    Nudges,
    /// Looks for stopped threads.
    Reaps,
    /// The reaper has found none. Its CPU sleeps until somebody tells it. The steps
    /// between its look and its halt are in the model of the nudges.
    Sleeps,
    Over,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    claims: Claims<2>,
    is_idle: bool,
    is_nudged: bool,
    is_woken: bool,
    is_blocked: bool,
    has_stopped: bool,
    is_saved: bool,
    /// Somebody used the thread or its stack before it was saved.
    is_broken: bool,
    is_reaped: bool,
    is_reaper_told: bool,
    leaving: Leaving,
    idle: Idle,
    other: Other,
}

/// A thread that stops is beside the reaper, and one that parks beside a wake.
fn start(other: Other) -> State {
    let mut claims = Claims::new(0);
    assert_eq!(claims.release(0, cpu(0)), Ok(()));
    let turn = Turn {
        cpu: cpu(0),
        last: 0,
        old: Old::Leaves,
    };
    assert_eq!(
        claims.choose(turn, |slot| slot == THREAD),
        Next::Thread(THREAD)
    );
    State {
        claims,
        is_idle: false,
        is_nudged: false,
        is_woken: false,
        is_blocked: false,
        has_stopped: other == Other::Reaps,
        is_saved: false,
        is_broken: false,
        is_reaped: false,
        is_reaper_told: false,
        leaving: Leaving::Parks,
        idle: Idle::Look,
        other,
    }
}

/// Clears the bit of CPU 1 as `IdleMask::wake` does. The mask is in the state as one
/// `bool`, because CPU 0 never idles here.
fn wake_one(state: &mut State) {
    let mask = IdleMask::new();
    if state.is_idle {
        mask.set(cpu(1));
    }
    mask.wake(1, |_| state.is_nudged = true);
    state.is_idle = !mask.is_empty();
}

fn leave(kernel: Kernel, state: &State) -> Option<State> {
    let mut next = state.clone();
    let is_over = state.is_woken && !state.has_stopped;
    let drop_claim = |next: &mut State| {
        if next.claims.release(THREAD, cpu(0)).is_err() {
            next.is_broken = true;
        }
    };
    next.leaving = match state.leaving {
        Leaving::Parks if is_over => Leaving::Over,
        Leaving::Parks if kernel == Kernel::ParksInTwoHolds => {
            next.is_blocked = true;
            Leaving::IsBlocked
        }
        Leaving::Parks | Leaving::IsBlocked => {
            next.is_blocked = true;
            let turn = Turn {
                cpu: cpu(0),
                last: THREAD,
                old: Old::Leaves,
            };
            // In two holds a wake between them makes the thread choose itself, with a
            // stack pointer that nobody has saved.
            if state.leaving == Leaving::IsBlocked && state.is_woken {
                next.is_broken = true;
            }
            assert_eq!(next.claims.choose(turn, |slot| slot == 0), Next::Thread(0));
            if kernel == Kernel::DropsClaimEarly {
                drop_claim(&mut next);
            }
            Leaving::Saves
        }
        Leaving::Saves => {
            next.is_saved = true;
            Leaving::LastStep
        }
        Leaving::LastStep => {
            if kernel != Kernel::DropsClaimEarly {
                drop_claim(&mut next);
            }
            let can_run = state.is_woken && !state.has_stopped;
            let is_silent = kernel == Kernel::LastStepIsSilent
                || kernel == Kernel::LastStepLooksAtState && state.is_blocked;
            if can_run && !is_silent {
                Leaving::Wakes
            } else if state.has_stopped && kernel != Kernel::LastStepTellsNoReaper {
                Leaving::TellsReaper
            } else {
                Leaving::Over
            }
        }
        Leaving::Wakes => {
            wake_one(&mut next);
            Leaving::Over
        }
        Leaving::TellsReaper => {
            next.is_reaper_told = true;
            Leaving::Over
        }
        Leaving::Over => return None,
    };
    Some(next)
}

fn idle(state: &State) -> Option<State> {
    let mut next = state.clone();
    next.idle = match state.idle {
        Idle::Look | Idle::LookAgain => {
            let turn = Turn {
                cpu: cpu(1),
                last: 0,
                old: Old::IsLeft,
            };
            let can_run =
                |slot| slot == THREAD && state.is_blocked && state.is_woken && !state.has_stopped;
            match next.claims.choose(turn, can_run) {
                Next::Thread(_) => {
                    next.is_idle = false;
                    next.is_broken |= !state.is_saved;
                    Idle::Runs
                }
                Next::Same | Next::Idle if state.idle == Idle::Look => Idle::Set,
                Next::Same | Next::Idle => Idle::Halted,
            }
        }
        Idle::Set => {
            next.is_idle = true;
            Idle::LookAgain
        }
        Idle::Halted if !state.is_nudged => return None,
        Idle::Halted => {
            next.is_nudged = false;
            Idle::Look
        }
        Idle::Runs => return None,
    };
    Some(next)
}

fn other(kernel: Kernel, state: &State) -> Option<State> {
    let mut next = state.clone();
    next.other = match state.other {
        Other::Wakes => {
            next.is_woken = true;
            Other::Nudges
        }
        Other::Nudges => {
            wake_one(&mut next);
            Other::Over
        }
        Other::Reaps => {
            let is_left =
                state.claims.holder(THREAD).is_none() || kernel == Kernel::ReaperIgnoresClaims;
            if state.has_stopped && state.is_blocked && is_left {
                next.is_reaped = true;
                next.is_broken |= !state.is_saved;
                Other::Over
            } else {
                Other::Sleeps
            }
        }
        Other::Sleeps if !state.is_reaper_told => return None,
        Other::Sleeps => {
            next.is_reaper_told = false;
            Other::Reaps
        }
        Other::Over => return None,
    };
    Some(next)
}

fn fails(kernel: Kernel, start: State) -> bool {
    let steps = |state: &State| {
        [leave(kernel, state), idle(state), other(kernel, state)]
            .into_iter()
            .flatten()
            .collect()
    };
    reaches(start, steps, |state, next| {
        // The thread was woken, and either CPU goes on with it.
        let is_lost = !state.has_stopped && state.is_blocked && state.idle != Idle::Runs;
        let is_kept = state.has_stopped && !state.is_reaped;
        state.is_broken || next == 0 && (is_lost || is_kept)
    })
}

#[test]
fn a_thread_that_is_woken_while_it_leaves_runs_with_its_registers() {
    let wrong = [
        Kernel::DropsClaimEarly,
        Kernel::LastStepIsSilent,
        Kernel::LastStepLooksAtState,
        Kernel::ParksInTwoHolds,
    ];
    assert!(!fails(Kernel::Right, start(Other::Wakes)));
    for kernel in wrong {
        assert!(fails(kernel, start(Other::Wakes)));
    }
}

#[test]
fn a_thread_that_stops_is_reaped_after_its_cpu_has_left_its_stack() {
    assert!(!fails(Kernel::Right, start(Other::Reaps)));
    let wrong = [
        Kernel::DropsClaimEarly,
        Kernel::ReaperIgnoresClaims,
        Kernel::LastStepTellsNoReaper,
    ];
    for kernel in wrong {
        assert!(fails(kernel, start(Other::Reaps)));
    }
}

/// Nobody took the bit, or somebody did before the CPU left.
#[test]
fn a_cpu_knows_whether_it_was_woken() {
    let mask = IdleMask::new();
    mask.set(cpu(1));
    assert_eq!(mask.leave(cpu(1), Left::ByItself), Left::ByItself);
    assert_eq!(mask.leave(cpu(1), Left::ByItself), Left::Woken);
    mask.set(cpu(1));
    assert_eq!(mask.leave(cpu(1), Left::Woken), Left::Woken);
}
