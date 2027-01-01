//! Locks and detached threads exercised by an ordinary program.

use alloc::string::String;

use super::{ATOMIC_CALLS, Block, Ordering, ThreadState, clock, turn, turns_until};
use crate::process::UserReturn;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::job_program::{JobProgram, counts_without_spare};

pub(super) fn locks(c: &mut Checks) {
    let mut program = JobProgram::start("threadtest", b"");
    // These counters count calls only. The job channel orders the samples.
    let before = ATOMIC_CALLS.load(Ordering::Relaxed);
    c.check("the uncontended mutex protects access")
        .equals(program.ask_cpu_work("uncontended"), Ok(String::from("ok")));
    c.check("the uncontended mutex makes no atomic syscall")
        .equals(ATOMIC_CALLS.load(Ordering::Relaxed), before);

    gated(
        c,
        &mut program,
        "mutex",
        4,
        "four mutex contenders park",
        "four workers add under the mutex",
    );
    c.check("500 items pass through a condition variable")
        .equals(program.ask_cpu_work("condition"), Ok(String::from("ok")));
    if !crate::tests::four_cpu_wait_boot() {
        condition_deadline(c, &mut program);
    }
    gated(
        c,
        &mut program,
        "notify all",
        3,
        "three condition waiters park",
        "one notification reaches all three waiters",
    );
    gated(
        c,
        &mut program,
        "once",
        3,
        "three readers park during initialization",
        "all readers see the one initialized value",
    );
    c.check("the program with locks ends")
        .equals(program.end(), UserReturn::Exited(0));
}

#[expect(
    clippy::too_many_arguments,
    reason = "one test gate and its two check labels"
)]
pub(super) fn gated(
    c: &mut Checks,
    program: &mut JobProgram,
    job: &str,
    parks: usize,
    parked: &str,
    ended: &str,
) {
    // Earlier parks, such as a worker waiting for the heap lock during
    // spawn, do not count once those threads can run again.
    c.check(parked).equals(
        program.ask_cpu_work(job) == Ok(String::from("ready"))
            && turns_until(|| program.word_waiters() == parks),
        true,
    );
    c.check(ended)
        .equals(program.ask_cpu_work("g"), Ok(String::from("ok")));
}

fn condition_deadline(c: &mut Checks, program: &mut JobProgram) {
    clock::with_ticks_paused(|| {
        // The job asks to wait for three ticks. Deadline::after adds one.
        let deadline = clock::ticks() + 4;
        program.give("condition deadline");

        // Give the job a turn even if it was still parked on the job channel
        // when we sent the request. The clock stays fixed through preemption.
        let state = loop {
            turn();
            let state = program.first_thread_state();
            if state != ThreadState::Runnable {
                break state;
            }
        };
        c.check("a short condition deadline parks until its tick")
            .equals(state, ThreadState::Blocked(Block::Word { deadline }));
        clock::advance_to(deadline);
    });
    c.check("the wait times out and reacquires the mutex")
        .equals(
            program.reply_cpu_work("condition deadline"),
            Ok(String::from("ok")),
        );
}

pub(super) fn detached(c: &mut Checks) {
    let mut program = JobProgram::start("threadtest", b"");
    // Slot probes allocate one memory object per handle. Use one slab so that
    // the probe reaches the handle limit even when a retained mapping owns an object.
    program.refuse_handle_growth();
    let own_pages = counts().user_pages;
    let ok = || Ok(String::from("ok"));

    c.check("eight detached threads warm the stack and heap mappings")
        .equals(program.ask_cpu_work("detached warm"), ok());
    let baseline = counts_without_spare(own_pages);
    c.check("200 detached threads release their ranges and handles")
        .equals(program.ask_cpu_work("detached many"), ok());
    c.check("the live program returns to its warmed resource counts")
        .equals(counts_without_spare(own_pages), baseline);

    for (name, job) in [
        ("a detached thread can drop its own handle", "detach itself"),
        (
            "nested unused results are destroyed in place",
            "detach nested",
        ),
        (
            "spawn can hold a lock needed by a detached result",
            "detach destructor",
        ),
        (
            "a destructor that exits keeps its thread stack",
            "detach destructor exit",
        ),
        (
            "collection passes a running item in both orders",
            "detach mixed",
        ),
        ("dropping a handle needs no heap space", "detach no heap"),
        (
            "spawn collects stopped threads before allocating",
            "detach at limit",
        ),
        (
            "a detached thread that exits early keeps its stack",
            "detach early",
        ),
    ] {
        c.check(name).equals(program.ask_cpu_work(job), ok());
    }
    c.check("the program with detached threads ends")
        .equals(program.end(), UserReturn::Exited(0));
}
