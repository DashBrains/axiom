//! `test-thread-program`: an ordinary program (`tests/kernel/threadtest`) runs
//! closures as threads, with the runtime of all programs (ADR 0059). The
//! `threads` cases make the calls one by one through a proxy.
//!
//! - **Values:** what a closure takes and returns.
//! - **Failed starts:** no handle slot, addresses, ranges, or threads left. Each
//!   leaves nothing.
//! - **Without a join:** the thread stays live and a later operation reclaims it.
//! - **The end:** a panic, an exit, and a stack overflow in one thread end the
//!   whole program. A frame larger than the guard page does not jump over it.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use alloc::format;
use alloc::string::String;

use crate::process::UserReturn;
use crate::process::usermode::{TakenStacks, kernel_stacks_in_use};
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::job_program::{JobProgram, PANICKED, counts_without_spare};

const PROGRAM: &str = "threadtest";
/// The threads that the job `threads` starts beside the first one.
const SIBLINGS: usize = 15;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("thread-program");

    jobs(&mut c);
    without_join(&mut c);
    last_jobs(&mut c);

    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

fn jobs(c: &mut Checks) {
    let done = || Ok(String::from("ok"));
    let mut program = JobProgram::start(PROGRAM, b"");
    program.refuse_handle_growth();
    let own_pages = counts().user_pages;
    let jobs = [
        ("a program without variables has a thread pointer", "block"),
        ("closures take values and return them", "values"),
        ("200 threads in turn", "in turn"),
        ("threads that start and join threads at once", "beside"),
        ("the stack has its size and a guard page", "stack"),
        ("no start without handle slots", "handles"),
        ("no start without addresses", "addresses"),
        ("no start without a free range", "ranges"),
    ];
    for (name, job) in jobs {
        c.check(name).equals(program.ask(job), done());
    }

    // The page tables of these addresses now exist and stay.
    let held = counts_without_spare(own_pages);
    for (_, job) in jobs {
        assert_eq!(program.ask(job), done(), "{job} once more");
    }
    c.check("and the same jobs leave the same counts")
        .equals(&counts_without_spare(own_pages), &held);
    c.check("the program ends well")
        .equals(program.end(), UserReturn::Exited(0));
}

/// The program checks what stays. Here, its end takes that back.
fn without_join(c: &mut Checks) {
    let done = || Ok(String::from("ok"));
    let mut program = JobProgram::start(PROGRAM, b"");
    let stacks = kernel_stacks_in_use();
    program.refuse_handle_growth();
    for (name, job) in [
        (
            "a dropped handle leaves the thread running until it finishes",
            "dropped",
        ),
        ("a thread that leaves early has no value", "left"),
        ("no thread joins itself", "itself"),
    ] {
        c.check(name).equals(program.ask(job), done());
    }

    // Detached threads give their stacks back a moment after they stop.
    while kernel_stacks_in_use() > stacks {
        scheduler::kernel_yield();
    }
    let taken = TakenStacks::all_but(SIBLINGS);
    c.check("no start beyond the thread limit with live detached threads")
        .equals(program.ask("threads"), done());
    drop(taken);

    c.check("a thread can run on")
        .equals(program.ask("running"), done());
    c.check("and ends with the program")
        .equals(program.end(), UserReturn::Exited(0));
}

fn last_jobs(c: &mut Checks) {
    for (name, job) in [
        ("a stack overflow faults in the guard page", "overflow"),
        ("so does a frame that reaches past that page", "leap"),
    ] {
        let mut program = JobProgram::start(PROGRAM, b"");
        let guard = program.ask(job).expect("an address");
        let end = program.end();
        let UserReturn::Fault(fault) = end else {
            panic!("{end:?} instead of a fault");
        };
        let page = fault
            .address
            .map(|address| format!("{:#x}", address & !(abi::user::PAGE_SIZE - 1)));
        c.check(name).equals(page, Some(guard));
    }

    for (name, job, status) in [
        ("a panic in a thread ends the program", "panic", PANICKED),
        ("so does an exit", "exit", 9),
    ] {
        let mut program = JobProgram::start(PROGRAM, b"");
        program.ask(job).expect("a reply");
        c.check(name)
            .equals(program.end(), UserReturn::Exited(status));
    }
}
