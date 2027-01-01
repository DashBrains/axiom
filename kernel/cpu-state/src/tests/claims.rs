//! The choice of the next thread, for every set of ready threads and claims.

use super::cpu;
use crate::{Claims, CpuIndex, Next, NotClaimed, Old, ThreadPlace, Turn};

const SLOTS: usize = 5;
const KERNEL: ThreadPlace = ThreadPlace::KERNEL;

fn place(slot: usize) -> ThreadPlace {
    if slot == SLOTS - 1 {
        KERNEL
    } else {
        ThreadPlace::new(u16::try_from(slot).expect("small slot"), 1)
    }
}

fn has(set: u32, slot: usize) -> bool {
    set & (1 << slot) != 0
}

fn ready_list(ready: u32, start: usize) -> Vec<ThreadPlace> {
    (start..SLOTS)
        .chain(0..start)
        .filter(|&slot| has(ready, slot))
        .map(place)
        .collect()
}

/// Claims of CPU 2 on the slots of `set`, and that of the boot CPU on its own thread.
fn claimed(set: u32) -> Claims {
    let mut claims = Claims::new(KERNEL);
    for (idx, slot) in (0..SLOTS - 1).filter(|&slot| has(set, slot)).enumerate() {
        let holder = cpu(1 + idx);
        let turn = Turn {
            cpu: holder,
            old: Old::IsLeft,
        };
        assert_eq!(
            claims.claim_next(turn, Some(place(slot))),
            Next::Thread(place(slot))
        );
    }
    claims
}

#[test]
fn a_claimed_thread_is_never_chosen() {
    for (claims_mask, ready) in
        (0..1 << (SLOTS - 1)).flat_map(|set| (0..1 << SLOTS).map(move |r| (set, r)))
    {
        for old in [Old::GoesOn, Old::Leaves, Old::IsLeft] {
            for index in [CpuIndex::BOOT, cpu(5)] {
                let mut table = claimed(claims_mask);
                if old == Old::IsLeft {
                    if index == CpuIndex::BOOT {
                        table.release(KERNEL, CpuIndex::BOOT).expect("its claim");
                    }
                } else if index != CpuIndex::BOOT {
                    // Put a claimed thread on `index` to leave from.
                    let own = ThreadPlace::new(9, 1);
                    let init = Turn {
                        cpu: index,
                        old: Old::IsLeft,
                    };
                    assert_eq!(table.claim_next(init, Some(own)), Next::Thread(own));
                }
                let before = table.clone();
                let candidates = ready_list(ready, 0);
                let turn = Turn { cpu: index, old };

                // Passing an already-claimed or boot-only candidate directly must be rejected.
                for &candidate in &candidates {
                    let eligible = before.holder_at_index(candidate.index()).is_none()
                        && (candidate != KERNEL || index == CpuIndex::BOOT);
                    let mut probe = before.clone();
                    let outcome = probe.claim_next(turn, Some(candidate));
                    if eligible {
                        assert_eq!(outcome, Next::Thread(candidate));
                        assert_eq!(probe.holder(candidate), Some(index));
                        assert_eq!(probe.count(), before.count() + 1);
                    } else {
                        assert_eq!(
                            outcome,
                            if old == Old::GoesOn {
                                Next::Same
                            } else {
                                Next::Idle
                            }
                        );
                        assert_eq!(probe.count(), before.count());
                    }
                }

                // Selecting the first eligible candidate matches the scheduler's dispatch path.
                let expected = candidates.iter().copied().find(|&p| {
                    before.holder_at_index(p.index()).is_none()
                        && (p != KERNEL || index == CpuIndex::BOOT)
                });
                let next = table.claim_next(turn, expected);
                match next {
                    Next::Thread(chosen) => {
                        assert_eq!(Some(chosen), expected);
                        assert_eq!(table.holder(chosen), Some(index));
                        assert_eq!(table.count(), before.count() + 1);
                    }
                    Next::Same | Next::Idle => {
                        assert_eq!(expected, None);
                        assert_eq!(next == Next::Same, old == Old::GoesOn);
                        assert_eq!(table.count(), before.count());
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
    let mut claims = Claims::new(KERNEL);
    let turn = |old| Turn {
        cpu: CpuIndex::BOOT,
        old,
    };
    assert_eq!(claims.claim_next(turn(Old::GoesOn), None), Next::Same);
    assert_eq!(
        claims.claim_next(turn(Old::GoesOn), Some(KERNEL)),
        Next::Same
    );
    assert_eq!(
        claims.claim_next(turn(Old::Leaves), Some(KERNEL)),
        Next::Idle
    );
    assert_eq!(claims.release(KERNEL, CpuIndex::BOOT), Ok(()));
    assert_eq!(
        claims.claim_next(turn(Old::IsLeft), Some(place(0))),
        Next::Thread(place(0))
    );
}

/// Only the CPU with the matching `(index, generation)` claim can drop it.
#[test]
fn only_the_cpu_with_the_claim_drops_it() {
    let mut claims = claimed(0b10);
    let p1 = place(1);
    assert_eq!(claims.release(p1, cpu(2)), Err(NotClaimed));
    assert_eq!(claims.release(place(0), cpu(1)), Err(NotClaimed));
    assert_eq!(claims.release(ThreadPlace::NONE, cpu(1)), Err(NotClaimed));
    assert_eq!(claims.release(p1, cpu(1)), Ok(()));
    assert_eq!(claims.release(p1, cpu(1)), Err(NotClaimed));
    assert_eq!(claims.count(), 1);
}

/// A reused slot bumps its 48-bit generation: an old claim never matches the new occupant
/// and never releases or reports the new CPU holding it.
#[test]
fn claim_generation_survives_migration_and_reuse() {
    let mut claims = Claims::new(KERNEL);
    let gen1 = ThreadPlace::new(3, 1);
    let gen2 = gen1.next_generation();
    assert_eq!(gen2.index(), gen1.index());
    assert_eq!(gen2.generation(), 2);

    // Run gen1 on CPU 1, migrate to CPU 2 while keeping generation 1.
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(1),
                old: Old::IsLeft
            },
            Some(gen1)
        ),
        Next::Thread(gen1)
    );
    assert_eq!(claims.holder(gen1), Some(cpu(1)));
    assert_eq!(claims.holder(gen2), None);
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(1),
                old: Old::Leaves
            },
            None
        ),
        Next::Idle
    );
    // Still claimed by CPU 1 in `leaving` until release.
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(2),
                old: Old::IsLeft
            },
            Some(gen1)
        ),
        Next::Idle
    );
    assert_eq!(claims.release(gen1, cpu(1)), Ok(()));
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(2),
                old: Old::IsLeft
            },
            Some(gen1)
        ),
        Next::Thread(gen1)
    );
    assert_eq!(claims.holder(gen1), Some(cpu(2)));
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(2),
                old: Old::Leaves
            },
            None
        ),
        Next::Idle
    );
    assert_eq!(claims.release(gen1, cpu(2)), Ok(()));

    // Reuse slot 3 at generation 2 on CPU 3.
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(3),
                old: Old::IsLeft
            },
            Some(gen2)
        ),
        Next::Thread(gen2)
    );
    // Stale generation-1 claim cannot see or release CPU 3's generation-2 claim.
    assert_eq!(claims.holder(gen1), None);
    assert_eq!(claims.holder(gen2), Some(cpu(3)));
    assert_eq!(claims.release(gen1, cpu(3)), Err(NotClaimed));
    assert_eq!(claims.holder(gen2), Some(cpu(3)));
    // Another CPU cannot claim gen1 while gen2 occupies index 3.
    assert_eq!(
        claims.claim_next(
            Turn {
                cpu: cpu(1),
                old: Old::IsLeft
            },
            Some(gen1)
        ),
        Next::Idle
    );
    assert_eq!(claims.release(gen2, cpu(3)), Ok(()));
}
