//! `test-fpu-preempt`: the vector state of programs across switches (I7).
//!
//! The programs load a pattern into every register, compare it without a
//! pause, and end when the kernel asks for it. The kernel counts the switches.
//!
//! - Two programs keep different values, and one alone keeps its own, so each
//!   switch between a program and the kernel thread is covered as well.
//! - A program that blocks in a call, or yields, finds its registers as they
//!   were when it entered the kernel.
//! - A pending x87 error stays with its program, and no other one sees it.
//! - A new program starts in the initial state, in a slot and after a program
//!   that left other values.
//! - Segment selectors and bases do not pass from one program to the next.
//! - AVX, `xgetbv`, and `rdfsbase` stay off.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::{syscall, user};
use alloc::vec::Vec;

use crate::arch::paging::UserAddress;
use crate::arch::testing::programs::Program;
use crate::arch::testing::vector::{self, Registers};
use crate::arch::{FaultClass, testing};
use crate::memory::{self, Pages};
use crate::process::UserReturn;
use crate::process::usermode::{self, UserContext};
use crate::scheduler::{self, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::counts;

/// How often each program is switched in while it compares its registers.
const SWITCHES: u64 = 50;

/// The page that a program shares with the test.
const PAGE: u64 = user::WINDOW_START + 0x60_0000;
/// Not 0 once the program has to end.
const END: u64 = PAGE;
/// How often the program went through its loop.
const ROUNDS: u64 = PAGE + 8;
/// How often a program that loads selectors found all of them cleared.
const CLEARED: u64 = PAGE + 16;
/// The number of a call to make, and its first argument.
const CALL: u64 = 16;
const WANTED: u64 = 512;
const COMPARED: u64 = 1024;
/// The registers that a program takes in turn with those at [`WANTED`].
const OTHER_WANTED: u64 = 2048;

pub(super) fn run() {
    let mut checks = Checks::new("fpu-preempt");
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    let baseline = counts();

    vector::check_settings();
    checks.pass("the control registers have the settings of the kernel");

    two_programs();
    checks.pass("two programs keep different values in all registers");

    one_program();
    checks.pass("one program beside the kernel thread keeps its values");

    registers_across_calls();
    checks.pass("a program that blocks in a call or yields keeps its values");

    used_slot();
    checks.pass("a program in a used slot starts in the initial state");

    pending_error();
    checks.pass("a pending x87 error reaches only the program that caused it");

    selectors();
    checks.pass("selectors are 0 after a switch and in a new program");

    segment_bases();
    checks.pass("the bases of fs and gs are 0 in a new program");

    refused_instructions();
    checks.pass("AVX, xgetbv, and rdfsbase are invalid instructions");

    vector::check_settings();
    checks
        .check("counts at baseline")
        .equals(counts(), baseline);
    checks.finish();
}

/// A program with a page of its own for the registers it compares.
struct Running {
    context: UserContext,
    root: u64,
    /// Kept, because the program leaves its slot when it ends.
    slot: usize,
}

impl Running {
    fn start(program: Program, registers: &Registers) -> Self {
        let mut page = Pages::new(1).expect("a page");
        page.write(WANTED, &registers.wanted).expect("in the page");
        page.write(COMPARED, &registers.compared)
            .expect("in the page");
        Self::start_with(program, 0, page)
    }

    /// A program that makes this call between a load of its registers and the
    /// comparison, with both patterns in turn.
    fn start_calling(number: u64, argument: u64) -> Self {
        let [first, second] = Registers::of_two_programs();
        let mut page = Pages::new(1).expect("a page");
        page.write(CALL, &number.to_le_bytes())
            .expect("in the page");
        page.write(CALL + 8, &argument.to_le_bytes())
            .expect("in the page");
        page.write(WANTED, &first.wanted).expect("in the page");
        page.write(COMPARED, &first.compared).expect("in the page");
        page.write(OTHER_WANTED, &second.wanted)
            .expect("in the page");
        Self::start_with(Program::Calls, 0, page)
    }

    fn start_with(program: Program, argument: u64, page: Pages) -> Self {
        let mut context = UserContext::new().expect("context");
        context.map(PAGE, page).expect("map the page");
        context
            .start(program, [PAGE, argument, 0, 0])
            .expect("start");

        let root = context.root().expect("root");
        let slot = context.slot().expect("slot");
        Self {
            context,
            root,
            slot,
        }
    }

    fn slot(&self) -> usize {
        self.slot
    }

    /// The page goes with the program, so one that has ended is a failure.
    fn rounds(&self) -> u64 {
        assert!(self.is_live(), "ended early: {:?}", self.context.wait());
        self.word(ROUNDS)
    }

    fn word(&self, virt: u64) -> u64 {
        let mut word = [0; 8];
        let from = UserAddress {
            root: self.root,
            virt,
        };
        memory::read_user(from, &mut word).expect("the page is mapped");
        u64::from_le_bytes(word)
    }

    /// Whether its thread has stopped. Without a turn of the reaper it keeps its
    /// slot and its memory from then on.
    fn has_stopped(&self) -> bool {
        matches!(scheduler::state(self.slot), ThreadState::Stopped(_))
    }

    fn is_live(&self) -> bool {
        self.context.try_wait().expect("try_wait").is_none()
    }

    /// Asks the program to end, and returns how it did.
    fn end(&self) -> UserReturn {
        let to = UserAddress {
            root: self.root,
            virt: END,
        };
        memory::write_user(to, &1_u64.to_le_bytes()).expect("the page is mapped");
        self.context.wait().expect("wait")
    }
}

/// Lets every program go through its loop once, and then switches each in for
/// [`SWITCHES`] times. A program that ends before is a failure.
fn switch_between(programs: &[&Running]) {
    let run_while = |waits: &dyn Fn(&Running) -> bool| {
        while programs.iter().any(|program| waits(program)) {
            for program in programs {
                if !program.is_live() {
                    panic!("ended early: {:?}", program.context.wait());
                }
            }
            scheduler::kernel_yield();
        }
    };

    run_while(&|program| program.rounds() == 0);
    let progress = |program: &&Running| (scheduler::switch_ins(program.slot()), program.rounds());
    let before: Vec<_> = programs.iter().map(progress).collect();
    for (program, (switches, rounds)) in programs.iter().zip(before) {
        run_while(&|_| scheduler::switch_ins(program.slot()) < switches + SWITCHES);
        assert!(program.rounds() > rounds, "the program stands still");
    }
}

fn two_programs() {
    let [first, second] =
        Registers::of_two_programs().map(|registers| Running::start(Program::Keep, &registers));

    switch_between(&[&first, &second]);
    assert_eq!(first.end(), UserReturn::Exited(0));
    assert_eq!(second.end(), UserReturn::Exited(0));
}

fn one_program() {
    let [_, registers] = Registers::of_two_programs();
    let program = Running::start(Program::Keep, &registers);

    switch_between(&[&program]);
    // The kernel thread runs, so the registers of the program are saved.
    registers.check_saved(scheduler::save_area(program.slot()).expect("a user thread"));
    assert_eq!(program.end(), UserReturn::Exited(0));
}

/// The caller enters the kernel with one pattern, another program runs with its
/// own, and the caller compares after its call has returned.
fn registers_across_calls() {
    for (number, argument) in [(syscall::SLEEP, 1), (syscall::YIELD, 0)] {
        let caller = Running::start_calling(number, argument);
        let [registers, _] = Registers::of_two_programs();
        let other = Running::start(Program::Keep, &registers);
        switch_between(&[&caller, &other]);

        // The other program is always ready, so it is switched in each time
        // that the caller leaves, before the caller comes back.
        let before = (caller.rounds(), scheduler::switch_ins(other.slot()));
        while caller.rounds() < before.0 + SWITCHES {
            scheduler::kernel_yield();
        }
        let calls = caller.rounds() - before.0;
        let switches = scheduler::switch_ins(other.slot()) - before.1;
        assert!(switches >= calls, "{switches} switches in {calls} calls");

        assert_eq!(caller.end(), UserReturn::Exited(0));
        assert_eq!(other.end(), UserReturn::Exited(0));
    }
}

/// Both the slot and the registers have the values of the last program.
fn used_slot() {
    let [registers, _] = Registers::of_two_programs();
    let last = Running::start(Program::Keep, &registers);
    switch_between(&[&last]);
    let slot = last.slot();
    drop(last);

    let new = Running::start(Program::Initial, &Registers::initial());
    assert_eq!(new.slot(), slot, "the new program takes the same slot");
    assert_eq!(new.context.wait(), Ok(UserReturn::Exited(0)));
}

fn pending_error() {
    let faulty = Running::start(Program::Pending, &Registers::reporting_division());
    let [registers, _] = Registers::of_two_programs();
    let other = Running::start(Program::Keep, &registers);

    switch_between(&[&faulty, &other]);
    let result = faulty.end();
    assert!(vector::is_x87_error(result), "{result:?}");
    // The other program goes on beside one that ended with an error.
    switch_between(&[&other]);
    assert_eq!(other.end(), UserReturn::Exited(0));
}

fn run_program(program: Program) -> UserReturn {
    UserContext::new()
        .expect("context")
        .run(program, [0; 4])
        .expect("run")
}

fn selectors() {
    selectors_beside_the_kernel_thread();
    selectors_beside_a_program();

    // The registers of the CPU stay as they are here until the switch.
    vector::load_user_selectors();
    assert_eq!(run_program(Program::ReadSelectors), exited(0));
}

fn start_with_selectors() -> Running {
    let page = Pages::new(1).expect("a page");
    Running::start_with(Program::Selectors, SWITCHES, page)
}

/// Lets the programs run until all have stopped. The reaper gets no turn, so what
/// they wrote is still there. Returns how often the kernel thread has yielded.
fn run_until_stopped(programs: &[Running]) -> u64 {
    let mut yields = 0;
    while !programs.iter().all(Running::has_stopped) {
        scheduler::yield_now();
        yields += 1;
    }
    yields
}

/// Checks that the programs, which have stopped, have ended well, and that in every
/// round each loaded its selectors and found them cleared after the switch.
fn check_cleared(programs: &[Running]) {
    // The first wait gives the reaper a turn, which takes the memory of them all.
    let words: Vec<_> = programs
        .iter()
        .map(|program| [ROUNDS, CLEARED].map(|virt| program.word(virt)))
        .collect();

    for (program, words) in programs.iter().zip(words) {
        assert_eq!(program.context.wait(), Ok(exited(0)));
        assert_eq!(
            words, [SWITCHES; 2],
            "saw its selectors loaded, and saw them cleared"
        );
    }
}

fn selectors_beside_the_kernel_thread() {
    let programs = [start_with_selectors()];
    run_until_stopped(&programs);
    check_cleared(&programs);
}

/// Each program leaves its selectors loaded, and the other one comes next.
fn selectors_beside_a_program() {
    let programs = [start_with_selectors(), start_with_selectors()];
    let from_kernel = run_until_stopped(&programs);
    // The kernel thread starts at most one switch to a program each time it
    // yields. All others are from one program directly to the other.
    let to_programs: u64 = programs
        .iter()
        .map(|program| scheduler::switch_ins(program.slot()))
        .sum();
    assert!(
        to_programs >= from_kernel + SWITCHES / 2,
        "{to_programs} switches to programs, {from_kernel} from the kernel thread"
    );
    check_cleared(&programs);
}

const fn exited(code: u64) -> UserReturn {
    UserReturn::Exited(code)
}

/// The kernel thread keeps what the program had, so it can read the bases
/// after the program has ended.
fn segment_bases() {
    vector::set_segment_bases(PAGE);
    assert_eq!(vector::segment_bases(), [PAGE; 2]);

    assert_eq!(run_program(Program::ReadSelectors), exited(0));
    assert_eq!(vector::segment_bases(), [0; 2]);
}

fn refused_instructions() {
    for program in testing::REFUSED_VECTOR_PROGRAMS {
        match run_program(program) {
            UserReturn::Fault(fault) => {
                assert_eq!(fault.class, FaultClass::InvalidInstruction, "{program:?}");
            }
            UserReturn::Exited(code) => panic!("{program:?} ran and exited with {code}"),
            UserReturn::Ended | UserReturn::FaultPortClosed => {
                panic!("{program:?} ended without a fault")
            }
        }
    }
}
