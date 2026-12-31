//! The two places that need a full fence, on two CPUs whose stores reach memory late,
//! as those of x86-64 do. No test on a machine can show that a fence is missing there.
//! This checks the rules and not the code.

use super::reaches;

#[derive(Clone, Copy)]
enum Step {
    Store(usize, u8),
    /// Reads a variable into a register.
    Load(usize, usize),
    Fence,
}
use Step::{Fence, Load, Store};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct State {
    at: [usize; 2],
    memory: [u8; 3],
    buffers: [Vec<(usize, u8)>; 2],
    registers: [u8; 5],
}

fn steps(programs: [&[Step]; 2], state: &State) -> Vec<State> {
    let mut all = Vec::new();
    for cpu in 0..2 {
        // The oldest store of the CPU reaches memory.
        if let Some(&(variable, value)) = state.buffers[cpu].first() {
            let mut next = state.clone();
            next.buffers[cpu].remove(0);
            next.memory[variable] = value;
            all.push(next);
        }

        let Some(&step) = programs[cpu].get(state.at[cpu]) else {
            continue;
        };
        let mut next = state.clone();
        next.at[cpu] += 1;
        match step {
            Store(variable, value) => next.buffers[cpu].push((variable, value)),
            Load(variable, register) => {
                let own = state.buffers[cpu]
                    .iter()
                    .rev()
                    .find(|(name, _)| *name == variable);
                next.registers[register] = own.map_or(state.memory[variable], |&(_, value)| value);
            }
            Fence if !state.buffers[cpu].is_empty() => continue,
            Fence => {}
        }
        all.push(next);
    }
    all
}

/// Whether some order of the steps ends with registers that `is_bad` names.
fn can_fail(programs: [&[Step]; 2], memory: [u8; 3], is_bad: fn(&[u8; 5]) -> bool) -> bool {
    let start = State {
        at: [0; 2],
        memory,
        buffers: [vec![], vec![]],
        registers: [0; 5],
    };
    let is_over = |state: &State| (0..2).all(|cpu| state.at[cpu] == programs[cpu].len());
    reaches(
        start,
        |state| steps(programs, state),
        |state, _| is_over(state) && is_bad(&state.registers),
    )
}

fn without(steps: &[Step], index: usize) -> Vec<Step> {
    let mut steps = steps.to_vec();
    steps.remove(index);
    steps
}

fn swapped(steps: &[Step], first: usize) -> Vec<Step> {
    let mut steps = steps.to_vec();
    steps.swap(first, first + 1);
    steps
}

const ENTRY: usize = 0;
const LOADING: usize = 1;
const HAS: usize = 2;

#[test]
fn an_asking_thread_sees_each_cpu_that_can_use_the_old_entry() {
    // The page walker can read the entry at any time after the load.
    let cpu = [
        Store(LOADING, 2),
        Fence,
        Load(ENTRY, 0),
        Store(HAS, 2),
        Load(ENTRY, 1),
        Store(LOADING, 0),
        Load(ENTRY, 2),
    ];
    let asking = [Store(ENTRY, 0), Fence, Load(LOADING, 3), Load(HAS, 4)];
    let missed = |r: &[u8; 5]| (r[0] | r[1] | r[2]) == 1 && r[3] != 2 && r[4] != 2;
    let fails = |cpu: &[Step], asking: &[Step]| can_fail([cpu, asking], [1, 0, 1], missed);

    assert!(!fails(&cpu, &asking));
    assert!(fails(&without(&cpu, 1), &asking), "no fence of the CPU");
    assert!(fails(&cpu, &without(&asking, 1)), "no fence of the asker");
    assert!(
        fails(&cpu, &swapped(&asking, 2)),
        "reads has before loading"
    );
    let clears_first = [
        Store(LOADING, 2),
        Fence,
        Load(ENTRY, 0),
        Store(LOADING, 0),
        Store(HAS, 2),
    ];
    assert!(fails(&clears_first, &asking), "clears loading before has");
}

#[test]
fn an_idle_cpu_and_a_handler_do_not_miss_each_other() {
    const REASON: usize = 0;
    const BIT: usize = 1;
    let idle = [Store(BIT, 1), Fence, Load(REASON, 0)];
    let handler = [Store(REASON, 1), Fence, Load(BIT, 1)];
    let lost = |r: &[u8; 5]| r[0] == 0 && r[1] == 0;
    let fails = |idle: &[Step], handler: &[Step]| can_fail([idle, handler], [0; 3], lost);

    assert!(!fails(&idle, &handler));
    assert!(fails(&without(&idle, 1), &handler), "no fence of the CPU");
    assert!(
        fails(&idle, &without(&handler, 1)),
        "no fence of the handler"
    );
    assert!(
        fails(&[Load(REASON, 0), Store(BIT, 1), Fence], &handler),
        "looks first"
    );
}
