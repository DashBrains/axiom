//! `test-cpu-data` (interactive): the data of each CPU, the emergency stacks, and what
//! the kernel sets for its own memory accesses (ADR 0062).
//!
//! The harness boots the image once for each step and sends its number. Before the
//! kernel sets up the CPU, a hook clears write protection, turns machine checks off,
//! changes the memory types, and loads the task register with the place of another CPU.

use cpu_state::CpuIndex;

use crate::arch::testing::cpu_data;
use crate::tests::checks::Checks;
use crate::tests::read_step;

pub(super) fn run() {
    match read_step("cpu-data") {
        b'1' => registers(),
        b'2' => cpu_data::write_to_constant(),
        b'3' => cpu_data::nmi_without_stack(),
        b'4' => cpu_data::double_fault(),
        other => panic!("no step {other}"),
    }
}

fn registers() {
    let mut c = Checks::new("cpu-data");
    c.check("the kernel sets its own index, write protection, memory types, and machine checks")
        .equals(cpu_data::registers(), (0, true, true, true, false));

    let (stacks, size) = cpu_data::emergency_stacks();
    let all = || CpuIndex::all().flat_map(|cpu| *stacks.get(cpu));
    let is_apart = |one: u64| {
        let near = |&other: &u64| usize::try_from(one.abs_diff(other)).is_ok_and(|gap| gap < size);
        all().filter(near).count() == 1
    };
    c.check("each CPU has three emergency stacks of its own")
        .equals((all().count(), all().all(is_apart)), (24, true));
    c.finish();
}
