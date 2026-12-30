//! `test-fpu-preempt`: the vector state of programs across switches (I7).
//!
//! The programs load a pattern into every register, compare it without a
//! pause, and end when the kernel asks for it. The kernel counts the switches.
//!
//! - Two programs keep different values, and one alone keeps its own, so each
//!   switch between a program and the kernel thread is covered as well.
//! - A pending x87 error stays with its program, and no other one sees it.
//! - A new program starts in the initial state, in a slot and after a program
//!   that left other values.
//! - Segment selectors and bases do not pass from one program to the next.
//! - AVX, `xgetbv`, and `rdfsbase` stay off.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::user;
use alloc::vec::Vec;

use crate::arch::paging::UserAddress;
use crate::arch::testing::programs::Program;
use crate::arch::testing::vector::{self, Registers};
use crate::arch::{FaultClass, testing};
use crate::memory::{self, Pages};
use crate::process::UserReturn;
use crate::process::usermode::{self, UserContext};
use crate::scheduler;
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
const WANTED: u64 = 512;
const COMPARED: u64 = 1024;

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
}

impl Running {
    fn start(program: Program, registers: &Registers) -> Self {
        let mut context = UserContext::new().expect("context");
        let mut page = Pages::new(1).expect("a page");
        page.write(WANTED, &registers.wanted).expect("in the page");
        page.write(COMPARED, &registers.compared)
            .expect("in the page");
        context.map(PAGE, page).expect("map the page");
        context.start(program, [PAGE, 0, 0, 0]).expect("start");

        let root = context.root().expect("root");
        Self { context, root }
    }

    fn slot(&self) -> usize {
        self.context.slot().expect("slot")
    }

    fn rounds(&self) -> u64 {
        let mut rounds = [0; 8];
        let from = UserAddress {
            root: self.root,
            virt: ROUNDS,
        };
        memory::read_user(from, &mut rounds).expect("the page is mapped");
        u64::from_le_bytes(rounds)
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

fn run_program(program: Program, argument: u64) -> UserReturn {
    UserContext::new()
        .expect("context")
        .run(program, [argument, 0, 0, 0])
        .expect("run")
}

fn selectors() {
    // A timer tick between its load and its exit clears them, so a second try
    // may be needed to see that the program does load them.
    let leaves_selectors = (0..10).any(|_| run_program(Program::Selectors, 0) != exited(0));
    assert!(leaves_selectors, "the program loads no selector");
    assert_eq!(run_program(Program::ReadSelectors, 0), exited(0));

    for yields in [1, SWITCHES] {
        assert_eq!(run_program(Program::Selectors, yields), exited(0));
    }
}

const fn exited(code: u64) -> UserReturn {
    UserReturn::Exited(code)
}

/// The kernel thread keeps what the program had, so it can read the bases
/// after the program has ended.
fn segment_bases() {
    vector::set_segment_bases(PAGE);
    assert_eq!(vector::segment_bases(), [PAGE; 2]);

    assert_eq!(run_program(Program::ReadSelectors, 0), exited(0));
    assert_eq!(vector::segment_bases(), [0; 2]);
}

fn refused_instructions() {
    for program in testing::REFUSED_VECTOR_PROGRAMS {
        match run_program(program, 0) {
            UserReturn::Fault(fault) => {
                assert_eq!(fault.class, FaultClass::InvalidInstruction, "{program:?}");
            }
            UserReturn::Exited(code) => panic!("{program:?} ran and exited with {code}"),
        }
    }
}
