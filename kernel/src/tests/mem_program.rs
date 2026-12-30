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

use abi::{AxiomError, Handle, Rights, syscall};
use alloc::format;
use alloc::string::String;

use crate::process::usermode::UserContext;
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::tests::checks::Checks;
use crate::tests::proxy::Proxy;
use crate::tests::{Counts, counts};
use crate::{ipc, objects};

const RW: Rights = Rights::READ.union(Rights::WRITE);
/// Bytes of a reply.
const REPLY: usize = 256;
/// Exit status of a program that panicked.
const PANICKED: u64 = 101;

/// Pages of the largest empty segment that the heap may keep.
const SPARE_PAGES: u64 = 16;

/// A running `memtest`, and the proxy that talks to it.
struct Memtest {
    program: UserContext,
    proxy: Proxy,
    channel: Handle,
}

impl Memtest {
    fn start() -> Self {
        let boot = objects::boot_handles().expect("boot handles");
        let image = loader::boot_program("memtest").expect("memtest in the boot archive");
        let (ours, theirs) = ipc::kernel_pair().expect("channel");
        let (proxy, handles) = Proxy::new(&[(ours, RW)]);
        let grants = [(boot.console, Rights::WRITE), (theirs, RW)];
        let program = process::spawn_with_args(ProgramImage::Elf(image), &grants, b"")
            .and_then(process::start_owned)
            .expect("start memtest");
        for handle in [ours, theirs] {
            objects::close_kernel_handle(handle).expect("close");
        }

        Self {
            program: UserContext::from_process(program),
            proxy,
            channel: *handles.first().expect("one handle"),
        }
    }

    /// Gives the program a job and returns its reply.
    fn ask(&mut self, job: &str) -> Result<String, AxiomError> {
        self.proxy
            .send(self.channel, job.as_bytes(), &[])
            .expect("send");

        let args = Proxy::receive_args(self.channel, REPLY, 0);
        let received = self.proxy.call(syscall::RECEIVE, args)?;
        let (bytes, _) = self.proxy.received(received);
        Ok(String::from_utf8(bytes).expect("a reply in UTF-8"))
    }

    /// Closes the channel and returns how the program ended: with 0 if
    /// nothing else ended it before.
    fn end(self) -> UserReturn {
        let Self {
            program,
            proxy,
            channel: _,
        } = self;
        drop(proxy);
        program.wait().expect("wait")
    }
}

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("mem-program");

    jobs(&mut c);
    last_jobs(&mut c);

    c.check("every count is back at its baseline")
        .equals(&counts(), &baseline);
    c.finish();
}

/// The counts without the frames of the one empty segment that the heap may
/// keep. Its size depends on how much memory was free when the heap got it.
/// `own_pages` are the user pages before the heap had any.
fn counts_without_spare(own_pages: u64) -> Counts {
    let counts = counts();
    let spare = counts.user_pages - own_pages;
    assert!(spare <= SPARE_PAGES, "the heap kept {spare} pages");
    Counts {
        frames_in_use: counts.frames_in_use - spare,
        object_frames: counts.object_frames - spare,
        user_pages: own_pages,
        ..counts
    }
}

fn jobs(c: &mut Checks) {
    let done = || Ok(String::from("ok"));
    let mut memtest = Memtest::start();
    c.check("a failed first allocation keeps no handle")
        .equals(memtest.ask("slots"), done());
    memtest.end();

    // Where its segments lie depends on the timer, so this program ends too.
    let mut memtest = Memtest::start();
    c.check("four threads use the heap and their own thread pointers at once")
        .equals(memtest.ask("threads"), done());
    c.check("and the program ends with them")
        .equals(memtest.end(), UserReturn::Exited(0));

    let mut memtest = Memtest::start();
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
    c.check("so does a heap without a free object")
        .equals(memtest.ask("objects"), done());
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
        let mut memtest = Memtest::start();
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
        let mut memtest = Memtest::start();
        memtest.ask(job).expect("a reply");
        c.check(name)
            .equals(memtest.end(), UserReturn::Exited(PANICKED));
    }
}
