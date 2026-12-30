//! `test-threads`: programs with several threads (ADR 0059).
//!
//! One proxy has threads that make calls beside each other. The kernel test
//! waits for a state before it goes on, so no check depends on how far a thread
//! gets in one turn.
//!
//! - **Starts:** the registers, the flags, the stack, and the thread pointer of
//!   a new thread.
//! - **Ends:** the first thread leaves before the others, one of three faults,
//!   `exit` ends threads in every kind of wait, and the end is reported after
//!   the last one has stopped.
//! - **In turn:** 200 threads without a handle, started and only created.
//! - **Created threads:** the last handle stops one, and no other handle does.
//! - **Waits:** several threads wait for one, and each gets the record.
//! - **Thread pointer:** each thread keeps its own across switches, and sees a
//!   new one directly after the call.
//! - **Beside each other:** see [`threads_beside`](super::threads_beside).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{CallRequest, FOREVER, WaitCondition};
use abi::memory::MapRequest;
use abi::thread::ThreadExit;
use abi::{AxiomError, Handle, Rights, syscall, user, version};

use crate::arch::paging::PageChange;
use crate::arch::testing::programs::Program;
use crate::arch::user::ThreadStart;
use crate::process::usermode::kernel_stacks_in_use;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadEnd, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, TimedCall, deadline_in};
use crate::tests::hooks::{
    has_stopped, hold_changes, registrations, release_changes, resources, settles, turns_until,
    waits_in, warm_up,
};
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, read_write};
use crate::tests::msg::{self, pair};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, Sibling, raw, start_of};
use crate::tests::{threads_beside, to_usize};
use crate::{objects, objects::address_space::CHANGE_GROUP};

const READ: Rights = Rights::READ;
/// Threads that come and go one after another.
const IN_TURN: u64 = 200;
/// How often each thread is switched in while it compares its thread pointer.
const SWITCHES: u64 = 50;
/// The third page of data.
const PAGE_3: u64 = DATA + 2 * user::PAGE_SIZE;

pub(super) fn run() {
    let mut c = Checks::new("threads");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        ("a start leaves nothing", start_state as fn(&mut Checks)),
        ("nor do threads that leave", first_leaves),
        ("nor does a fault", one_of_three_faults),
        ("nor does exit beside a created thread", exit_beside_created),
        ("nor does exit beside waits", exit_beside_waits),
        ("nor do slow ends", slow_ends),
        ("nor do threads in turn", in_turn),
        ("nor do created threads", created_threads),
        ("nor do waits for a thread", waits_for_threads),
        ("nor do deadlines", deadlines),
        ("nor do thread pointers", thread_pointers),
        ("nor do changes", threads_beside::changes),
        (
            "nor do changes that repeat",
            threads_beside::repeated_changes,
        ),
        (
            "nor do outputs in a changing range",
            threads_beside::changing_outputs,
        ),
        ("nor do changes of one range", threads_beside::one_range),
        ("nor do new objects", threads_beside::new_objects),
        ("nor do waits at one endpoint", threads_beside::one_endpoint),
        (
            "nor do handles that are closed",
            threads_beside::closed_handles,
        ),
        ("nor do files, children, and input", threads_beside::shared),
        ("nor do spawns beside the end", threads_beside::spawns),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// A program that can make every call.
pub(super) fn current() -> Proxy {
    Proxy::for_version(version::CURRENT, &[]).0
}

pub(super) fn handle(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("a 32-bit handle"))
}

/// The arguments of a `thread_wait` that stores its record at `output`.
pub(super) fn wait_args(thread: Handle, (deadline, output): (u64, u64)) -> [u64; 5] {
    [raw(thread), deadline, output, 0, 0]
}

/// The record that a `thread_wait` stored.
pub(super) fn end_at(p: &Proxy, output: u64) -> Option<ThreadExit> {
    let mut record = [0; ThreadExit::SIZE];
    p.read(output, &mut record);
    ThreadExit::decode(&record)
}

/// Creates a thread and starts it.
pub(super) fn start(p: &mut Proxy, start: &ThreadStart) -> Handle {
    let thread = p.create_thread().expect("thread_create");
    let args = p.start_args(thread, start);
    p.call(syscall::THREAD_START, args).expect("thread_start");
    thread
}

pub(super) fn waits_for_thread(block: Block) -> bool {
    matches!(block, Block::Thread { .. })
}

/// Whether the process of `p` goes on.
fn is_running(p: &Proxy) -> bool {
    process::try_wait(p.process()) == Ok(None)
}

fn start_state(c: &mut Checks) {
    const RECORD: u64 = DATA + 1024;
    const WORD: u64 = DATA + 2048;

    let mut p = current();
    p.write(WORD, &7_u64.to_le_bytes());
    let entry = ThreadStart {
        stack: PAGE_3,
        thread_pointer: WORD,
        ..start_of(Program::Arrive, [RECORD, u64::MAX])
    };
    let thread = start(&mut p, &entry);
    let waited = p.call(syscall::THREAD_WAIT, wait_args(thread, (FOREVER, DATA)));
    let mut found = [0; 40];
    p.read(RECORD, &mut found);
    let (words, _) = found.as_chunks::<8>();
    c.check("a thread starts with its arguments, its stack, and its thread pointer")
        .equals(
            words
                .iter()
                .map(|&word| u64::from_le_bytes(word))
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![u64::MAX, PAGE_3, 0x202, 0, 7],
        );
    c.check("and leaves with its code").equals(
        (waited, end_at(&p, DATA)),
        (Ok(0), Some(ThreadExit::Exited(0))),
    );

    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let info = |p: &mut Proxy, thread| {
        p.call(syscall::HANDLE_INFO, [raw(thread), DATA, 0, 0, 0])
            .expect("handle_info");
        let mut record = [0; 16];
        p.read(DATA, &mut record);
        record
    };
    let mut expected = [0; 8];
    if let Some((kind, rights)) = expected.split_at_mut_checked(4) {
        kind.copy_from_slice(&(abi::ObjectKind::Thread as u32).to_le_bytes());
        rights.copy_from_slice(&u32::from(abi::thread::RIGHTS.bits()).to_le_bytes());
    }
    let (first, second) = (info(&mut p, own), info(&mut p, thread));
    c.check("thread_self and thread_create give the same rights")
        .equals(
            (first.first_chunk(), second.first_chunk()),
            (Some(&expected), Some(&expected)),
        );
    c.check("and each thread has a label of its own")
        .equals(first == second, false);
}

/// The first thread has no special role.
fn first_leaves(c: &mut Checks) {
    let mut p = current();
    let mut sibling = p.sibling();
    let first = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let slots = kernel_stacks_in_use();
    sibling.post(syscall::THREAD_WAIT, wait_args(first, (FOREVER, DATA)));
    assert!(
        waits_in(sibling.slot, waits_for_thread),
        "thread_wait waits"
    );

    p.post(syscall::THREAD_EXIT, [5, 0, 0, 0, 0]);
    let waited = sibling.finish();
    c.check("a thread that waits for the first one gets its end")
        .equals(
            (waited, end_at(&p, DATA)),
            (Ok(0), Some(ThreadExit::Exited(5))),
        );
    c.check("the process goes on without it, and its slot is free")
        .equals((is_running(&p), kernel_stacks_in_use()), (true, slots - 1));
    let closed = sibling.call(syscall::CLOSE, [raw(first), 0, 0, 0, 0]);
    c.check("the handle to it still closes")
        .equals(closed, Ok(0));

    sibling.post(syscall::THREAD_EXIT, [7, 0, 0, 0, 0]);
    c.check("the last thread that leaves ends the process with code 0")
        .equals(p.end(), UserReturn::Exited(0));
}

fn one_of_three_faults(c: &mut Checks) {
    const HOLE: u64 = user::WINDOW_START;

    let mut p = current();
    let mut waiting = p.sibling();
    let mut faulting = p.sibling();
    waiting.post(
        syscall::THREAD_WAIT,
        wait_args(faulting.thread, (FOREVER, DATA)),
    );
    assert!(
        waits_in(waiting.slot, waits_for_thread),
        "thread_wait waits"
    );
    p.post(syscall::SLEEP, [1 << 20, 0, 0, 0, 0]);
    let first = p.slot();
    assert!(
        waits_in(first, |block| matches!(block, Block::Until(_))),
        "sleep waits"
    );

    faulting.read_around(0, HOLE);
    faulting.post(syscall::TICKS, [0; 5]);
    let end = p.end();
    let is_fault = matches!(end, UserReturn::Fault(fault) if fault.address == Some(HOLE));
    c.check("a fault of one of three threads ends the process")
        .equals(is_fault, true);
    c.check("after all of them have stopped").equals(
        [first, waiting.slot, faulting.slot].map(scheduler::state),
        [ThreadState::Free; 3],
    );
    c.check("and the records say which one it was").equals(
        [faulting.thread, waiting.thread].map(|thread| end_of(&p, thread)),
        [ThreadEnd::Faulted, ThreadEnd::WithProcess],
    );
}

/// How a thread of the ended process `p` stopped.
fn end_of(p: &Proxy, thread: Handle) -> ThreadEnd {
    process::end_behind(p.process(), thread)
        .expect("a thread")
        .expect("it has stopped")
}

fn exit_beside_created(c: &mut Checks) {
    let mut p = current();
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let mut sibling = p.sibling();
    let before = kernel_stacks_in_use();
    let created = p.create_thread().expect("thread_create");
    let with_created = kernel_stacks_in_use();
    sibling.post(syscall::THREAD_WAIT, wait_args(created, (FOREVER, DATA)));
    assert!(
        waits_in(sibling.slot, waits_for_thread),
        "thread_wait waits"
    );

    p.post(syscall::EXIT, [9, 0, 0, 0, 0]);
    c.check("exit beside a created thread for which another one waits ends all")
        .equals(p.end(), UserReturn::Exited(9));
    c.check("and frees the slot of the created one too").equals(
        (with_created, kernel_stacks_in_use(), registrations()),
        (before + 1, before - 2, 0),
    );
    c.check("whose record says that it ended with its process")
        .equals(
            [own, created, sibling.thread].map(|thread| end_of(&p, thread)),
            [
                ThreadEnd::Exited(9),
                ThreadEnd::WithProcess,
                ThreadEnd::WithProcess,
            ],
        );
}

/// A call that waits: its number, its arguments, and what it is blocked for.
type WaitingCall = (u64, [u64; 5], fn(Block) -> bool);

/// `exit` ends a process that has a thread in every kind of wait.
fn exit_beside_waits(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let copy = Rights::DUPLICATE | Rights::TRANSFER;
    let (mut p, grants) = Proxy::for_version(
        version::CURRENT,
        &[
            (boot.console, READ | Rights::WRITE | copy),
            (boot.root, READ | copy),
        ],
    );
    let [console, root] = *grants else {
        panic!("two handles");
    };
    let file = p
        .open(root, "bin/sh", u64::from(READ.bits()))
        .expect("open");
    // It waits for input that never comes.
    let shell = [(console, READ | Rights::WRITE), (root, READ)];
    let child = p.spawn(file, &shell, b"").expect("spawn");
    p.close(file).expect("close");
    let created = p.create_thread().expect("thread_create");
    let own = handle(p.call(syscall::THREAD_SELF, [0; 5]).expect("thread_self"));
    let (near, _far) = pair(&mut p, 64, 0);
    let (_, old) = p.channel().expect("channel");
    let absent = PAGE_3;
    p.space().change(absent, PageChange::Leave);

    let record = CallRequest {
        request_bytes: DATA,
        reply_bytes: DATA + 64,
        info: DATA + 128,
        request_length: 2,
        reply_capacity: 2,
        ..CallRequest::default()
    };
    p.write(PATH_B, &record.encode());
    p.write(PATH_A + 256, &raw(old).to_le_bytes());
    let calls: [WaitingCall; 9] = [
        (syscall::RANDOM, [absent, 8, 0, 0, 0], |block| {
            block == Block::Page
        }),
        (syscall::RECEIVE, Proxy::receive_args(old, 8, 0), is_message),
        (
            syscall::WAIT_ANY,
            [PATH_A + 256, 1, 1 << 20, 0, 0],
            is_message,
        ),
        (
            syscall::CHANNEL_WAIT,
            msg::wait_args(&mut p, near, WaitCondition::Receive, FOREVER),
            is_message,
        ),
        (
            syscall::CHANNEL_CALL,
            [raw(near), PATH_B, FOREVER, 0, 0],
            is_message,
        ),
        (syscall::SLEEP, [1 << 20, 0, 0, 0, 0], |block| {
            matches!(block, Block::Until(_))
        }),
        (syscall::WAIT, [raw(child), DATA, 0, 0, 0], |block| {
            block == Block::Process
        }),
        (
            syscall::THREAD_WAIT,
            wait_args(created, (FOREVER, DATA)),
            waits_for_thread,
        ),
        (
            syscall::THREAD_WAIT,
            wait_args(own, (FOREVER, DATA)),
            waits_for_thread,
        ),
    ];
    let mut parked = 0;
    let mut siblings = alloc::vec::Vec::new();
    for (number, args, is_wait) in calls {
        let mut sibling = p.sibling();
        // A live thread needs no handle.
        p.close(sibling.thread).expect("close");
        sibling.post(number, args);
        parked += usize::from(waits_in(sibling.slot, is_wait));
        siblings.push(sibling);
    }
    let mut reader = p.sibling();
    reader.post(syscall::READ, [raw(console), DATA, 8, 0, 0]);
    parked += usize::from(waits_in(reader.slot, |block| block == Block::Input));
    c.check("a thread waits in every kind of wait")
        .equals(parked, siblings.len() + 1);
    let found = registrations();
    c.check("each at its objects").equals(found, 8);

    p.post(syscall::EXIT, [9, 0, 0, 0, 0]);
    let end = p.end();
    let slots = siblings.iter().map(|sibling: &Sibling| sibling.slot);
    let has_left = slots
        .chain([reader.slot])
        .all(|slot| scheduler::state(slot) == ThreadState::Free);
    c.check("exit ends all of them, and no registration stays")
        .equals(
            (end, has_left, registrations()),
            (UserReturn::Exited(9), true, 0),
        );
}

fn is_message(block: Block) -> bool {
    matches!(block, Block::Message { .. })
}

/// A thread that cannot stop at once, because it is in a change of a mapping.
fn slow_ends(c: &mut Checks) {
    let posts: [(&str, u64, bool); 2] = [
        ("exit", syscall::EXIT, false),
        ("thread_exit", syscall::THREAD_EXIT, true),
    ];
    for (name, number, goes_on) in posts {
        let size = 3 * CHANGE_GROUP * PAGE;
        let (mut p, _) = Client::new(&[]);
        let mut sibling = p.proxy.sibling();
        let object = p.create(size, ALL).expect("create");
        let (map, args) = p.map_args(MapRequest {
            address: FREE,
            ..read_write(object, size)
        });
        let first = p.proxy.slot();
        hold_changes();
        sibling.post(map, args);
        let space = p.hooks();
        assert!(turns_until(|| space.is_changing(FREE)), "a map has begun");

        p.proxy.post(number, [3, 0, 0, 0, 0]);
        let stops = settles(|| scheduler::state(first) == ThreadState::Free);
        c.check(&alloc::format!(
            "a process does not end by {name} before its last thread has stopped"
        ))
        .equals(
            (stops, is_running(&p.proxy), has_stopped(sibling.slot)),
            (true, true, false),
        );
        release_changes();
        if goes_on {
            c.check("the thread that is left finishes its call")
                .equals(sibling.finish(), Ok(FREE));
            sibling.post(syscall::EXIT, [4, 0, 0, 0, 0]);
            c.check("and its code of exit counts")
                .equals(p.proxy.end(), UserReturn::Exited(4));
        } else {
            c.check("the end has the code of exit")
                .equals(p.proxy.end(), UserReturn::Exited(3));
        }
    }
}

fn in_turn(c: &mut Checks) {
    let mut p = current();
    let mut last = p.sibling();
    let slots = kernel_stacks_in_use();
    let before = resources();
    let mut good = 0;
    for code in 0..IN_TURN {
        let probe = start_of(Program::Probe, [syscall::THREAD_EXIT, code]);
        let thread = start(&mut p, &probe);
        p.close(thread).expect("close");
        good += u64::from(settles(|| kernel_stacks_in_use() == slots));
    }
    c.check("200 threads in turn without a handle leave nothing")
        .equals((good, resources()), (IN_TURN, before.clone()));

    let mut good = 0;
    for _ in 0..IN_TURN {
        let thread = p.create_thread().expect("thread_create");
        p.close(thread).expect("close");
        good += u64::from(kernel_stacks_in_use() == slots);
    }
    c.check("nor do 200 that nobody starts, and close frees each of them at once")
        .equals((good, resources()), (IN_TURN, before));

    // The process still ends with its last thread.
    p.post(syscall::THREAD_EXIT, [0; 5]);
    let alone = settles(|| kernel_stacks_in_use() == slots - 1);
    let goes_on = is_running(&p);
    last.post(syscall::THREAD_EXIT, [0; 5]);
    c.check("the process ends with its own last thread").equals(
        (alone, goes_on, p.end()),
        (true, true, UserReturn::Exited(0)),
    );
}

fn created_threads(c: &mut Checks) {
    let mut p = current();
    let slots = kernel_stacks_in_use();
    let first = p.create_thread().expect("thread_create");
    let second = p.duplicate(first, READ).expect("duplicate");
    p.close(first).expect("close");
    let kept = kernel_stacks_in_use();
    p.close(second).expect("close");
    c.check("a created thread stops with its last handle, whatever its rights")
        .equals((kept, kernel_stacks_in_use()), (slots + 1, slots));

    // The other handle is in the table, so the waiting one stays good.
    let created = p.create_thread().expect("thread_create");
    let waited = p.duplicate(created, READ).expect("duplicate");
    let mut sibling = p.sibling();
    sibling.post(syscall::THREAD_WAIT, wait_args(waited, (FOREVER, DATA)));
    assert!(
        waits_in(sibling.slot, waits_for_thread),
        "thread_wait waits"
    );
    p.close(created).expect("close");
    let still = waits_in(sibling.slot, waits_for_thread);
    c.check("a thread can wait for a created one that a handle still names")
        .equals((still, sibling.is_done()), (true, false));

    // A started one runs on without any handle.
    let own = p.sibling();
    p.close(own.thread).expect("close");
    let mut own = own;
    c.check("a started thread runs on after its last handle is closed")
        .equals(own.call(syscall::CLOSE, [raw(waited), 0, 0, 0, 0]), Ok(0));
    c.check("the close of the last handle ends a wait with it")
        .equals(sibling.finish(), Err(AxiomError::InvalidHandle));
}

fn waits_for_threads(c: &mut Checks) {
    const OUTPUTS: [u64; 3] = [DATA, DATA + 64, DATA + 128];

    let mut p = current();
    let mut target = p.sibling();
    let [first, second, third] = OUTPUTS;
    c.check("a deadline of 0 for a live thread returns at once")
        .equals(
            p.call(syscall::THREAD_WAIT, wait_args(target.thread, (0, first))),
            Err(AxiomError::TimedOut),
        );
    p.post(
        syscall::THREAD_WAIT,
        wait_args(target.thread, (deadline_in(FAR), first)),
    );
    let slot = p.slot();
    assert!(waits_in(slot, waits_for_thread), "thread_wait waits");
    let ThreadState::Blocked(Block::Thread { deadline }) = scheduler::state(slot) else {
        panic!("the wait has a deadline");
    };
    clock::advance_to(deadline);
    c.check("a longer one ends at its deadline")
        .equals(p.finish(), Err(AxiomError::TimedOut));

    let mut others = [p.sibling(), p.sibling()];
    for (sibling, output) in others.iter_mut().zip([second, third]) {
        sibling.post(
            syscall::THREAD_WAIT,
            wait_args(target.thread, (FOREVER, output)),
        );
        assert!(
            waits_in(sibling.slot, waits_for_thread),
            "thread_wait waits"
        );
    }
    let code = u64::MAX - 1;
    target.post(syscall::THREAD_EXIT, [code, 0, 0, 0, 0]);
    let results = others.each_mut().map(Sibling::finish);
    let end = Some(ThreadExit::Exited(code));
    c.check("two threads that wait for a third one both get its end")
        .equals(
            (results, [second, third].map(|output| end_at(&p, output))),
            ([Ok(0); 2], [end; 2]),
        );
    c.check("a later wait gets it too, also with a deadline of 0")
        .equals(
            (
                p.call(syscall::THREAD_WAIT, wait_args(target.thread, (0, first))),
                end_at(&p, first),
            ),
            (Ok(0), end),
        );
    // The deadline passes while the output is absent.
    let space = p.space();
    space.change(PAGE_3, PageChange::Leave);
    p.post(
        syscall::THREAD_WAIT,
        wait_args(target.thread, (deadline_in(FAR), PAGE_3)),
    );
    let is_absent = |block| matches!(block, Block::PageUntil(_));
    assert!(waits_in(slot, is_absent), "it waits for the page");
    let ThreadState::Blocked(Block::PageUntil(deadline)) = scheduler::state(slot) else {
        panic!("the wait has a deadline");
    };
    clock::advance_to(deadline);
    space.change(PAGE_3, PageChange::Arrive);
    c.check("nor does a deadline take the end of a stopped thread away")
        .equals((p.finish(), end_at(&p, PAGE_3)), (Ok(0), end));
}

/// Every kind of deadline of a wait for a thread that goes on.
fn deadlines(c: &mut Checks) {
    let mut p = current();
    let mut target = p.sibling();

    TimedCall {
        caller: &mut p,
        number: syscall::THREAD_WAIT,
        args: wait_args(target.thread, (0, DATA)),
        deadline: 1,
        late: AxiomError::TimedOut,
        undo: &mut || {},
    }
    .check(c);
    target.post(syscall::THREAD_EXIT, [7, 0, 0, 0, 0]);
    c.check("the end of the thread still ends the wait").equals(
        (p.finish(), end_at(&p, DATA)),
        (Ok(0), Some(ThreadExit::Exited(7))),
    );
}

/// Words of the record that [`Program::Pointer`] uses.
struct PointerRecord([u64; 8]);

impl PointerRecord {
    const SIZE: u64 = 64;

    fn read(p: &Proxy, own: u64) -> Self {
        let mut bytes = [0; 64];
        p.read(own, &mut bytes);
        let mut words = [0; 8];
        for (word, &chunk) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(chunk);
        }
        Self(words)
    }

    /// Writes one whose thread has to go from the pointer `own` to `next`.
    fn write(p: &mut Proxy, (own, next): (u64, u64), yields: u64) {
        let words = [own, 0, yields, next, 0, 0, 0, 0];
        p.write(own, words.map(u64::to_le_bytes).as_flattened());
    }

    fn rounds(&self) -> u64 {
        let Self([_, rounds, ..]) = self;
        *rounds
    }

    /// What the thread found after the call, a yield, and a refused call, and
    /// the status of that one.
    fn found(&self) -> [u64; 4] {
        let Self([_, _, _, _, found @ ..]) = self;
        *found
    }
}

/// Three threads of one process, and one of another process, each with values of
/// its own. One never yields.
fn thread_pointers(c: &mut Checks) {
    const END: u64 = DATA + user::PAGE_SIZE;
    const OWN: u64 = DATA;
    const NEXT: u64 = DATA + 2048;

    let mut programs = [(current(), 0..3_u64), (current(), 3..4)];
    let mut threads = alloc::vec::Vec::new();
    for (index, (p, numbers)) in programs.iter_mut().enumerate() {
        for number in numbers.clone() {
            let own = OWN + number * PointerRecord::SIZE;
            let next = NEXT + number * 8;
            p.write(next, &(100 + number).to_le_bytes());
            PointerRecord::write(p, (own, next), u64::from(number != 0));
            let entry = ThreadStart {
                thread_pointer: own,
                ..start_of(Program::Pointer, [own, END])
            };
            let thread = start(p, &entry);
            let slot = p.slot_behind(thread);
            threads.push((index, thread, slot, own, number));
        }
    }

    let begin = threads.iter().map(|thread| scheduler::switch_ins(thread.2));
    let begin: alloc::vec::Vec<_> = begin.collect();
    let have_switched = settles(|| {
        threads
            .iter()
            .zip(&begin)
            .all(|(thread, begin)| scheduler::switch_ins(thread.2) >= begin + SWITCHES)
    });
    let proxy = |index: usize| programs.get(index).map(|(p, _)| p).expect("a program");
    let compared = threads
        .iter()
        .all(|&(index, _, _, own, _)| PointerRecord::read(proxy(index), own).rounds() > 0);
    c.check("four threads are switched in 50 times each beside each other")
        .equals((have_switched, compared), (true, true));

    for (p, _) in &mut programs {
        p.write(END, &1_u64.to_le_bytes());
    }
    let refused = u64::from(AxiomError::InvalidArgument.code());
    let mut good = 0;
    for &(index, thread, _, own, number) in &threads {
        let (p, _) = programs.get_mut(index).expect("a program");
        let args = wait_args(thread, (FOREVER, PAGE_3));
        p.call(syscall::THREAD_WAIT, args).expect("thread_wait");
        assert_eq!(
            end_at(p, PAGE_3),
            Some(ThreadExit::Exited(0)),
            "thread {number} of program {index} keeps its pointer"
        );
        let found = PointerRecord::read(p, own).found();
        let new = 100 + number;
        assert_eq!(found, [new, new, new, refused], "thread {number}");
        good += 1;
    }
    c.check("each keeps its own thread pointer").equals(good, 4);
    c.pass("and sees a new one directly after the call, and after a switch");
    c.pass("a refused value changes nothing");
    assert_eq!(to_usize(PointerRecord::SIZE), size_of::<PointerRecord>());
}
