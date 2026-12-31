//! The protocols in every order of their steps, and the functions themselves.

pub(crate) mod access;
mod claims;
mod fences;
mod idle;
mod nudges;
mod switches;

use std::collections::HashSet;
use std::fmt::Debug;
use std::hash::Hash;

use crate::CpuIndex;

fn cpu(index: usize) -> CpuIndex {
    CpuIndex::new(index).expect("a CPU")
}

/// Whether some order of steps leads from `start` to a bad state. `steps` returns the
/// states that one step of any CPU leads to, and `is_bad` also gets their number.
fn reaches<S: Clone + Eq + Hash + Debug>(
    start: S,
    steps: impl Fn(&S) -> Vec<S>,
    is_bad: impl Fn(&S, usize) -> bool,
) -> bool {
    let (mut seen, mut open) = (HashSet::new(), vec![start]);
    while let Some(state) = open.pop() {
        if !seen.insert(state.clone()) {
            continue;
        }
        let next = steps(&state);
        if is_bad(&state, next.len()) {
            return true;
        }
        open.extend(next);
    }
    false
}

#[test]
fn an_index_is_below_the_limit() {
    assert_eq!(CpuIndex::all().count(), crate::MAX_CPUS);
    assert_eq!(CpuIndex::new(crate::MAX_CPUS), None);
    assert_eq!(CpuIndex::new(256), None);
    assert_eq!(CpuIndex::new(0), Some(CpuIndex::BOOT));
    let values = crate::PerCpu::new([0, 1, 2, 3, 4, 5, 6, 7]);
    assert!(CpuIndex::all().all(|cpu| *values.get(cpu) == cpu.get()));
}
