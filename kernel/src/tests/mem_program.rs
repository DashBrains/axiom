//! `test-mem-program`: an ordinary program (`tests/kernel/memtest`) uses the
//! memory calls and the heap of its runtime (ADR 0045). The other `mem-*`
//! cases make the calls one by one through a proxy.
//!
//! - **Jobs:** the program does one job for each message and replies whether
//!   it worked. Between two jobs it waits, so the case can count what it
//!   holds.
//! - **Heap:** cycles of more than 1,024 pages leave the same frames, promises,
//!   objects, and page tables. An exhausted heap refuses, and works again
//!   afterward.
//! - **Faults:** an access that a protect has just taken away ends the
//!   program, also when the CPU has used the page before.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use alloc::format;
use alloc::string::String;

use crate::process::UserReturn;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::hooks::Fillers;
use crate::tests::job_program::{JobProgram, PANICKED, counts_without_spare};

/// Objects left free for `memtest` to map before hitting `OutOfMemory`.
/// Must fit both `memtest`'s preallocated vector (256) and one arena slab (256).
const OBJECTS_LEFT: usize = 128;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("mem-program");

    jobs(&mut c);
    last_jobs(&mut c);

    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

fn jobs(c: &mut Checks) {
    let done = || Ok(String::from("ok"));
    let mut memtest = JobProgram::start("memtest", b"");
    memtest.refuse_handle_growth();
    c.check("a failed first allocation keeps no handle")
        .equals(memtest.ask("slots"), done());
    memtest.end();

    // Where its segments lie depends on the timer, so this program ends too.
    let mut memtest = JobProgram::start("memtest", b"");
    c.check("four threads use the heap and their own thread pointers at once")
        .equals(memtest.ask("threads"), done());
    c.check("and the program ends with them")
        .equals(memtest.end(), UserReturn::Exited(0));

    let mut memtest = JobProgram::start("memtest", b"");
    let own_pages = counts().user_pages;
    for (name, job) in [
        ("map and map_in_reserved work from a program", "map"),
        ("so does protect, and the bytes stay", "protect"),
        ("code that the program wrote runs", "code"),
        ("Box, Vec, and String work and are aligned", "heap"),
        ("the heap grows and shrinks in cycles", "cycles"),
    ] {
        c.check(name).equals(memtest.ask(job), done());
    }

    // The page tables of these addresses now exist and stay.
    let held = counts_without_spare(own_pages);
    for job in ["cycles", "map", "protect", "code", "heap", "cycles"] {
        assert_eq!(memtest.ask(job), done(), "{job} once more");
    }
    c.check("and the same jobs leave the same counts")
        .equals(&counts_without_spare(own_pages), &held);

    c.check("a heap without memory refuses, and works again")
        .equals(memtest.ask("exhaust"), done());
    let held = counts_without_spare(own_pages);
    assert_eq!(memtest.ask("exhaust"), done(), "once more");
    c.check("and keeps none of it")
        .equals(&counts_without_spare(own_pages), &held);

    // One program has fewer ranges than the kernel has objects, so others take
    // most of the objects first.
    let others = Fillers::leaving(OBJECTS_LEFT);
    c.check("so does a heap without a free object")
        .equals(memtest.ask("objects"), done());
    drop(others);
    c.check("and it keeps none either").equals(
        counts_without_spare(own_pages).live_objects,
        held.live_objects,
    );

    c.check("the program ends well")
        .equals(memtest.end(), UserReturn::Exited(0));
}

fn last_jobs(c: &mut Checks) {
    for (name, job) in [
        ("a write to a page that is now read-only", "write"),
        ("a write to a large range", "write large"),
        ("a write to code that has run", "write code"),
        ("a read of a page without permissions", "read"),
        ("a jump to code that is now data", "run"),
    ] {
        let mut memtest = JobProgram::start("memtest", b"");
        let address = memtest.ask(job).expect("an address");
        let end = memtest.end();
        let UserReturn::Fault(fault) = end else {
            panic!("{job}: {end:?} instead of a fault");
        };
        let found = fault.address.map(|address| format!("{address:#x}"));
        c.check(name).equals(found, Some(address));
    }

    for (name, job) in [
        ("an allocation that cannot fail ends the program", "panic"),
        ("a panic in the message of a panic does too", "panic twice"),
    ] {
        let mut memtest = JobProgram::start("memtest", b"");
        memtest.ask(job).expect("a reply");
        c.check(name)
            .equals(memtest.end(), UserReturn::Exited(PANICKED));
    }
}
