//! `test-last-close`: what is gone when the `close` of the last handle to a
//! process returns (O7, ADR 0059).
//!
//! The kernel test looks at the kernel in the same turn in which the call has
//! returned, before the reaper gets another one.
//!
//! - **Repeats:** a 1.0 parent closes a shell that runs a second shell, and
//!   starts two others at once, 50 times, with every other thread slot in use.
//! - **Links:** processes that drop each other, or themselves, are freed. A
//!   closer that ends before or during its wait loses no link. A process that is
//!   still going away keeps the one that dropped it.
//! - **Failed starts:** a `spawn` without room for the handle leaves nothing.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::memory::MapRequest;
use abi::process::PROCESS_RIGHTS;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use handle_table::Access;
use object_arena::ObjectId;

use crate::arch::testing::programs::Program;
use crate::console;
use crate::objects::address_space::CHANGE_GROUP;
use crate::objects::{self, Object, reaper, with_objects};
use crate::process::usermode::{KERNEL_STACK_SLOTS, UserContext, kernel_stacks_in_use};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::hooks::{
    PATIENCE_TICKS, arm, drop_handle, drop_kernel_handle, exit_beside, has_stopped, hold_changes,
    registrations, release_changes, resources, turns_until, warm_up,
};
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, read_write};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
/// How often the parent closes a child and starts others.
const REPEATS: usize = 50;
/// Thread slots of the parent, its child, and the child's child.
const FAMILY: usize = 3;
/// A code that no other end has.
const ENDED: u64 = 9;

pub(super) fn run() {
    let mut c = Checks::new("last-close");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        ("the repeats leave nothing", repeats as fn(&mut Checks)),
        ("nor do processes that drop each other", drop_each_other),
        ("nor one that drops itself", drops_itself),
        ("nor closers that end", closers_that_end),
        ("nor does a chain", chain),
        ("nor do failed starts", failed_starts),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// Starts `bin/sh`, which waits for input, and looks before the reaper's turn.
fn start_shell(
    p: &mut Proxy,
    file: Handle,
    grants: &[(Handle, Rights)],
) -> Result<u64, AxiomError> {
    let records: Vec<u8> = grants
        .iter()
        .flat_map(|&(handle, rights)| abi::process::Grant { handle, rights }.encode())
        .collect();
    p.write(PATH_B, &records);
    p.post(
        syscall::SPAWN,
        [raw(file), PATH_B, grants.len() as u64, PATH_A, 0],
    );
    p.returned()
}

fn close(p: &mut Proxy, handle: u64) -> Result<u64, AxiomError> {
    p.post(syscall::CLOSE, [handle, 0, 0, 0, 0]);
    p.returned()
}

/// A 1.0 parent closes a running child that has a child, and spawns at once.
fn repeats(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, handles) = Proxy::new(&[
        (boot.console, READ | WRITE | COPY),
        (boot.root, READ | WRITE | COPY),
    ]);
    let (console, root) = (handles[0], handles[1]);
    let sleepers: Vec<UserContext> = (0..KERNEL_STACK_SLOTS - FAMILY)
        .map(|_| {
            let mut sleeper = UserContext::new().expect("context");
            sleeper
                .start(Program::Sleeper, [u64::MAX, 0, 0, 0])
                .expect("start");
            sleeper
        })
        .collect();
    let file = p
        .open(root, "bin/sh", u64::from(READ.bits()))
        .expect("open");
    let shell = [
        (console, READ | WRITE | Rights::DUPLICATE),
        (root, READ | WRITE | Rights::DUPLICATE),
    ];

    let mut good = 0;
    for _ in 0..REPEATS {
        let (near, far) = p.channel().expect("channel");
        p.post(syscall::CLOSE, [raw(far), 0, 0, 0, 0]);
        p.finish().expect("close");
        let alone = counts();
        p.close(near).expect("close");

        let (near, far) = p.channel().expect("channel");
        let grants = [shell[0], shell[1], (far, READ | WRITE | Rights::DUPLICATE)];
        let child = start_shell(&mut p, file, &grants).expect("spawn");
        p.close(far).expect("close");
        console::inject_input(b"sh\r");
        assert!(turns_until(has_family), "a shell waits for a second one");

        let closed = close(&mut p, child);
        let left = counts();
        // Neither spawn finds a free slot if the child or its own child has one.
        let first = start_shell(&mut p, file, &shell);
        let second = start_shell(&mut p, file, &shell);
        let third = start_shell(&mut p, file, &shell);
        let peer = p.receive(near, 64, 0).map(|_| ());
        p.close(near).expect("close");
        for started in [first, second] {
            close(&mut p, started.expect("spawn at once")).expect("close");
        }

        assert_eq!(closed, Ok(0), "close");
        assert_eq!(left, alone, "close returned before all was gone");
        assert_eq!(third, Err(AxiomError::OutOfMemory), "the slots are full");
        assert_eq!(peer, Err(AxiomError::PeerClosed), "the child's channel");
        good += 1;
    }
    c.check("a close of a child with a child returns when both are gone")
        .equals(good, REPEATS);
    drop(sleepers);
}

/// Whether every slot is in use, one shell waits for its child, and the child
/// for input.
fn has_family() -> bool {
    let blocked = |wanted: Block| {
        (0..KERNEL_STACK_SLOTS)
            .filter(|&slot| scheduler::state(slot) == ThreadState::Blocked(wanted))
            .count()
    };
    kernel_stacks_in_use() as usize == KERNEL_STACK_SLOTS
        && blocked(Block::Process) == 1
        && blocked(Block::Input) == 1
}

fn id(p: &Proxy) -> ObjectId {
    process::object_id(p.process()).expect("process id")
}

/// Gives `holder` a handle to `target`, as a `spawn` would.
fn hold(holder: &Proxy, target: &Proxy) -> Handle {
    let access = Access::new(ObjectKind::Process, PROCESS_RIGHTS);
    process::grant_in(holder.process(), access, target.process()).expect("grant")
}

/// Lets everything run until the processes are gone. `false` if one stays.
fn all_go(ids: &[ObjectId]) -> bool {
    let end = clock::ticks() + PATIENCE_TICKS;
    while ids.iter().any(|&id| process::is_live(id)) {
        if clock::ticks() > end {
            return false;
        }
        scheduler::kernel_yield();
    }
    true
}

/// Two processes, each with the last handle to the other one.
fn drop_each_other(c: &mut Checks) {
    let (mut first, _) = Proxy::new(&[]);
    let (second, _) = Proxy::new(&[]);
    let (first_id, second_id) = (id(&first), id(&second));
    let to_second = hold(&first, &second);
    let to_first = hold(&second, &first);

    // The second one drops the first before the first can wait for it.
    first.post(syscall::CLOSE, [raw(to_second), 0, 0, 0, 0]);
    arm(1, move || drop_handle(second_id, to_first));
    drop(first);
    drop(second);
    c.check("two processes that drop each other go away")
        .equals(all_go(&[first_id, second_id]), true);

    // The teardown of the second one drops the first, which waits for it.
    let (mut first, _) = Proxy::new(&[]);
    let (second, _) = Proxy::new(&[]);
    let (first_id, second_id) = (id(&first), id(&second));
    let to_second = hold(&first, &second);
    hold(&second, &first);
    first.post(syscall::CLOSE, [raw(to_second), 0, 0, 0, 0]);
    drop(first);
    drop(second);
    c.check("also if a teardown drops the one that waits")
        .equals(all_go(&[first_id, second_id]), true);
}

fn drops_itself(c: &mut Checks) {
    let (mut p, _) = Proxy::new(&[]);
    let own = id(&p);
    let to_itself = hold(&p, &p);
    p.post(syscall::CLOSE, [raw(to_itself), 0, 0, 0, 0]);
    drop(p);
    c.check("a process that drops itself goes away")
        .equals(all_go(&[own]), true);
}

/// A program in the middle of a map of `groups` groups. It stops only after the
/// last one.
fn slow(groups: u64) -> Client {
    let (mut p, _) = Client::new(&[]);
    let size = groups * CHANGE_GROUP * PAGE;
    let object = p.create(size, ALL).expect("create");
    let (number, args) = p.map_args(MapRequest {
        address: FREE,
        ..read_write(object, size)
    });
    p.proxy.post(number, args);
    let space = p.hooks();
    assert!(turns_until(|| space.is_changing(FREE)), "a map has begun");
    p
}

/// A closer that ends while the process it closed is still going away.
fn closers_that_end(c: &mut Checks) {
    for is_waiting in [false, true] {
        hold_changes();
        let dropped = slow(2);
        let dropped_id = id(&dropped.proxy);
        let (mut closer, _) = Proxy::new(&[]);
        let (closer_id, slot) = (id(&closer), closer.slot());
        let handle = hold(&closer, &dropped.proxy);
        drop(dropped);

        closer.post(syscall::CLOSE, [raw(handle), 0, 0, 0, 0]);
        if is_waiting {
            let waits = || scheduler::state(slot) == ThreadState::Blocked(Block::Process);
            assert!(turns_until(waits), "the close waits");
            exit_beside(closer_id, ENDED);
        } else {
            // The first hook runs after the drop, and before the wait.
            arm(1, move || exit_beside(closer_id, ENDED));
        }
        let stopped = turns_until(|| has_stopped(slot));
        let when = if is_waiting { "during" } else { "before" };
        c.check(&alloc::format!(
            "a closer that ends {when} its wait stops beside the process it dropped"
        ))
        .equals(
            (stopped, process::is_live(dropped_id), registrations()),
            (true, true, 0),
        );
        c.check("with its own code")
            .equals(closer.end(), UserReturn::Exited(ENDED));

        // The reaper does all that it can while the other process still lives.
        let access = Access::new(ObjectKind::Process, Rights::READ | Rights::ADMIN);
        let last = with_objects(|_, kernel| kernel.insert(access, closer_id)).expect("a handle");
        with_objects(|arena, _| arena.retain(closer_id)).expect("a reference");
        drop(closer);
        drop_kernel_handle(last);
        while reaper::has_work() {
            scheduler::kernel_yield();
        }
        c.check("and is not gone before that process").equals(
            (process::is_live(closer_id), process::is_live(dropped_id)),
            (true, true),
        );
        release_changes();
        c.check("but goes with it")
            .equals(all_go(&[closer_id, dropped_id]), true);
    }
}

/// A third process closes the closer. Its `close` waits for both.
fn chain(c: &mut Checks) {
    let last = slow(4);
    let (mut middle, _) = Proxy::new(&[]);
    let (mut first, _) = Proxy::new(&[]);
    let ids = [id(&middle), id(&last.proxy)];
    let to_last = hold(&middle, &last.proxy);
    let to_middle = hold(&first, &middle);
    let slot = middle.slot();
    drop(last);

    middle.post(syscall::CLOSE, [raw(to_last), 0, 0, 0, 0]);
    let waits = || scheduler::state(slot) == ThreadState::Blocked(Block::Process);
    assert!(turns_until(waits), "the close waits");
    drop(middle);
    let closed = close(&mut first, raw(to_middle));
    c.check("a close also waits for a process that the closed one had dropped")
        .equals((closed, ids.map(process::is_live)), (Ok(0), [false; 2]));
}

/// A `spawn` that builds the child, and then has no room for its handle.
fn failed_starts(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, handles) = Proxy::new(&[(boot.root, READ | COPY)]);
    let file = p
        .open(handles[0], "bin/hello", u64::from(READ.bits()))
        .expect("open");
    while p.duplicate(handles[0], READ).is_ok() {}
    p.write(DATA, &[0; 8]);
    let before = resources();
    let result = start_shell(&mut p, file, &[]);
    c.check("a spawn without room for the handle leaves nothing when it returns")
        .equals(
            (result, resources()),
            (Err(AxiomError::OutOfMemory), before),
        );
    c.check("and nothing for the reaper")
        .equals(reaper::has_work(), false);
    drop(p);

    // The kernel makes a process as a user program does.
    let mut fillers = Vec::with_capacity(objects::CAPACITY);
    with_objects(|arena, kernel| {
        let access = Access::new(ObjectKind::Task, Rights::NONE);
        while kernel.has_free_slot() {
            let id = arena.insert(Object::KernelTask).expect("a free object");
            fillers.push(kernel.insert(access, id).expect("a free handle"));
        }
    });
    let before = resources();
    let made = UserContext::new().err();
    c.check("nor does one of the kernel with a full handle table")
        .equals(
            (made, resources(), reaper::has_work()),
            (Some(AxiomError::OutOfMemory), before, false),
        );
    for filler in fillers {
        process::close(filler).expect("close");
    }
}
