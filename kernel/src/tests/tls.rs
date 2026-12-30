//! `test-tls`: thread-local variables of ordinary programs, in their first thread
//! and in later ones (ADR 0059).
//!
//! Three programs of `tests/kernel/threadtest` look at Rust variables of their
//! own. `tls-mixed` has initial values that are not 0, and zeros with a larger
//! alignment, `tls-zeros` has only zeros, with an alignment of 64, and `tls-pages`
//! has data with an alignment of a page.
//!
//! `tls-mixed` also computes. Four threads divide with rounding modes of their own,
//! beside Rust code that rounds to nearest. Two programs keep different sums in the
//! vector registers, and data below their stack pointers, while the timer switches
//! between them.

use alloc::format;
use alloc::string::String;

use crate::process::UserReturn;
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::job_program::{JobProgram, counts_without_spare};

/// How often each of two programs is switched in while both compute.
const SWITCHES: u64 = 50;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("tls");

    for name in ["tls-mixed", "tls-zeros", "tls-pages"] {
        variables(&mut c, name);
    }

    let mut program = JobProgram::start("tls-mixed", b"floats");
    c.check("four threads round in four ways, and keep that across switches")
        .equals(program.ask("rounding"), Ok(String::from("ok")));
    c.check("and the program ends well")
        .equals(program.end(), UserReturn::Exited(0));
    two_programs(&mut c);

    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

fn variables(c: &mut Checks, name: &str) {
    let done = || Ok(String::from("ok"));
    let mut program = JobProgram::start(name, b"");
    let own_pages = counts().user_pages;

    c.check(&format!("{name}: the first thread has the initial values"))
        .equals(program.ask("first"), done());
    c.check(&format!("{name}: so do four later ones, each its own"))
        .equals(program.ask("later"), done());

    // The page tables of these addresses now exist and stay.
    let held = counts_without_spare(own_pages);
    assert_eq!(program.ask("later"), done(), "once more");
    c.check(&format!("{name}: joined threads leave nothing"))
        .equals(&counts_without_spare(own_pages), &held);
    c.check(&format!("{name}: the program ends well"))
        .equals(program.end(), UserReturn::Exited(0));
}

/// Two programs with the same code add up different numbers. Each goes on until the
/// kernel has switched it in for [`SWITCHES`] times and tells both to stop.
fn two_programs(c: &mut Checks) {
    let mut programs = ["first sums", "other sums"].map(|job| {
        let mut program = JobProgram::start("tls-mixed", b"floats");
        program.give(job);
        program
    });
    let before = programs.each_ref().map(JobProgram::switch_ins);
    while programs
        .iter()
        .zip(before)
        .any(|(program, before)| program.switch_ins() < before + SWITCHES)
    {
        scheduler::kernel_yield();
    }

    for program in &mut programs {
        program.give("stop");
    }
    let done = || Ok(String::from("ok"));
    c.check("two programs keep different sums across switches")
        .equals(programs.each_mut().map(JobProgram::reply), [done(), done()]);
    c.check("and both end well").equals(
        programs.map(JobProgram::end),
        [UserReturn::Exited(0), UserReturn::Exited(0)],
    );
}
