//! The choice of the next thread, for every set of ready threads and claims.

use super::cpu;
use crate::{Claims, CpuIndex, Next, NotClaimed, Old, Turn};

const SLOTS: usize = 5;
/// The last slot, as in the kernel.
const KERNEL: usize = SLOTS - 1;

fn has(set: u32, slot: usize) -> bool {
    set & (1 << slot) != 0
}

/// Claims of CPU 2 on the slots of `set`, and that of the boot CPU on its own thread.
fn claimed(set: u32) -> Claims<SLOTS> {
    let mut claims = Claims::new(KERNEL);
    for slot in (0..KERNEL).filter(|&slot| has(set, slot)) {
        let turn = Turn {
            cpu: cpu(2),
            last: 0,
            old: Old::IsLeft,
        };
        assert_eq!(claims.choose(turn, |at| at == slot), Next::Thread(slot));
    }
    claims
}

#[test]
fn a_claimed_thread_is_never_chosen() {
    for (claims, ready) in (0..1 << KERNEL).flat_map(|set| (0..1 << SLOTS).map(move |r| (set, r))) {
        for (last, old) in (0..SLOTS)
            .flat_map(|last| [Old::GoesOn, Old::Leaves, Old::IsLeft].map(|old| (last, old)))
        {
            for index in [CpuIndex::BOOT, cpu(1)] {
                let mut table = claimed(claims);
                // The kernel thread is free for the boot CPU.
                table.release(KERNEL, CpuIndex::BOOT).expect("its claim");
                let before = table.clone();
                let turn = Turn {
                    cpu: index,
                    last,
                    old,
                };
                let next = table.choose(turn, |slot| has(ready, slot));

                let is_free = |slot: usize| {
                    has(ready, slot)
                        && before.holder(slot).is_none()
                        && (slot != KERNEL || index == CpuIndex::BOOT)
                };
                match next {
                    Next::Thread(slot) => {
                        assert!(is_free(slot));
                        assert_eq!(table.holder(slot), Some(index));
                        assert_eq!(table.count(), before.count() + 1);
                        // It is the first one of the round.
                        let distance = |slot: usize| (slot + SLOTS - last - 1) % SLOTS;
                        let nearer = |&other: &usize| distance(other) < distance(slot);
                        assert!(!(0..SLOTS).filter(nearer).any(is_free));
                    }
                    Next::Same | Next::Idle => {
                        assert!(!(0..SLOTS).any(is_free));
                        assert_eq!(next == Next::Same, old == Old::GoesOn);
                        assert_eq!(table, before);
                    }
                }
            }
        }
    }
}

/// The old thread has its claim until the last step, so it is not chosen, also if it can
/// run.
#[test]
fn the_next_thread_is_never_the_old_one() {
    let mut claims = Claims::<SLOTS>::new(KERNEL);
    let turn = |old| Turn {
        cpu: CpuIndex::BOOT,
        last: KERNEL,
        old,
    };
    assert_eq!(claims.choose(turn(Old::GoesOn), |_| false), Next::Same);
    assert_eq!(
        claims.choose(turn(Old::GoesOn), |at| at == KERNEL),
        Next::Same
    );
    assert_eq!(
        claims.choose(turn(Old::Leaves), |at| at == KERNEL),
        Next::Idle
    );
    assert_eq!(claims.choose(turn(Old::GoesOn), |_| true), Next::Thread(0));
}

/// An idle CPU can take the thread that it ran last, after all others.
#[test]
fn an_idle_cpu_goes_the_whole_round() {
    let mut claims = Claims::<SLOTS>::new(KERNEL);
    let turn = Turn {
        cpu: cpu(1),
        last: 2,
        old: Old::IsLeft,
    };
    for expected in [3, 0, 1, 2] {
        assert_eq!(claims.choose(turn, |_| true), Next::Thread(expected));
    }
    assert_eq!(claims.choose(turn, |_| true), Next::Idle);
}

#[test]
fn only_the_cpu_with_the_claim_drops_it() {
    let mut claims = claimed(0b10);
    assert_eq!(claims.release(1, cpu(1)), Err(NotClaimed));
    assert_eq!(claims.release(0, cpu(2)), Err(NotClaimed));
    assert_eq!(claims.release(SLOTS, cpu(2)), Err(NotClaimed));
    assert_eq!(claims.release(1, cpu(2)), Ok(()));
    assert_eq!(claims.release(1, cpu(2)), Err(NotClaimed));
    assert_eq!(claims.count(), 1);
}
