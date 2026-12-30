//! `test-tls`: thread-local variables of ordinary programs, in their first thread
//! and in later ones (ADR 0059).
//!
//! Three programs of `tests/kernel/threadtest` look at Rust variables of their
//! own. `tls-mixed` has initial values that are not 0, and zeros with a larger
//! alignment, `tls-zeros` has only zeros, with an alignment of 64, and `tls-pages`
//! has data with an alignment of a page. In `tls-mixed`, four threads also divide
//! with rounding modes of their own.

use alloc::format;
use alloc::string::String;

use crate::process::UserReturn;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::job_program::{JobProgram, counts_without_spare};

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("tls");

    for name in ["tls-mixed", "tls-zeros", "tls-pages"] {
        variables(&mut c, name);
    }

    let mut program = JobProgram::start("tls-mixed", b"rounding");
    c.check("four threads round in four ways, and keep that across switches")
        .equals(program.ask("rounding"), Ok(String::from("ok")));
    c.check("and the program ends well")
        .equals(program.end(), UserReturn::Exited(0));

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
