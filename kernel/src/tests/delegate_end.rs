//! `test-delegate-end`: what an ended process gives back, and when (O7, ADR 0063).
//!
//! The kernel test gives the user threads turns without the reaper, lets the reaper
//! do one step at a time, or makes it skip the turns of one process.
//!
//! - **States:** nobody sees the end before everything is back, and then a handle
//!   keeps only the record.
//! - **Reasons:** the first one counts, for the process and for each thread.
//! - **Turns:** an ended process whose steps do not come holds up no other one.
//! - **Handles:** a process that keeps itself, or one that keeps it, goes away. One
//!   whose process handle was dropped does not go before what it dropped.
//! - **Console:** the input goes back with the teardown, also if nobody waits.
//! - **Old programs:** a program of a 1.0 release starts itself as its child.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{FOREVER, HandleTransfer, MESSAGE_HANDLES};
use abi::conditions::Conditions;
use abi::memory::{AddressSpaceInfo, MapRequest, Permissions, SPACE_RIGHTS};
use abi::process::{
    ExitFault, ExitInfo, ExitStatus, OUTLIVE_HANDLES, PROCESS_RIGHTS, ProcessRequest,
};
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use handle_table::Access;
use mapping_table::Usage;
use object_arena::ObjectId;

use crate::arch::paging::{PageChange, USER_LIMITS, UserAddress};
use crate::arch::testing::programs::{self, Program};
use crate::arch::user::{THREAD_SET_POINTER, ThreadStart};
use crate::console::shell::ShellTask;
use crate::ipc;
use crate::objects::{self, Object, ProcessState, address_space, reaper, with_objects};
use crate::process::usermode::{TakenStacks, UserContext, kernel_stacks_in_use};
use crate::process::{self, UserReturn};
use crate::scheduler::task::Executor;
use crate::scheduler::{Block, ThreadEnd, clock};
use crate::tests::checks::Checks;
use crate::tests::delegated::{self, REQUEST};
use crate::tests::hooks::{
    MappingPause, PATIENCE_TICKS, Space, arm, drop_kernel_handle, exit_beside, has_stopped,
    hold_changes, hold_mapping_at, hold_read, is_waiting, mapping_is_held, read_is_held,
    registrations, release_changes, resources, settles, skip_turns, turn, turns_until, waits_in,
    warm_up,
};
use crate::tests::mem_client::{ALL, ANY, Client, FREE, PAGE, RW, read_write};
use crate::tests::msg::{COPY, READ, WRITE, current, holds, moving, pair, poll, send, wait_args};
use crate::tests::processes::{all_go, copy_writer, hold, id, link, slow};
use crate::tests::proxy::{Caller, DATA, PATH_A, PATH_B, Proxy, Sibling, raw};
use crate::tests::{Counts, counts};
use crate::{console, memory};

/// A code that no other end has.
const ENDED: u64 = 9;
/// The code of a second cause.
const LATER: u64 = 10;
/// More steps than the end of any process here has.
const MANY_STEPS: usize = 100;
/// Turns for a woken thread to finish its call.
const TURNS: u64 = 4;
/// An address without a page.
const HOLE: u64 = user::WINDOW_START;

pub(super) fn run() {
    let mut c = Checks::new("delegate-end");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        ("the steps leave nothing", states as fn(&mut Checks)),
        ("nor do the reasons", reasons),
        ("nor do ends by the last handle", last_handle),
        ("nor do skipped turns", skipped_turns),
        ("nor does a process that never ran", never_ran),
        ("nor does a reader of the console", console_reader),
        ("nor do the closes", closes),
        (
            "nor does a process that closes its last handle to itself",
            closes_itself,
        ),
        ("nor does a process that keeps itself", keeps_itself),
        ("nor do two that keep each other", keep_each_other),
        (
            "nor does one that dropped another",
            outlives_what_it_dropped,
        ),
        ("nor do created threads", created_threads),
        ("nor do processes in a queue", queued_processes),
        ("nor does a process in its own queue", queued_self),
        (
            "nor do installed handles and their waiters",
            installed_waiters,
        ),
        (
            "nor does a queue discarded by an install",
            install_discards_queue,
        ),
        (
            "direct creation and teardown leave nothing",
            direct_teardown,
        ),
        ("explicit and self ends leave nothing", explicit_ends),
        (
            "a wide process leaves nothing after settlement",
            wide_process,
        ),
        (
            "closing the last direct handle leaves nothing",
            outlives_handles,
        ),
        ("an interrupted creation leaves nothing", stopped_creator),
        ("nor do 1.0 programs that close", old_program_closes),
        ("nor one that leaves its child", old_program_leaves),
        ("an ended space gives everything back", ended_space),
        ("waits at another space leave nothing", target_waits),
        (
            "changes across a target's end leave nothing",
            target_changes,
        ),
        (
            "a change across the caller's end leaves nothing",
            caller_ends,
        ),
        (
            "an unmap that owns a reference leaves nothing",
            unmap_reference,
        ),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

fn is_settled(id: ObjectId) -> bool {
    with_objects(|arena, _| process::is_settled(arena, id))
}

fn waits_for_process(block: Block) -> bool {
    matches!(block, Block::Process { .. })
}

/// Lets everything run until the reaper has nothing left to do.
fn finish_reaper() {
    assert!(settles(|| !reaper::has_work()), "the reaper finishes");
}

/// Closes the kernel's handle to the program, without the wait for its end.
fn let_go(p: Proxy) {
    drop_kernel_handle(p.process());
    // It would close the same handle.
    core::mem::forget(p);
}

/// The counts with one ended process more, to which the kernel has a handle.
fn with_record(before: Counts) -> Counts {
    Counts {
        live_objects: before.live_objects + 1,
        processes: before.processes + 1,
        kernel_handles: before.kernel_handles + 1,
        ..before
    }
}

/// The reaper does one step of an end at a time, and two programs wait for it.
fn states(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut parent, _) = current(&[]);
    let mut sibling = parent.sibling();
    let before = counts();
    let (mut child, grants) = current(&[(boot.root, READ | COPY)]);
    let root = *grants.first().expect("one handle");
    child
        .open(root, "bin/hello", u64::from(READ.bits()))
        .expect("open");
    pair(&mut child, 64, 0);
    let to_child = hold(&parent, &child);
    parent.post(syscall::WAIT, [raw(to_child), DATA, 0, 0, 0]);
    sibling.post(
        syscall::OBJECT_WAIT,
        wait_args(to_child, Conditions::SETTLED, FOREVER),
    );
    assert!(
        waits_in(parent.slot(), waits_for_process) && waits_in(sibling.slot, waits_for_process),
        "both wait"
    );
    let slot = child.slot();
    child.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    assert!(turns_until(|| has_stopped(slot)), "its thread stops");

    let child_id = id(&child);
    let mut steps = 0;
    let mut is_early = false;
    while !is_settled(child_id) && steps < MANY_STEPS {
        is_early |=
            parent.is_done() || sibling.is_done() || process::try_wait(child.process()) != Ok(None);
        reaper::run_one_step();
        for _ in 0..TURNS {
            turn();
        }
        steps += 1;
    }
    c.check("the exit cannot be read while a step is left")
        .equals(
            (is_early, steps > 5, steps < MANY_STEPS),
            (false, true, true),
        );
    assert!(
        turns_until(|| parent.is_done() && sibling.is_done()),
        "both calls report the settled process"
    );
    c.check("when wait returns, only the record is left, although two handles exist")
        .equals(counts(), with_record(before));
    c.check("object_wait returns with it").equals(
        (sibling.is_done(), sibling.finish(), parent.finish()),
        (true, holds(Conditions::SETTLED), Ok(0)),
    );
    c.check("and the exit stays").equals(
        [parent.wait(to_child), parent.wait(to_child)],
        [Ok(ExitStatus::Exited(9)); 2],
    );
}

/// What ends a process.
#[derive(Clone, Copy)]
enum Cause {
    Exit,
    LastThread,
    Fault,
}

/// When another cause comes from outside.
#[derive(Clone, Copy)]
enum Second {
    Before,
    After,
}

/// Each cause with a second one before and after it.
fn reasons(c: &mut Checks) {
    let later = Ok(LATER);
    let first = [
        (Cause::Exit, (Ok(ENDED), ThreadEnd::Exited(ENDED))),
        // The code of the last thread is not that of the process, and another
        // reason can still come before the process has ended.
        (Cause::LastThread, (later, ThreadEnd::Exited(ENDED))),
        (Cause::Fault, (Err(Some(HOLE)), ThreadEnd::Faulted)),
    ];
    let after = first.map(|(cause, _)| ended_twice(cause, Second::After));
    c.check("a second reason does not replace the first one")
        .equals(after, first.map(|(_, end)| end));
    c.check("also if it comes from outside, and the thread has a reason of its own")
        .equals(
            first.map(|(cause, _)| ended_twice(cause, Second::Before)),
            [(later, ThreadEnd::WithProcess); 3],
        );

    let (mut p, _) = current(&[]);
    p.post(syscall::THREAD_EXIT, [ENDED, 0, 0, 0, 0]);
    c.check("a process whose last thread leaves alone has code 0")
        .equals(p.end().status(), ExitStatus::Exited(0));
}

/// Ends a process by `cause` and from outside. Returns its exit code, or the address
/// whose access faulted, and how its thread ended.
fn ended_twice(cause: Cause, second: Second) -> (Result<u64, Option<u64>>, ThreadEnd) {
    let (mut p, _) = current(&[]);
    let (id, slot) = (id(&p), p.slot());
    let own = p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self");
    let own = Handle::from_raw(u32::try_from(own).expect("a handle"));
    let record = process::handle_behind(p.process(), own).expect("a kernel handle");

    if matches!(second, Second::Before) {
        exit_beside(id, LATER);
    }
    post_cause(&mut p, cause);
    assert!(turns_until(|| has_stopped(slot)), "its thread stops");
    if matches!(second, Second::After) {
        exit_beside(id, LATER);
    }

    let end = match p.end() {
        UserReturn::Exited(code) => Ok(code),
        UserReturn::Fault(fault) => Err(fault.address),
        UserReturn::Ended | UserReturn::FaultPortClosed => Err(None),
    };
    let thread = process::thread_end(record).expect("a thread");
    process::close(record).expect("close");
    (end, thread.expect("it has stopped"))
}

fn post_cause(p: &mut Proxy, cause: Cause) {
    match cause {
        Cause::Exit => p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]),
        Cause::LastThread => p.post(syscall::THREAD_EXIT, [ENDED, 0, 0, 0, 0]),
        Cause::Fault => {
            p.read_around(0, HOLE);
            p.post(syscall::TICKS, [0; 5]);
        }
    }
}

/// The last handle ends a process, or finds one that ends already.
fn last_handle(c: &mut Checks) {
    let ends = [false, true].map(|has_exited| {
        let (mut p, _) = current(&[]);
        let (id, slot) = (id(&p), p.slot());
        let own = p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self");
        let own = Handle::from_raw(u32::try_from(own).expect("a handle"));
        let record = process::handle_behind(p.process(), own).expect("a kernel handle");
        if has_exited {
            p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
            assert!(turns_until(|| has_stopped(slot)), "its thread stops");
        }

        drop(p);
        let is_gone = !process::is_live(id);
        let thread = process::thread_end(record).expect("a thread");
        process::close(record).expect("close");
        (is_gone, thread)
    });
    c.check("the last handle ends a process, and its thread ends with it")
        .equals(ends[0], (true, Some(ThreadEnd::WithProcess)));
    c.check("but it does not replace the code of a thread that has called exit")
        .equals(ends[1], (true, Some(ThreadEnd::Exited(ENDED))));
}

/// The first of two ended processes gets no turns.
fn skipped_turns(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut held, grants) = current(&[(boot.root, READ | COPY)]);
    let root = *grants.first().expect("one handle");
    held.open(root, "bin/hello", u64::from(READ.bits()))
        .expect("open");
    let (mut other, _) = current(&[]);
    let files = counts().files;

    skip_turns(Some(id(&held)));
    for p in [&mut held, &mut other] {
        let slot = p.slot();
        p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
        assert!(turns_until(|| has_stopped(slot)), "its thread stops");
        // It is on the list before the next one ends.
        reaper::run_one_step();
    }
    let has_other = settles(|| is_settled(id(&other)));
    c.check("a process that gets no turns holds up no other one")
        .equals(
            (has_other, is_settled(id(&held)), counts().files),
            (true, false, files),
        );
    skip_turns(None);
    c.check("and settles with its next turns").equals(
        (held.end(), counts().files),
        (UserReturn::Exited(ENDED), files - 1),
    );
}

/// A created process has one end of a channel, and its last handle closes.
fn never_ran(c: &mut Checks) {
    let created = UserContext::new().expect("a process");
    let (mut other, _) = current(&[]);
    let link = link(created.handle(), other.process());
    // The end stays as an object, so only its rights can go.
    with_objects(|arena, _| arena.retain(link.end)).expect("a reference");
    other.post(
        syscall::OBJECT_WAIT,
        wait_args(link.far, Conditions::CLOSED, FOREVER),
    );
    let waits = waits_in(other.slot(), |block| matches!(block, Block::Message { .. }));

    let id = process::object_id(created.handle()).expect("process id");
    drop(created);
    let is_woken = turns_until(|| other.is_done());
    c.check("a process that ends before it ran closes its channels")
        .equals((waits, process::is_live(id), is_woken), (true, false, true));
    c.check("for the one that waits, and for a later look")
        .equals(
            [
                other.finish(),
                poll(&mut other, link.far, Conditions::READABLE),
            ],
            [holds(Conditions::CLOSED), holds(Conditions::READABLE)],
        );
    objects::release(&[link.end]);
}

/// The parent, here the kernel, keeps the handle to a reader and never waits.
fn console_reader(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.console, READ | WRITE | COPY)]);
    let input = raw(*grants.first().expect("one handle"));
    arm(1, || console::inject_input(b"k"));
    p.post(syscall::READ, [input, DATA, 8, 0, 0]);
    p.finish().expect("read");

    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(&mut shell).expect("spawn the kernel shell");
    console::inject_input(b"\r");
    let mut polls = 0;
    executor.run_until(|| {
        polls += 1;
        polls > 20
    });
    let is_kept = console::input_available();
    c.check("the kernel shell leaves the input to a program that has read it")
        .equals((is_kept, console::is_input_claimed()), (true, true));

    p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    let end = clock::ticks() + PATIENCE_TICKS;
    executor.run_until(|| !console::input_available() || clock::ticks() > end);
    c.check("and gets it after the end, although nobody has waited for that")
        .equals(
            (console::input_available(), console::is_input_claimed()),
            (false, false),
        );

    let (mut reader, grants) = current(&[(boot.console, READ)]);
    let input = raw(*grants.first().expect("one handle"));
    let reader_id = id(&reader);
    let slot = reader.slot();
    hold_read(Some(slot));
    reader.post(syscall::READ, [input, DATA, 8, 0, 0]);
    assert!(turns_until(read_is_held), "the reader enters read");
    skip_turns(Some(reader_id));
    exit_beside(reader_id, ENDED);
    hold_read(None);
    assert!(turns_until(|| has_stopped(slot)), "the reader stops");
    let claimed = console::is_input_claimed();
    let settled = is_settled(reader_id);
    skip_turns(None);
    c.check("a process that ends before a read takes no input claim")
        .equals((claimed, settled), (false, false));
}

/// `close` of the last handle to a process that has settled, or never ran.
fn closes(c: &mut Checks) {
    closes_one_between(c);
    let (mut first, _) = current(&[]);

    hold_changes();
    let last = slow(2);
    let (mut middle, _) = current(&[]);
    let ids = [id(&middle), id(&last.proxy)];
    hold(&middle, &last.proxy);
    let to_middle = hold(&first, &middle);
    drop(last);
    let mut waiting = [first.sibling(), first.sibling()];
    let [wait, object_wait] = &mut waiting;
    wait.post(syscall::WAIT, [raw(to_middle), DATA, 0, 0, 0]);
    object_wait.post(
        syscall::OBJECT_WAIT,
        wait_args(to_middle, Conditions::SETTLED, FOREVER),
    );
    assert!(
        waiting
            .iter()
            .all(|sibling| waits_in(sibling.slot, waits_for_process)),
        "both wait"
    );
    middle.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    let end = middle.end();
    drop(middle);
    let is_awake = turns_until(|| waiting.iter().all(Sibling::is_done));
    let results = waiting
        .each_mut()
        .map(|sibling| sibling.is_done().then(|| sibling.finish()));
    c.check("threads that wait for a process wake while one that it had dropped still ends")
        .equals(
            (is_awake, results),
            (true, [Some(Ok(0)), Some(holds(Conditions::SETTLED))]),
        );
    let settled = poll(&mut first, to_middle, Conditions::SETTLED);
    first.post(syscall::CLOSE, [raw(to_middle), 0, 0, 0, 0]);
    let waits = waits_in(first.slot(), waits_for_process);
    finish_reaper();
    c.check("a process settles while one that it had dropped still ends")
        .equals(
            (end, settled),
            (UserReturn::Exited(ENDED), holds(Conditions::SETTLED)),
        );
    c.check("but its last close waits for that one").equals(
        (waits, first.is_done(), ids.map(process::is_live)),
        (true, false, [true; 2]),
    );
    release_changes();
    c.check("and returns when both are gone").equals(
        (first.returned(), ids.map(process::is_live)),
        (Ok(0), [false; 2]),
    );

    let (mut alone, _) = current(&[]);
    let alone_id = id(&alone);
    let to_alone = hold(&first, &alone);
    alone.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    alone.end();
    drop(alone);
    finish_reaper();
    let was_live = process::is_live(alone_id);
    first.post(syscall::CLOSE, [raw(to_alone), 0, 0, 0, 0]);
    c.check("the last close of a settled process without one returns")
        .equals(
            (was_live, first.returned(), process::is_live(alone_id)),
            (true, Ok(0), false),
        );

    let created = UserContext::new().expect("a process");
    let created_id = process::object_id(created.handle()).expect("process id");
    let access = Access::new(ObjectKind::Process, PROCESS_RIGHTS);
    let to_created = process::grant_in(first.process(), access, created.handle()).expect("grant");
    drop(created);
    let settled = poll(&mut first, to_created, Conditions::SETTLED);
    first.post(syscall::CLOSE, [raw(to_created), 0, 0, 0, 0]);
    c.check("and so does that of a process that never ran")
        .equals(
            (settled, first.returned(), process::is_live(created_id)),
            (Err(AxiomError::TimedOut), Ok(0), false),
        );
}

/// The closed process holds the last handle to one that has settled, and that one
/// has dropped a process that still ends.
fn closes_one_between(c: &mut Checks) {
    let (mut closer, _) = current(&[]);
    let (owner, _) = current(&[]);
    let (mut settled, _) = current(&[]);
    hold_changes();
    let last = slow(2);
    let [settled_id, last_id] = [id(&settled), id(&last.proxy)];
    hold(&settled, &last.proxy);
    hold(&owner, &settled);
    drop(last);
    settled.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    settled.end();
    drop(settled);

    let owner_id = close_last(&mut closer, owner);
    close_waits(
        c,
        "a close waits for a settled process that the closed one had dropped",
        (closer, &[owner_id, settled_id, last_id]),
    );
}

/// `closer` closes the last handle to `owner`, whose thread stops. The reaper gets no
/// turn.
fn close_last(closer: &mut Proxy, owner: Proxy) -> ObjectId {
    let (owner_id, slot) = (id(&owner), owner.slot());
    let to_owner = hold(closer, &owner);
    drop(owner);
    closer.post(syscall::CLOSE, [raw(to_owner), 0, 0, 0, 0]);
    assert!(
        waits_in(closer.slot(), waits_for_process),
        "the close waits"
    );
    assert!(turns_until(|| has_stopped(slot)), "the thread stops");
    owner_id
}

/// The posted `close` returns only when all these processes are gone. One of them
/// cannot stop yet, and the others wait for it.
fn close_waits(c: &mut Checks, name: &str, (mut closer, ids): (Proxy, &[ObjectId])) {
    let live = || ids.iter().filter(|&&id| process::is_live(id)).count();
    finish_reaper();
    for _ in 0..TURNS {
        turn();
    }
    c.check(name)
        .equals((closer.is_done(), live()), (false, ids.len()));
    release_changes();
    c.check("and returns when all of them are gone")
        .equals((closer.returned(), live()), (Ok(0), 0));
}

/// The only handle to a process is in its own table.
fn keeps_itself(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let own = id(&p);
    hold(&p, &p);
    p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    let_go(p);
    c.check("a process with the only handle to itself goes when it ends")
        .equals(all_go(&[own]), true);
    finish_reaper();
}

fn closes_itself(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let id = id(&p);
    let own = hold(&p, &p);
    drop_kernel_handle(p.process());
    p.post(syscall::CLOSE, [raw(own), 0, 0, 0, 0]);
    core::mem::forget(p);
    c.check("closing the last handle to the caller ends it")
        .equals(all_go(&[id]), true);
}

fn keep_each_other(c: &mut Checks) {
    let (mut first, _) = current(&[]);
    let (mut second, _) = current(&[]);
    let ids = [id(&first), id(&second)];
    hold(&first, &second);
    hold(&second, &first);
    for p in [&mut first, &mut second] {
        p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    }
    let_go(first);
    let_go(second);
    c.check("two processes with the last handles to each other go when they end")
        .equals(all_go(&ids), true);
    finish_reaper();
}

/// A process ends while one still ends whose last handle it has closed.
fn outlives_what_it_dropped(c: &mut Checks) {
    for has_parent in [false, true] {
        hold_changes();
        let dropped = slow(2);
        let dropped_id = id(&dropped.proxy);
        let (mut p, _) = current(&[]);
        let mut sibling = p.sibling();
        let own = id(&p);
        let handle = hold(&p, &dropped.proxy);
        drop(dropped);
        p.post(syscall::CLOSE, [raw(handle), 0, 0, 0, 0]);
        assert!(waits_in(p.slot(), waits_for_process), "the close waits");
        sibling.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
        let parent = if has_parent {
            Some(p)
        } else {
            let_go(p);
            None
        };

        let settles_alone = settles(|| is_settled(own));
        finish_reaper();
        c.check("a process settles, and stays, while one that it dropped still ends")
            .equals(
                (settles_alone, [own, dropped_id].map(process::is_live)),
                (true, [true; 2]),
            );
        release_changes();
        let has_gone = all_go(&[dropped_id]);
        finish_reaper();
        if let Some(parent) = parent {
            c.check("a handle keeps it longer")
                .equals((has_gone, is_settled(own)), (true, true));
            drop(parent);
            c.check("until it closes")
                .equals(process::is_live(own), false);
        } else {
            c.check("and goes with it, if there is no handle")
                .equals((has_gone, process::is_live(own)), (true, false));
        }
    }
}

/// The last live thread leaves beside created ones.
fn created_threads(c: &mut Checks) {
    let before = counts();
    let stacks = kernel_stacks_in_use();
    let (mut p, _) = current(&[]);
    for _ in 0..3 {
        p.create_thread().expect("thread_create");
    }
    let with_threads = kernel_stacks_in_use();
    p.post(syscall::THREAD_EXIT, [ENDED, 0, 0, 0, 0]);
    let end = p.end();
    c.check("threads that nobody has started do not keep a process whose last one leaves")
        .equals(
            (with_threads, end, kernel_stacks_in_use()),
            (stacks + 4, UserReturn::Exited(0), stacks),
        );
    c.check("nor anything else of it")
        .equals(counts(), with_record(before));
}

fn process_to_send(sender: &Proxy, process: Handle) -> HandleTransfer {
    let access = Access::new(ObjectKind::Process, READ | Rights::TRANSFER);
    let source = process::grant_in(sender.process(), access, process).expect("a process grant");
    moving(source, READ)
}

/// Queues the last handles to eight running processes through `sender`.
/// Returns the one of them that cannot stop, and the others.
fn queue_running(p: &mut Proxy, sender: Handle) -> (ObjectId, Vec<ObjectId>) {
    hold_changes();
    let held = slow(2);
    let others: [Proxy; MESSAGE_HANDLES - 1] = core::array::from_fn(|_| current(&[]).0);
    let mut children = core::iter::once(&held.proxy).chain(&others);
    let transfers: [HandleTransfer; MESSAGE_HANDLES] = core::array::from_fn(|_| {
        process_to_send(
            p,
            children.next().expect("one child per transfer").process(),
        )
    });
    send(p, sender, b"", &transfers).expect("queue process handles");
    (id(&held.proxy), others.iter().map(id).collect())
}

/// Who empties the queue, and who waits for the processes in it.
fn queued_processes(c: &mut Checks) {
    let (owner, _) = current(&[]);
    let (mut closer, _) = current(&[]);
    let ends = link(owner.process(), closer.process());
    let (held, others) = queue_running(&mut closer, ends.far);
    let owner = close_last(&mut closer, owner);
    assert!(all_go(&others), "the others stop");
    close_waits(
        c,
        "a close waits for the processes in a queue that goes with the closed one",
        (closer, &[owner, held]),
    );

    queue_in_a_queue(c);
    for (name, way) in [
        (
            "also if another process closes a copy of the end first",
            Copy::Closes,
        ),
        ("or moves one in a message", Copy::Moves),
        ("or ends and closes one first", Copy::Ends),
    ] {
        copy_goes_first(c, name, way);
    }

    let (mut owner, _) = current(&[]);
    let (mut peer, _) = current(&[]);
    let link = link(owner.process(), peer.process());
    let (held, others) = queue_running(&mut peer, link.far);
    owner.post(syscall::CLOSE, [raw(link.near), 0, 0, 0, 0]);
    c.check("a close of the channel end itself waits for none of them")
        .equals((owner.returned(), process::is_live(held)), (Ok(0), true));
    release_changes();
    c.check("and they still go away")
        .equals((all_go(&others), all_go(&[held])), (true, true));
}

fn queued_self(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let process = id(&p);
    let (sender, _) = pair(&mut p, 1, 1);
    let to_self = process_to_send(&p, p.process());
    send(&mut p, sender, b"", &[to_self]).expect("queue a handle to the owner");
    p.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
    let_go(p);
    c.check("teardown drops its own last process handle from its queue")
        .equals(all_go(&[process]), true);
}

fn installed_waiters(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let mut sibling = p.sibling();
    let child = delegated::create(&mut p, REQUEST).expect("created process");
    let (end, _) = pair(&mut p, 1, 0);
    let receive = crate::tests::msg::receive;
    assert_eq!(receive(&mut p, end, 0, 0), Err(AxiomError::Busy));
    let set = p
        .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
        .expect("wait set");
    let conditions = Conditions::READABLE;
    p.write(
        PATH_A,
        &SetEntry {
            handle: raw(end),
            conditions: conditions.bits(),
            ..SetEntry::default()
        }
        .encode(),
    );
    let entry = p
        .call(syscall::WAIT_SET_ADD, [set, PATH_A, 0, 0, 0])
        .expect("wait set entry");
    sibling.post(syscall::OBJECT_WAIT, wait_args(end, conditions, FOREVER));
    assert!(
        waits_in(sibling.slot, |block| matches!(block, Block::Message { .. })),
        "the sibling registers its wait"
    );

    let args = delegated::install_args(&mut p, child.process, &[moving(end, READ)]);
    let installed = p.call(syscall::PROCESS_INSTALL, args);
    assert_eq!(receive(&mut p, end, 0, 0), Err(AxiomError::InvalidHandle));
    assert!(
        turns_until(|| sibling.is_done()),
        "the move wakes the sibling"
    );
    c.check("install removes the moved handle's wait set entry and wakes its waiter")
        .equals(
            (
                installed,
                sibling.finish(),
                p.call(syscall::WAIT_SET_REMOVE, [set, entry, 0, 0, 0]),
            ),
            (
                Ok(0),
                Err(AxiomError::InvalidHandle),
                Err(AxiomError::NotFound),
            ),
        );
}

fn install_discards_queue(c: &mut Checks) {
    hold_changes();
    let blocked = slow(2);
    let held = id(&blocked.proxy);
    let (mut p, _) = current(&[]);
    let caller = id(&p);
    let child = delegated::create(&mut p, REQUEST).expect("created process");
    let target = delegated::behind(&p, child.process);
    let (reader, peer) = pair(&mut p, 1, 2);
    let memory = p
        .call(
            syscall::MEMORY_CREATE,
            [PAGE, u64::from((READ | Rights::TRANSFER).bits()), 0, 0, 0],
        )
        .map(crate::tests::msg::handle)
        .expect("transferable memory");
    let object = delegated::behind(&p, memory);
    let queued = [
        process_to_send(&p, blocked.proxy.process()),
        moving(memory, READ),
    ];
    send(&mut p, peer, b"", &queued).expect("queue the process and memory");
    drop(blocked);

    let args = delegated::install_args(&mut p, child.process, &[moving(reader, WRITE)]);
    p.post(syscall::PROCESS_INSTALL, args);
    assert!(
        turns_until(|| p.is_done()),
        "discard does not wait for the queued process"
    );
    c.check("install drops the reader and its queued references outside teardown")
        .equals(
            (
                p.finish(),
                poll(&mut p, peer, Conditions::CLOSED),
                send(&mut p, peer, b"", &[]),
                process::is_live(held),
                process::is_live(object),
            ),
            (
                Ok(0),
                holds(Conditions::CLOSED),
                Err(AxiomError::PeerClosed),
                true,
                false,
            ),
        );

    let_go(p);
    c.check("the installer and target can go while the discarded process unwinds")
        .equals(all_go(&[caller, target]), true);
    release_changes();
    c.check("the discarded process goes after it resumes")
        .equals(all_go(&[held]), true);
}

/// The end with the messages lies in the queue of another end, which the closed
/// process holds.
fn queue_in_a_queue(c: &mut Checks) {
    let (owner, _) = current(&[]);
    let (mut closer, _) = current(&[]);
    let outer = link(owner.process(), closer.process());
    let inner = link(closer.process(), closer.process());
    let (held, others) = queue_running(&mut closer, inner.far);
    send(
        &mut closer,
        outer.far,
        b"",
        &[moving(inner.near, READ | WRITE)],
    )
    .expect("send");

    let owner = close_last(&mut closer, owner);
    assert!(all_go(&others), "the others stop");
    close_waits(
        c,
        "or for those in a queue in that queue",
        (closer, &[owner, held]),
    );
}

/// How another process loses a handle to the end that can only write.
#[derive(Clone, Copy)]
enum Copy {
    Closes,
    Moves,
    Ends,
}

/// The rights of the closed process are gone, and its queue is still full. Then the
/// copy of another process goes.
fn copy_goes_first(c: &mut Checks, name: &str, way: Copy) {
    let (owner, _) = current(&[]);
    let (mut closer, _) = current(&[]);
    let (mut other, _) = current(&[]);
    let link = link(owner.process(), closer.process());
    // In the first slot, so it goes in the first step for this process.
    let copy = copy_writer(&link, other.process());
    let (near, _far) = pair(&mut other, 64, 1);
    let (held, others) = queue_running(&mut closer, link.far);
    finish_reaper();

    let slot = other.slot();
    let owner = close_last(&mut closer, owner);
    let end_state = || {
        with_objects(|arena, _| {
            let end = ipc::endpoint(arena, link.end).expect("the end");
            (
                end.has_reader(),
                end.has_message(),
                arena.references(link.end),
            )
        })
    };
    let mut steps = 0;
    while end_state().0 && steps < MANY_STEPS {
        reaper::run_one_step();
        assert!(end_state().1, "the queue stays while the reader goes");
        steps += 1;
    }
    assert_eq!(
        end_state(),
        (false, true, Ok(2)),
        "between the two steps for the end"
    );

    match way {
        Copy::Closes => other.post(syscall::CLOSE, [raw(copy), 0, 0, 0, 0]),
        Copy::Moves => {
            other.write(PATH_A, &moving(copy, WRITE).encode());
            other.post(syscall::CHANNEL_SEND, [raw(near), DATA, 0, PATH_A, 1]);
        }
        Copy::Ends => {
            skip_turns(Some(owner));
            other.post(syscall::EXIT, [ENDED, 0, 0, 0, 0]);
            assert!(turns_until(|| has_stopped(slot)), "its thread stops");
            let mut copy_steps = 0;
            while end_state().2 == Ok(2) && copy_steps < MANY_STEPS {
                reaper::run_one_step();
                assert!(end_state().1, "the queue stays while the copy goes");
                copy_steps += 1;
            }
            assert_eq!(
                end_state(),
                (false, true, Ok(1)),
                "the copy closed while the queue stayed"
            );
            skip_turns(None);
        }
    }
    if !matches!(way, Copy::Ends) {
        assert!(turns_until(|| other.is_done()), "the call returns");
        assert_eq!(other.finish(), Ok(0), "the call");
    }
    assert!(all_go(&others), "the others stop");
    close_waits(c, name, (closer, &[owner, held]));
}

/// A program with the archived program, and a channel for its child.
struct Family {
    p: Proxy,
    file: Handle,
    near: Handle,
    far: Handle,
}

impl Family {
    fn new() -> Self {
        let boot = objects::boot_handles().expect("boot handles");
        let (mut p, grants) = current(&[(boot.root, READ | COPY)]);
        let root = *grants.first().expect("one handle");
        let file = p
            .open(root, "bin/family-1.0", u64::from((READ | COPY).bits()))
            .expect("open");
        let (near, far) = p.channel().expect("channel");
        Self { p, file, near, far }
    }

    /// Starts the program without giving the reaper a turn.
    fn start(&mut self, args: &[u8]) -> Handle {
        let grants = [self.file, self.far].map(|handle| abi::process::Grant {
            handle,
            rights: READ | COPY,
        });
        let records: Vec<_> = grants
            .iter()
            .flat_map(abi::process::Grant::encode)
            .collect();
        self.p.write(PATH_B, &records);
        self.p.write(PATH_A, args);
        self.p.post(
            syscall::SPAWN,
            [raw(self.file), PATH_B, 2, PATH_A, args.len() as u64],
        );
        assert!(turns_until(|| self.p.is_done()), "spawn returns");
        let program = self.p.finish().expect("spawn");
        Handle::from_raw(u32::try_from(program).expect("a handle"))
    }

    /// Whether nobody can send to this side any more. The reaper gets no turn.
    fn is_closed(&mut self) -> bool {
        self.p.post(
            syscall::OBJECT_WAIT,
            wait_args(self.near, Conditions::READABLE, 0),
        );
        assert!(
            turns_until(|| self.p.is_done()),
            "a call that does not wait"
        );
        self.p.finish() == holds(Conditions::READABLE)
    }
}

/// The program closes a running child, and starts the next one in its place.
fn old_program_closes(c: &mut Checks) {
    let mut family = Family::new();
    let ends = [1, 2].map(|free| {
        let taken = TakenStacks::all_but(free);
        let program = family.start(b"close");
        let end = family.p.wait(program).expect("wait");
        family.p.close(program).expect("close");
        drop(taken);
        end
    });
    let failed = 100 + u64::from(AxiomError::OutOfMemory.code());
    c.check("a 1.0 program needs a thread for its child")
        .equals(ends[0], ExitStatus::Exited(failed));
    c.check("and gets that of a running one back with the close of its last handle")
        .equals(ends[1], ExitStatus::Exited(42));
}

/// The processes that the kernel created after the one of `p`, oldest first.
fn younger(p: &Proxy) -> Vec<ObjectId> {
    let own = id(p);
    let mut found: Vec<_> = with_objects(|arena, _| {
        let processes = arena.iter().filter_map(|(id, object)| {
            let process = object.as_process().ok()?;
            Some((process.label, id))
        });
        processes.filter(|&(_, id)| id != own).collect()
    });
    found.sort_unstable_by_key(|&(label, _)| label);
    found.into_iter().map(|(_, id)| id).collect()
}

fn has_exited(id: ObjectId) -> bool {
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a process").as_process();
        matches!(process, Ok(process) if !matches!(process.state, ProcessState::Ready | ProcessState::Running))
    })
}

fn thread_slot(id: ObjectId) -> usize {
    with_objects(|arena, _| {
        let process = arena
            .get(id)
            .expect("a process")
            .as_process()
            .expect("a process");
        let thread = process
            .lock_handles()
            .local
            .threads
            .iter()
            .flatten()
            .next()
            .copied()
            .expect("a thread");
        arena
            .get(thread)
            .expect("a thread")
            .as_thread()
            .expect("a thread")
            .slot
    })
}

/// The program ends while its child runs, and its parent keeps the handle.
fn old_program_leaves(c: &mut Checks) {
    let mut family = Family::new();
    let program = family.start(b"leave");
    family.p.post(syscall::CLOSE, [raw(family.far), 0, 0, 0, 0]);
    let has_left = turns_until(|| {
        family.p.is_done()
            && matches!(
                younger(&family.p).as_slice(),
                &[parent, _] if has_exited(parent) && has_stopped(thread_slot(parent))
            )
    });
    family.p.finish().expect("close");
    let &[parent, child] = younger(&family.p).as_slice() else {
        panic!("the program and its child");
    };
    let child_slot = thread_slot(child);
    let before = (has_left, has_exited(child), family.is_closed());

    let mut steps = 0;
    let mut child_reapable = false;
    while !family.is_closed() && steps < MANY_STEPS {
        if !child_reapable && has_exited(child) {
            assert!(turns_until(|| has_stopped(child_slot)), "the child stops");
            child_reapable = true;
        }
        reaper::run_one_step();
        steps += 1;
    }
    // The table of the child is closed, but the process is not gone.
    skip_turns(Some(child));
    c.check("the end of a 1.0 program also ends its child, and with it their channel")
        .equals(
            (before, steps < MANY_STEPS, has_exited(child)),
            ((true, false, false), true, true),
        );
    let end = family.p.wait(program);
    family.p.post(syscall::CLOSE, [raw(program), 0, 0, 0, 0]);
    let waits = waits_in(family.p.slot(), waits_for_process);
    c.check("the exit can be read before the child is gone, but close waits")
        .equals(
            (end, waits, [parent, child].map(process::is_live)),
            (Ok(ExitStatus::Exited(42)), true, [true; 2]),
        );
    skip_turns(None);
    c.check("and returns when it is gone").equals(
        (family.p.returned(), [parent, child].map(process::is_live)),
        (Ok(0), [false; 2]),
    );
}

const LARGE: u64 = 1_100 * PAGE;
const LAST_PAGE: u64 = FREE + LARGE - PAGE;

/// The test lends a handle that only process creation will be able to supply.
fn give_space(caller: &Proxy, target: Space) -> Handle {
    let caller = id(caller);
    with_objects(|arena, _| {
        process::with_handles(arena, caller, |arena, handles| -> Result<_, AxiomError> {
            let handle = handles.insert(
                Access::new(ObjectKind::AddressSpace, SPACE_RIGHTS),
                target.id,
            )?;
            arena.retain(target.id).expect("retain target");
            Ok(handle)
        })
    })
    .expect("give out an address space")
}

fn space_refs(space: Space) -> Option<u32> {
    with_objects(|arena, _| arena.references(space.id).ok())
}

fn ended_space(c: &mut Checks) {
    hold_changes();
    let target = slow(2);
    let space = target.hooks();
    let (mut caller, _) = Client::new(&[]);
    caller.space = give_space(&caller.proxy, space);
    let object = caller.create(PAGE, RW).expect("one page");

    exit_beside(id(&target.proxy), ENDED);
    let denied = |caller: &mut Client| {
        [
            caller.map(MapRequest {
                address: LAST_PAGE,
                ..read_write(object, PAGE)
            }),
            caller.reserve(LAST_PAGE, PAGE),
            caller.protect((DATA, PAGE), Permissions::READ),
            caller.unmap(DATA, PAGE),
            caller.query(DATA).map(|_| 0),
            caller.space_info().map(|_| 0),
        ]
    };
    c.check("all six operations refuse a marked space before its last thread stops")
        .equals(
            (has_stopped(target.proxy.slot()), denied(&mut caller)),
            (false, [Err(AxiomError::NotFound); 6]),
        );

    release_changes();
    c.check("the process settles with a handle to its space still open")
        .equals(target.proxy.end(), UserReturn::Exited(ENDED));
    drop(target);

    c.check("the same operations refuse the shell after teardown")
        .equals(denied(&mut caller), [Err(AxiomError::NotFound); 6]);
    c.check("the shell keeps its limits and validates the range before its state")
        .equals(
            caller.reserve(FREE + 1, PAGE),
            Err(AxiomError::InvalidArgument),
        );
    let (info, info_args) = caller.space_info_args(HOLE);
    c.check("an unmapped info output wins over the end of the target")
        .equals(
            caller.proxy.call(info, info_args),
            Err(AxiomError::InvalidArgument),
        );
    c.check("an unmapped query output wins over the end of the target")
        .equals(
            caller.proxy.call(
                syscall::ADDRESS_SPACE_QUERY,
                [raw(caller.space), FREE, HOLE, 0, 0],
            ),
            Err(AxiomError::InvalidArgument),
        );
    c.check("a map beyond its memory object wins over the end of the target")
        .equals(
            caller.map(MapRequest {
                offset: PAGE,
                address: FREE,
                ..read_write(object, PAGE)
            }),
            Err(AxiomError::InvalidArgument),
        );
    c.check("the shell has no ranges and only the caller's handle")
        .equals(
            with_objects(|arena, _| {
                let Ok(Object::AddressSpace(space)) = arena.get(space.id) else {
                    panic!("the handle keeps the shell alive");
                };
                (space.limits().start(), space.lock().mappings().ranges())
            }),
            (user::WINDOW_START, 0),
        );
    c.check("the process no longer holds a reference")
        .equals(space_refs(space), Some(1));
    caller.proxy.close(caller.space).expect("close shell");
    c.check("the last reference removes the shell")
        .equals(space_refs(space), None);
}

fn target_waits(c: &mut Checks) {
    let (mut caller, _) = Client::new(&[]);
    let own = caller.hooks();
    let (mut target, _) = Client::new(&[]);
    let space = target.hooks();
    caller.space = give_space(&caller.proxy, space);
    let object = caller.create(PAGE, RW).expect("one page");

    let (map, map_args) = caller.map_args(MapRequest {
        address: FREE,
        ..read_write(object, PAGE)
    });
    for (name, (number, args), wanted) in [
        ("query", caller.query_args(FREE), Ok(0)),
        ("reserve", caller.reserve_args(FREE, PAGE), Ok(FREE)),
        ("map", (map, map_args), Ok(FREE)),
        (
            "protect",
            caller.protect_args((FREE, PAGE), Permissions::READ),
            Ok(0),
        ),
        ("unmap", caller.unmap_args(FREE, PAGE), Ok(0)),
    ] {
        target.map_new(FREE, PAGE).expect("map target page");
        let change = match number {
            syscall::ADDRESS_SPACE_PROTECT | syscall::ADDRESS_SPACE_UNMAP => {
                space.begin_protect((FREE, PAGE), Permissions::READ_WRITE)
            }
            _ => space.begin_unmap(FREE, PAGE),
        };
        if number == map {
            // Query writes its result over the request record.
            caller.proxy.write(
                PATH_A,
                &MapRequest {
                    address: FREE,
                    ..read_write(object, PAGE)
                }
                .encode(),
            );
        }
        caller.proxy.post(number, args);
        assert!(
            turns_until(|| is_waiting(caller.proxy.slot())),
            "the caller waits"
        );
        c.check(&alloc::format!("{name} registers only at the target"))
            .equals(space_waiters([own, space]), [0, 1]);

        let outcome = change.complete(|| ());
        let done = turns_until(|| caller.proxy.is_done());
        c.check(&alloc::format!("{name} wakes when its target changes"))
            .equals((outcome, done), (Ok(()), true));
        c.check(&alloc::format!("{name} returns its result"))
            .equals(caller.proxy.finish(), wanted);
        if wanted == Ok(FREE) || number == syscall::ADDRESS_SPACE_PROTECT {
            target.unmap(FREE, PAGE).expect("clear target range");
        }
    }
    waits_at_ending_target(c, &mut caller, &mut target);
}

fn space_waiters(spaces: [Space; 2]) -> [u32; 2] {
    with_objects(|arena, _| {
        spaces.map(|space| {
            arena
                .get(space.id)
                .expect("space")
                .as_address_space()
                .expect("live space")
                .waiting()
        })
    })
}

fn waits_at_ending_target(c: &mut Checks, caller: &mut Client, target: &mut Client) {
    let own = caller.hooks();
    let space = target.hooks();
    let mut sibling = caller.proxy.sibling();
    target.map_new(FREE, PAGE).expect("map target page");
    let change = space.begin_unmap(FREE, PAGE);
    own.change(DATA, PageChange::Leave);
    let (query, args) = caller.query_args(FREE);
    caller.proxy.post(query, args);
    sibling.post(query, [raw(caller.space), FREE, DATA, 0, 0]);
    assert!(
        turns_until(|| is_waiting(caller.proxy.slot()) && is_waiting(sibling.slot)),
        "both queries wait"
    );
    c.check("both queries register at the target, even with an absent output page")
        .equals(space_waiters([own, space]), [0, 2]);

    exit_beside(id(&target.proxy), ENDED);
    c.check("the end wakes both queries before the changer resumes")
        .equals(
            turns_until(|| caller.proxy.is_done() && sibling.is_done()),
            true,
        );
    c.check("both queries return NotFound even though the output page is still absent")
        .equals(
            (caller.proxy.finish(), sibling.finish()),
            (Err(AxiomError::NotFound), Err(AxiomError::NotFound)),
        );
    c.check("the suspended change also gives up")
        .equals(change.complete(|| ()), Err(AxiomError::NotFound));
    c.check("the target settles after giving up the range")
        .equals(target.proxy.end(), UserReturn::Exited(ENDED));
}

#[derive(Clone, Copy)]
enum Edit {
    Map,
    Protect,
    Unmap,
}

impl Edit {
    fn args(self, caller: &mut Client, target: &mut Client) -> (u64, [u64; 5]) {
        match self {
            Self::Map => {
                let object = caller.create(LARGE, RW).expect("create");
                caller.map_args(MapRequest {
                    address: FREE,
                    ..read_write(object, LARGE)
                })
            }
            Self::Protect => {
                let object = target.create(LARGE, ALL).expect("create");
                target
                    .map(MapRequest {
                        address: FREE,
                        maximum: ANY.bits(),
                        ..read_write(object, LARGE)
                    })
                    .expect("map");
                caller.protect_args((FREE, LARGE), Permissions::READ_EXECUTE)
            }
            Self::Unmap => {
                target.map_new(FREE, LARGE).expect("map");
                caller.unmap_args(FREE, LARGE)
            }
        }
    }
}

fn target_changes(c: &mut Checks) {
    for edit in [Edit::Map, Edit::Protect, Edit::Unmap] {
        for end in [TargetEnd::Explicit, TargetEnd::LastHandle] {
            target_ends_during(c, (edit, end, ChangePause::FirstGroup));
        }
    }
    for pause in [ChangePause::GivingAccess, ChangePause::BeforeFinish] {
        target_ends_during(c, (Edit::Protect, TargetEnd::Explicit, pause));
    }
}

enum TargetEnd {
    Explicit,
    LastHandle,
}

enum ChangePause {
    FirstGroup,
    GivingAccess,
    BeforeFinish,
}

fn target_ends_during(c: &mut Checks, (edit, end, pause): (Edit, TargetEnd, ChangePause)) {
    let (mut caller, _) = Client::new(&[]);
    let mut sibling = caller.proxy.sibling();
    let (mut target, _) = Client::new(&[]);
    let space = target.hooks();
    let target_id = id(&target.proxy);
    caller.space = give_space(&caller.proxy, space);
    let process = hold(&caller.proxy, &target.proxy);
    let call = edit.args(&mut caller, &mut target);
    pause_change(&mut caller.proxy, call, (space, pause));
    let closes = matches!(end, TargetEnd::LastHandle);
    if closes {
        let_go(target.proxy);
        sibling
            .call(syscall::CLOSE, [raw(caller.space), 0, 0, 0, 0])
            .expect("close space");
        sibling
            .call(syscall::CLOSE, [raw(process), 0, 0, 0, 0])
            .expect("close process");
    } else {
        exit_beside(target_id, ENDED);
        assert_eq!(target.proxy.end(), UserReturn::Exited(ENDED));
        drop(target);
    }

    check_reused_root(c, &mut caller, (space, target_id, end));
}

fn pause_change(
    caller: &mut Proxy,
    (number, args): (u64, [u64; 5]),
    (space, pause): (Space, ChangePause),
) {
    let point = match pause {
        ChangePause::FirstGroup => MappingPause::BetweenGroups,
        ChangePause::GivingAccess => MappingPause::GivingAccess,
        ChangePause::BeforeFinish => MappingPause::BeforeFinish,
    };
    hold_mapping_at(Some((caller.slot(), point)));
    caller.post(number, args);
    assert!(turns_until(mapping_is_held), "the change reached its pause");
    assert!(space.is_changing(FREE), "the range is still marked");
    if matches!(pause, ChangePause::GivingAccess) {
        let executable =
            |page| memory::user_access(space.root, page).is_some_and(|access| access.executable);
        assert!(executable(FREE) && !executable(LAST_PAGE));
    }
}

fn check_reused_root(
    c: &mut Checks,
    caller: &mut Client,
    (space, target_id, end): (Space, ObjectId, TargetEnd),
) {
    let closes = matches!(end, TargetEnd::LastHandle);
    let is_settled = !process::is_live(target_id) || is_settled(target_id);
    c.check("the target gives back its memory while the changer is paused")
        .equals(
            (is_settled, memory::user_frame(space.root, FREE)),
            (true, None),
        );
    c.check("the paused change has one reference beside any open handle")
        .equals(space_refs(space), Some(if closes { 1 } else { 2 }));

    let replacement = UserContext::new().expect("replacement");
    let root = replacement.root().expect("root");
    replacement
        .map(FREE, memory::Pages::new(1_100).expect("sentinel pages"))
        .expect("map sentinel");
    let pages = [FREE, FREE + 512 * PAGE, LAST_PAGE];
    let entries = || {
        pages.map(|page| {
            (
                memory::user_frame(root, page),
                memory::user_access(root, page),
            )
        })
    };
    let before = entries();
    c.check("the replacement obtained the old root")
        .equals(root, space.root);

    hold_mapping_at(None);
    c.check("the change gives up without touching the replacement")
        .equals(
            (caller.proxy.finish(), entries()),
            (Err(AxiomError::NotFound), before),
        );
    let left = space_refs(space);
    if !closes {
        caller.proxy.close(caller.space).expect("close shell");
    }
    c.check("the last reference goes without freeing the replacement's root")
        .equals(
            (left, space_refs(space), entries()),
            (if closes { None } else { Some(1) }, None, before),
        );
}

/// A caller loses both handles during a live change, then ends in another change.
fn caller_ends(c: &mut Checks) {
    for edit in [Edit::Map, Edit::Protect, Edit::Unmap] {
        caller_ends_during(c, edit);
    }
}

fn caller_ends_during(c: &mut Checks, edit: Edit) {
    let (mut caller, _) = Client::new(&[]);
    let mut sibling = caller.proxy.sibling();
    let (mut target, _) = Client::new(&[]);
    let space = target.hooks();
    caller.space = give_space(&caller.proxy, space);
    let process = hold(&caller.proxy, &target.proxy);
    let (number, args) = edit.args(&mut caller, &mut target);
    let (result, access) = match edit {
        Edit::Map => (Ok(FREE), Some((true, false))),
        Edit::Protect => (Ok(0), Some((false, true))),
        Edit::Unmap => (Ok(0), None),
    };
    let last_access = || {
        memory::user_access(space.root, LAST_PAGE)
            .map(|access| (access.writable, access.executable))
    };
    hold_changes();
    caller.proxy.post(number, args);
    assert!(turns_until(|| space.is_changing(FREE)), "the change began");
    sibling
        .call(syscall::CLOSE, [raw(caller.space), 0, 0, 0, 0])
        .expect("close space");
    sibling
        .call(syscall::CLOSE, [raw(process), 0, 0, 0, 0])
        .expect("close process");
    release_changes();
    c.check("a live target gets the whole change after the two handles close")
        .equals(
            (
                caller.proxy.finish(),
                space.is_changing(FREE),
                last_access(),
            ),
            (result, false, access),
        );
    if access.is_some() {
        target.unmap(FREE, LARGE).expect("clear target range");
    }

    caller.space = give_space(&caller.proxy, space);
    let (number, args) = edit.args(&mut caller, &mut target);
    let slot = caller.proxy.slot();
    hold_changes();
    caller.proxy.post(number, args);
    assert!(
        turns_until(|| space.is_changing(FREE)),
        "the second change began"
    );
    exit_beside(id(&caller.proxy), ENDED);
    release_changes();
    assert!(turns_until(|| has_stopped(slot)), "the caller unwound");
    c.check("a live target gets the whole change when only the caller ends")
        .equals((space.is_changing(FREE), last_access()), (false, access));
}

fn unmap_reference(c: &mut Checks) {
    let (mut caller, _) = Client::new(&[]);
    let (mut target, _) = Client::new(&[]);
    let space = target.hooks();
    caller.space = give_space(&caller.proxy, space);
    target.map_new(FREE, PAGE).expect("map");
    target
        .map_new(FREE + PAGE, PAGE)
        .expect("map a second object");
    let [taken, remaining] = with_objects(|arena, _| {
        let state = arena
            .get(space.id)
            .expect("space")
            .as_address_space()
            .expect("live space");
        let objects = [FREE, FREE + PAGE].map(|address| {
            let Usage::Mapped(mapping) =
                state.mappings().region(address).expect("mapped page").usage
            else {
                panic!("the page is mapped");
            };
            mapping.object
        });
        drop(state);
        let [first, _] = objects;
        // Keep a reference so the count exposes a double release by the unmap.
        arena.retain(first).expect("test reference");
        objects
    });

    hold_mapping_at(Some((caller.proxy.slot(), MappingPause::AfterUnmapTake)));
    let (number, args) = caller.unmap_args(FREE, 2 * PAGE);
    caller.proxy.post(number, args);
    assert!(
        turns_until(mapping_is_held),
        "the first object has left the table"
    );
    exit_beside(id(&target.proxy), ENDED);
    assert_eq!(target.proxy.end(), UserReturn::Exited(ENDED));

    c.check("the reaper releases the second mapping and the unmap keeps the first reference")
        .equals(
            with_objects(|arena, _| [taken, remaining].map(|object| arena.references(object).ok())),
            [Some(2), None],
        );
    hold_mapping_at(None);
    c.check("the unmap returns NotFound and releases the detached reference")
        .equals(
            (
                caller.proxy.finish(),
                with_objects(|arena, _| arena.references(taken).ok()),
            ),
            (Err(AxiomError::NotFound), Some(1)),
        );
    objects::release(&[taken]);
}

/// Asks through a third thread while both process waiters are parked and the
/// reaper has taken exactly the steps the test allowed.
fn direct_teardown(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let mut waiter = p.sibling();
    let mut watcher = p.sibling();
    let before = counts();
    let child = delegated::create(&mut p, REQUEST).expect("create");
    let handle = raw(child.process);
    let read = |p: &mut Proxy| {
        p.post(syscall::PROCESS_EXIT_INFO, [handle, PATH_B, 0, 0, 0]);
        assert!(turns_until(|| p.is_done()), "exit info makes progress");
        p.finish()
    };

    c.check("a created process has no exit record")
        .equals(read(&mut p), Err(AxiomError::Busy));
    waiter.post(syscall::WAIT, [handle, DATA, 0, 0, 0]);
    watcher.post(
        syscall::OBJECT_WAIT,
        wait_args(child.process, Conditions::SETTLED, FOREVER),
    );
    assert!(waits_in(waiter.slot, waits_for_process) && waits_in(watcher.slot, waits_for_process));
    p.post(syscall::PROCESS_END, [handle, 0, 0, 0, 0]);
    assert!(turns_until(|| p.is_done()), "ending needs no reaper");
    c.check("process_end returns during teardown")
        .equals(p.finish(), Ok(0));

    let id = delegated::behind(&p, child.process);
    let mut steps = 0;
    let mut every_step_busy = true;
    while !is_settled(id) && steps < MANY_STEPS {
        every_step_busy &=
            read(&mut p) == Err(AxiomError::Busy) && !waiter.is_done() && !watcher.is_done();
        reaper::run_one_step();
        steps += 1;
    }
    c.check("exit info remains busy and both waiters stay parked until settlement")
        .equals(
            (every_step_busy, steps > 0, is_settled(id)),
            (true, true, true),
        );

    let waited = waiter.finish();
    let watched = watcher.finish();
    let mut status = [0; ExitStatus::SIZE];
    p.read(DATA, &mut status);
    let killed = ExitStatus::decode(&status).map(|exit| exit.encode());
    let wanted = [2, 0, 0, 0, 0, 0, 0, 0, u8::MAX, 0, 0, 0, 0, 0, 0, 0];
    c.check("both waits see a created process end").equals(
        (
            waited,
            watched,
            killed,
            delegated::exit_info(&mut p, child.process),
        ),
        (
            Ok(0),
            holds(Conditions::SETTLED),
            Some(wanted),
            Ok(ExitInfo::Ended),
        ),
    );
    c.check("its frames return before the handles close")
        .equals(counts().frames_in_use, before.frames_in_use);
    c.check("ending it again preserves the record").equals(
        (
            delegated::end(&mut p, child.process),
            delegated::exit_info(&mut p, child.process),
        ),
        (Ok(0), Ok(ExitInfo::Ended)),
    );
}

fn explicit_ends(c: &mut Checks) {
    let (mut parent, _) = current(&[]);
    for cause in [Cause::Exit, Cause::LastThread, Cause::Fault] {
        for explicit in [Second::Before, Second::After] {
            explicit_end_order(&mut parent, c, (cause, explicit));
        }
    }

    let (mut p, _) = current(&[]);
    let owner = id(&p);
    let slot = p.slot();
    let own = process::grant_in(
        p.process(),
        Access::new(ObjectKind::Process, Rights::ADMIN),
        p.process(),
    )
    .expect("a handle to itself");
    p.post(syscall::PROCESS_END, [raw(own), 0, 0, 0, 0]);
    assert!(turns_until(|| has_stopped(slot)), "the thread stops");
    let admitted = with_objects(|arena, _| {
        process::with_admitted_handles(arena, owner, |_, handles| Ok(handles.free_slots()))
    });
    c.check("the ended process refuses table effects from an unmarked thread")
        .equals(admitted, Err(AxiomError::NotFound));
    c.check("a process that ends itself executes no next instruction")
        .equals((p.is_done(), p.end()), (false, UserReturn::Ended));
}

fn explicit_end_order(parent: &mut Proxy, c: &mut Checks, (cause, explicit): (Cause, Second)) {
    let (mut child, _) = current(&[]);
    let to_child = process::grant_in(
        parent.process(),
        Access::new(ObjectKind::Process, Rights::READ | Rights::ADMIN),
        child.process(),
    )
    .expect("an external process handle");
    let request_end = |p: &mut Proxy| {
        p.post(syscall::PROCESS_END, [raw(to_child), 0, 0, 0, 0]);
        assert!(
            turns_until(|| p.is_done()),
            "process_end takes no reaper turn"
        );
        assert_eq!(p.finish(), Ok(0));
    };

    if matches!(explicit, Second::Before) {
        request_end(parent);
        post_cause(&mut child, cause);
    } else {
        post_cause(&mut child, cause);
        assert!(
            turns_until(|| has_stopped(child.slot())),
            "the natural cause holds first"
        );
        if matches!(cause, Cause::LastThread) {
            // A stopped thread can still be claimed. Let the reaper take it before
            // asking for another exit, then leave the other teardown steps pending.
            let child_id = id(&child);
            let recorded = turns_until(|| {
                reaper::run_one_step();
                with_objects(|arena, _| {
                    let child = arena.get(child_id).expect("child");
                    child.as_process().expect("process").state
                        == ProcessState::Finished(UserReturn::Exited(0))
                })
            });
            assert!(recorded, "the reaper records the natural reason");
        }
        request_end(parent);
    }

    child.end();
    let record = delegated::exit_info(parent, to_child);
    let kept = match (explicit, cause) {
        (Second::Before, _) => record == Ok(ExitInfo::Ended),
        (Second::After, Cause::Exit) => record == Ok(ExitInfo::Exited(ENDED)),
        (Second::After, Cause::LastThread) => record == Ok(ExitInfo::Exited(0)),
        (Second::After, Cause::Fault) => matches!(
            record,
            Ok(ExitInfo::Faulted(ExitFault {
                address: Some(HOLE),
                class: 1,
                cause: 1,
                access: 1,
                ..
            }))
        ),
    };
    c.check("explicit end preserves whichever process reason came first")
        .equals((kept, record.err()), (true, None));
    parent.close(to_child).expect("release process handle");
}

fn outlives_handles(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    for flags in [0, OUTLIVE_HANDLES] {
        let request = ProcessRequest { flags, ..REQUEST };
        let child = delegated::create(&mut p, request).expect("create");
        let id = delegated::behind(&p, child.process);
        let entry = delegated::prepare(&p, child, (Program::Sleeper, [1 << 30, 0]));
        let thread = delegated::thread_create(&mut p, child.process, 0).expect("create a thread");
        let slot = p.slot_behind(thread);
        delegated::thread_start(&mut p, thread, entry).expect("start");
        assert!(
            waits_in(slot, |block| matches!(block, Block::Until(_))),
            "the child parks"
        );

        skip_turns(Some(id));
        p.post(syscall::CLOSE, [raw(child.process), 0, 0, 0, 0]);
        let outlives = flags != 0;
        if outlives {
            assert!(
                turns_until(|| p.is_done()),
                "close returns while the child lives"
            );
        } else {
            assert!(
                waits_in(p.slot(), waits_for_process),
                "close waits while the child is going away"
            );
        }
        c.check("only a running child with the flag outlives its handle")
            .equals((p.is_done(), process::is_live(id)), (outlives, true));

        skip_turns(None);
        p.finish().expect("close");
        if outlives {
            assert!(
                waits_in(slot, |block| matches!(block, Block::Until(_))),
                "close did not mark the child"
            );
            exit_beside(id, ENDED);
            assert!(
                settles(|| !process::is_live(id)),
                "the child ends and leaves"
            );
        } else {
            assert!(
                !process::is_live(id),
                "close returns after the process goes"
            );
        }
        p.close(thread).expect("close thread");
        p.close(child.address_space).expect("close address space");
    }
    let child = delegated::create(
        &mut p,
        ProcessRequest {
            flags: OUTLIVE_HANDLES,
            ..REQUEST
        },
    )
    .expect("created child");
    let id = delegated::behind(&p, child.process);
    p.close(child.process).expect("close");
    c.check("a flagged child that never started still ends at last close")
        .equals(process::is_live(id), false);
}

fn stopped_creator(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let output = DATA + user::PAGE_SIZE;
    p.write(PATH_A, &REQUEST.encode());
    p.space().change(output, PageChange::Leave);
    p.post(syscall::PROCESS_CREATE, [PATH_A, output, 0, 0, 0]);
    assert!(
        turns_until(|| is_waiting(p.slot())),
        "the creator is waiting for its output page"
    );
    exit_beside(id(&p), ENDED);
    c.check("an ending creator gives back the unpublished process")
        .equals(p.end(), UserReturn::Exited(ENDED));
}

static BOUNDS_PROBE_ROOT: AtomicU64 = AtomicU64::new(0);
static OUTSIDE_LEAF_LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// Counts page walks for requests that the caller's bounds should reject first.
pub(crate) fn observe_user_leaf(address: UserAddress) {
    if BOUNDS_PROBE_ROOT.load(Relaxed) == address.root
        && !(USER_LIMITS.start()..USER_LIMITS.end()).contains(&address.virt)
    {
        OUTSIDE_LEAF_LOOKUPS.fetch_add(1, Relaxed);
    }
}

fn wide_process(c: &mut Checks) {
    const CODE: u64 = 1 << 44;
    const MAILBOX: u64 = 1 << 45;
    const DATA: u64 = MAILBOX + 256;
    const END: u64 = (1 << 46) - PAGE;

    let (mut parent, _) = current(&[]);
    let mut process =
        process::EmptyProcess::with_limits(REQUEST, USER_LIMITS).expect("wide process");
    let parent_id = id(&parent);
    let created = with_objects(|arena, _| {
        process::with_handles(arena, parent_id, |arena, handles| {
            process::EmptyProcess::ensure_room(arena, handles)?;
            Ok::<_, AxiomError>(process.publish((arena, handles), None))
        })
    })
    .expect("publish the wide process");

    let space = delegated::behind(&parent, created.address_space);
    let child = delegated::behind(&parent, created.process);
    let console = objects::boot_handles().expect("boot handles").console;
    let console = with_objects(|arena, kernel| {
        let console = kernel.resolve(console)?.2;
        process::with_handles(arena, child, |arena, handles| {
            let handle =
                handles.insert(Access::new(ObjectKind::Console, Rights::WRITE), console)?;
            arena.retain(console).expect("console reference");
            Ok::<_, AxiomError>(raw(handle))
        })
    })
    .expect("give the wide process a console");
    let root = with_objects(|arena, _| {
        arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("live")
            .root()
    });
    let mut image = memory::Pages::new(1).expect("code frame");
    image.write(0, programs::image()).expect("embedded code");
    address_space::map_new_object(space, CODE, Permissions::READ_EXECUTE, image)
        .expect("high code");
    for address in [MAILBOX, END - PAGE] {
        let pages = memory::Pages::new(1).expect("one page");
        address_space::map_new_object(space, address, Permissions::READ_WRITE, pages)
            .expect("high data");
    }
    let thread = delegated::thread_create(&mut parent, created.process, 0).expect("thread");
    let start = ThreadStart {
        entry: CODE + programs::offset(Program::Proxy),
        stack: END,
        args: [MAILBOX, 0],
        ..ThreadStart::default()
    };
    for (name, record) in [
        (
            "the entry cannot be the wide exclusive end",
            ThreadStart {
                entry: END,
                ..start
            },
        ),
        (
            "the stack cannot go above the wide exclusive end",
            ThreadStart {
                stack: END + 16,
                ..start
            },
        ),
    ] {
        let before = resources();
        c.check(name).equals(
            (
                delegated::thread_start(&mut parent, thread, record),
                resources(),
            ),
            (Err(AxiomError::InvalidArgument), before),
        );
    }
    c.check("thread start accepts code and stack outside the native window")
        .equals(delegated::thread_start(&mut parent, thread, start), Ok(0));

    let assert_running = || {
        let state = with_objects(|arena, _| {
            arena
                .get(child)
                .expect("child")
                .as_process()
                .expect("a process")
                .state
        });
        assert!(
            matches!(state, ProcessState::Running),
            "the wide process stopped before answering: {state:?}"
        );
    };
    let mut caller = Caller::in_space(root, MAILBOX);
    let mut call = |number, args| {
        assert_running();
        caller.post(number, args);
        while !caller.is_done() {
            turn();
            assert_running();
        }
        caller.result()
    };
    let self_space = call(syscall::ADDRESS_SPACE_SELF, [0; 5]).expect("wide thread ran");
    c.check("the high thread can copy a result to its own high address")
        .equals(
            call(syscall::ADDRESS_SPACE_INFO, [self_space, DATA, 0, 0, 0]),
            Ok(0),
        );
    let mut bytes = [0; AddressSpaceInfo::SIZE];
    memory::peek_user(UserAddress { root, virt: DATA }, &mut bytes).expect("range record");
    let info = AddressSpaceInfo::decode(&bytes);
    c.check("the high thread reads its own wide limits").equals(
        (info.lowest, info.end, info.mapped),
        (0x1_0000, END, 3 * PAGE),
    );
    c.check("an atomic wait can read a word above the native window")
        .equals(
            call(syscall::ATOMIC_WAIT, [DATA, u64::from(u32::MAX), 0, 0, 0]),
            Ok(abi::atomic::CHANGED),
        );
    c.check("both forms of atomic wake work above the native window")
        .equals(
            (
                call(syscall::ATOMIC_WAKE, [DATA, 1, 0, 0, 0]),
                call(
                    syscall::ATOMIC_WAKE,
                    [DATA, 1, u64::from(abi::atomic::PRIVATE), 0, 0],
                ),
            ),
            (Ok(0), Ok(0)),
        );

    OUTSIDE_LEAF_LOOKUPS.store(0, Relaxed);
    BOUNDS_PROBE_ROOT.store(root, Relaxed);
    let before = resources();
    for (address, length, expected) in [
        (0x1_0000 - 1, 0, Err(AxiomError::InvalidArgument)),
        (0x1_0000 - 1, 1, Err(AxiomError::InvalidArgument)),
        (END, 0, Ok(0)),
        (END, 1, Err(AxiomError::InvalidArgument)),
        (END + 1, 0, Err(AxiomError::InvalidArgument)),
    ] {
        c.check("a wide buffer uses its own bounds, including an empty buffer")
            .equals(
                (
                    call(syscall::WRITE, [console, address, length, 0, 0]),
                    resources(),
                ),
                (expected, before.clone()),
            );
    }
    for address in [0x1_0000 - 4, END] {
        let private = u64::from(abi::atomic::PRIVATE);
        let results = [
            call(syscall::ATOMIC_WAIT, [address, 0, 0, 0, 0]),
            call(syscall::ATOMIC_WAIT, [address, 0, private, 0, 0]),
            call(syscall::ATOMIC_WAKE, [address, 1, 0, 0, 0]),
            call(syscall::ATOMIC_WAKE, [address, 1, private, 0, 0]),
        ];
        c.check("wait and both wake scopes refuse words outside the wide limits")
            .equals(
                (results, resources()),
                ([Err(AxiomError::InvalidArgument); 4], before.clone()),
            );
    }
    c.check("out-of-range buffer and word checks never reach the page walker")
        .equals(OUTSIDE_LEAF_LOOKUPS.load(Relaxed), 0);
    BOUNDS_PROBE_ROOT.store(0, Relaxed);

    let before = resources();
    c.check("the thread pointer can be high and must stay below the wide limit")
        .equals(
            (
                call(THREAD_SET_POINTER, [DATA, 0, 0, 0, 0]),
                call(THREAD_SET_POINTER, [END, 0, 0, 0, 0]),
                resources(),
            ),
            (Ok(0), Err(AxiomError::InvalidArgument), before),
        );

    parent.close(thread).expect("close running thread handle");
    delegated::end(&mut parent, created.process).expect("end the wide process");
    assert!(settles(|| is_settled(child)), "the wide process settles");
    c.check("settlement detaches the wide root while its handle still exists")
        .equals(
            (
                delegated::exit_info(&mut parent, created.process),
                memory::user_frame(root, CODE),
            ),
            (Ok(ExitInfo::Ended), None),
        );
    parent
        .close(created.address_space)
        .expect("close wide address-space handle");
    parent
        .close(created.process)
        .expect("close wide process handle");
}
