//! `test-stop`: how a thread stops, and what a wait leaves behind (S6, S7).
//!
//! The kernel test gives the user threads turns, and the reaper only when it
//! says so. It ends a process as another of its threads would, so it can choose
//! the point at which the mark arrives.
//!
//! - **Waits:** a process that waits in each call that can wait is killed.
//! - **Changes:** a process ends between two groups of a new object, a map, a
//!   protect, and an unmap. Every change that has begun is finished.
//! - **Entries:** a thread that is marked before its first entry, or while its
//!   program runs, runs no further instruction.
//! - **Reasons:** the first reason counts, and a thread that leaves alone ends
//!   its process with code 0.
//! - **Conditions:** input, a frame, or a deadline ends a wait without a wake,
//!   and `sleep` ends for nothing else.
//! - **Calls:** a process ends in each phase of a `channel_call`, see
//!   [`stop_calls`](super::stop_calls).
//! - **Registrations:** none is left when a handle is closed before or during
//!   the park.
//! - **Full tables:** a stop and a teardown need no room.
//! - **Ends of channels:** what others see while a process with 256 of them ends,
//!   see [`stop_ends`](super::stop_ends).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{
    ChannelPair, FOREVER, HandleTransfer, MESSAGE_BYTES, MESSAGE_HANDLES, QUEUE_MESSAGES,
    TransferOperation,
};
use abi::conditions::Conditions;
use abi::memory::{MapRequest, Permissions};
use abi::process::{Name, PROCESS_RIGHTS, ProcessCreated, ProcessRequest};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use alloc::format;
use alloc::vec::Vec;
use handle_table::Access;

use crate::arch::paging::{PageChange, UserAddress};
use crate::arch::testing::programs::Program;
use crate::devices::net;
use crate::memory::Pages;
use crate::objects;
use crate::process::usermode::{KERNEL_STACK_SLOTS, TakenStacks, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadEnd, ThreadSet, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    Fillers, PATIENCE_TICKS, arm, exit_beside, has_stopped, registrations,
    resources_and_job as resources, turn, turns_until, warm_up,
};
use crate::tests::mem_client::{ALL, ANY, Client, FREE, PAGE, RW, read_write};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::{stop_calls, stop_ends};
use crate::{console, ipc, memory};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
/// Pages that a change writes in one hold.
const GROUP: u64 = objects::address_space::CHANGE_GROUP;
/// The size of a change of three groups, and its last page.
const SIZE: u64 = 3 * GROUP * PAGE;
const LAST: u64 = FREE + SIZE - PAGE;
/// A code that no other end has.
const ENDED: u64 = 9;

pub(super) fn run() {
    let mut c = Checks::new("stop");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        (
            "the kills in a wait leave nothing",
            kills_in_waits as fn(&mut Checks),
        ),
        ("nor do the ends in a change", ends_in_changes),
        ("nor those outside a call", ends_outside_calls),
        ("nor those for each reason", reasons),
        ("nor do waits that end by a condition", conditions),
        ("nor the claims to the console", console_claims),
        ("nor calls whose handle is closed", closed_handles),
        ("nor the ends in a channel_call", stop_calls::ends),
        (
            "nor a channel_call whose handle is closed at its deadline",
            stop_calls::closed_at_deadline,
        ),
        ("nor does a stop with full tables", full_tables),
        ("nor does a process full of ends", stop_ends::full_of_ends),
        ("nor do two that end together", stop_ends::two_in_turn),
        ("nor does an end in a queue", stop_ends::queued_end),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// A process whose posted call waits.
struct Waiting {
    name: &'static str,
    proxy: Proxy,
    /// What it is blocked for.
    is_wait: fn(Block) -> bool,
    /// The registrations of its thread.
    registered: u32,
}

/// Kills one process in each kind of wait.
fn kills_in_waits(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let device = objects::net_device().expect("a network device is bound");

    let builders: [fn() -> Waiting; 9] = [
        || {
            let (mut proxy, _) = current(&[]);
            let (from, _) = proxy.channel().expect("channel");
            proxy.space().change(DATA, PageChange::Leave);
            proxy.post(syscall::SEND, [raw(from), DATA, 5, 0, 0]);
            Waiting {
                name: "for a page",
                proxy,
                is_wait: |block| block == Block::Page,
                registered: 1,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            proxy.space().change(DATA, PageChange::Leave);
            proxy.post(syscall::WAIT_ANY, [DATA, 1, 1 << 20, 0, 0]);
            Waiting {
                name: "for a page with a deadline",
                proxy,
                is_wait: |block| matches!(block, Block::PageUntil(_)),
                registered: 1,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            let (_, to) = proxy.channel().expect("channel");
            proxy.post(syscall::RECEIVE, Proxy::receive_args(to, 64, 0));
            Waiting {
                name: "in receive",
                proxy,
                is_wait: |block| block == Block::Message { deadline: FOREVER },
                registered: 1,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            let (from, to) = proxy.channel().expect("channel");
            post_wait_any(&mut proxy, (&[from, to], 1 << 20));
            Waiting {
                name: "in wait_any with a deadline",
                proxy,
                is_wait: |block| matches!(block, Block::Message { deadline } if deadline != FOREVER),
                registered: 2,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            let (_from, to) = channel(&mut proxy);
            for _ in 0..QUEUE_MESSAGES {
                let message = [raw(to), DATA, 1, 0, 0];
                proxy.call(syscall::CHANNEL_SEND, message).expect("send");
            }
            let every = Conditions::READABLE | Conditions::WRITABLE | Conditions::CLOSED;
            post_object_wait(&mut proxy, (to, every));
            Waiting {
                name: "in object_wait at a channel",
                proxy,
                is_wait: |block| block == Block::Message { deadline: FOREVER },
                // Writable and closed share the peer's link.
                registered: 2,
            }
        },
        || {
            let (mut proxy, child) = with_child();
            post_object_wait(&mut proxy, (child, Conditions::SETTLED));
            Waiting {
                name: "in object_wait for a process",
                proxy,
                is_wait: |block| block == Block::Process { deadline: FOREVER },
                registered: 1,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            let created = proxy.create_thread().expect("thread_create");
            post_object_wait(&mut proxy, (created, Conditions::SETTLED));
            Waiting {
                name: "in object_wait for a thread",
                proxy,
                is_wait: |block| block == Block::Thread { deadline: FOREVER },
                registered: 1,
            }
        },
        || {
            let (mut proxy, _) = current(&[]);
            proxy.post(syscall::SLEEP, [1 << 20, 0, 0, 0, 0]);
            Waiting {
                name: "in sleep",
                proxy,
                is_wait: |block| matches!(block, Block::Until(_)),
                registered: 0,
            }
        },
        || {
            let (mut proxy, child) = with_child();
            proxy.post(syscall::WAIT, [raw(child), DATA, 0, 0, 0]);
            Waiting {
                name: "in wait",
                proxy,
                is_wait: |block| matches!(block, Block::Process { .. }),
                registered: 1,
            }
        },
    ];
    for build in builders {
        killed(c, build());
    }

    let (mut proxy, handles) = current(&[(boot.console, READ)]);
    proxy.post(syscall::READ, [raw(handles[0]), DATA, 8, 0, 0]);
    killed(
        c,
        Waiting {
            name: "in a console read",
            proxy,
            is_wait: |block| block == Block::Input,
            registered: 0,
        },
    );
    c.check("a killed reader gives up the input")
        .equals(console::is_input_claimed(), false);

    let (mut proxy, handles) = current(&[(device, READ)]);
    post_wait_any(&mut proxy, (&[handles[0]], FOREVER));
    killed(
        c,
        Waiting {
            name: "for a frame",
            proxy,
            is_wait: |block| matches!(block, Block::Message { .. }),
            registered: 0,
        },
    );

    // Both ends outlive the process, so a registration that stays is found.
    let (far, near) = ipc::kernel_pair().expect("channel");
    let (mut proxy, handles) = current(&[(near, READ | WRITE)]);
    for _ in 0..QUEUE_MESSAGES {
        proxy.send(handles[0], b"x", &[]).expect("send");
    }
    let both = Conditions::READABLE | Conditions::WRITABLE;
    post_object_wait(&mut proxy, (handles[0], both));
    killed(
        c,
        Waiting {
            name: "in object_wait at a channel that stays",
            proxy,
            is_wait: |block| block == Block::Message { deadline: FOREVER },
            registered: 2,
        },
    );
    process::close(far).expect("close");
    process::close(near).expect("close");

    // Its child stops only after it has finished a map.
    let slow = changing();
    let proxy = {
        let (mut proxy, _) = current(&[]);
        let child = Access::new(ObjectKind::Process, PROCESS_RIGHTS);
        let child = process::grant_in(proxy.process(), child, slow.proxy.process()).expect("grant");
        drop(slow);
        proxy.post(syscall::CLOSE, [raw(child), 0, 0, 0, 0]);
        proxy
    };
    killed(
        c,
        Waiting {
            name: "in close",
            proxy,
            is_wait: |block| matches!(block, Block::Process { .. }),
            registered: 1,
        },
    );
}

/// A program whose child waits for input that never comes.
fn with_child() -> (Proxy, Handle) {
    let boot = objects::boot_handles().expect("boot handles");
    let copy = Rights::DUPLICATE | Rights::TRANSFER;
    let (mut proxy, handles) = current(&[
        (boot.console, READ | WRITE | copy),
        (boot.root, READ | copy),
    ]);
    let (console, root) = (handles[0], handles[1]);
    let file = proxy
        .open(root, "bin/sh", u64::from(READ.bits()))
        .expect("open");
    let grants = [(console, READ | WRITE), (root, READ)];
    let child = proxy.spawn(file, &grants, b"").expect("spawn");
    (proxy, child)
}

/// A program that can make every call.
pub(super) fn current(grants: &[(Handle, Rights)]) -> (Proxy, Vec<Handle>) {
    Proxy::for_version(version::CURRENT, grants)
}

/// Waits until the call blocks, and kills the process.
fn killed(c: &mut Checks, waiting: Waiting) {
    let Waiting {
        name,
        proxy,
        is_wait,
        registered,
    } = waiting;
    let slot = proxy.slot();
    let waits = || matches!(scheduler::state(slot), ThreadState::Blocked(block) if is_wait(block));
    let blocked = turns_until(waits);
    let found = (blocked, registrations());

    drop(proxy);
    let left = (registrations(), scheduler::state(slot));
    c.check(&format!("a process killed {name} was registered there"))
        .equals(found, (true, registered));
    c.check("and leaves no registration and no thread")
        .equals(left, (0, ThreadState::Free));
}

/// A program with a new channel, as `(writer, reader)`.
pub(super) fn channel(p: &mut Proxy) -> (Handle, Handle) {
    let limits = [MESSAGE_BYTES as u64, MESSAGE_HANDLES as u64, PATH_B, 0, 0];
    p.call(syscall::CHANNEL_CREATE, limits).expect("channel");
    let mut record = [0; ChannelPair::SIZE];
    p.read(PATH_B, &mut record);
    let end = |at: usize| {
        let bytes = record[at..at + 4].try_into().expect("four bytes");
        Handle::from_raw(u32::from_le_bytes(bytes))
    };
    (end(0), end(8))
}

fn post_wait_any(p: &mut Proxy, (ends, timeout): (&[Handle], u64)) {
    let words: Vec<u8> = ends
        .iter()
        .flat_map(|end| end.to_raw().to_le_bytes())
        .collect();
    p.write(PATH_A, &words);
    p.post(
        syscall::WAIT_ANY,
        [PATH_A, ends.len() as u64, timeout, 0, 0],
    );
}

fn post_object_wait(p: &mut Proxy, (object, conditions): (Handle, Conditions)) {
    let args = [raw(object), conditions.bits().into(), FOREVER, 0, 0];
    p.post(syscall::OBJECT_WAIT, args);
}

/// A program in the middle of a map of three groups.
fn changing() -> Client {
    let (mut p, _) = Client::new(&[]);
    let object = p.create(SIZE, ALL).expect("create");
    let (number, args) = p.map_args(MapRequest {
        address: FREE,
        ..read_write(object, SIZE)
    });
    p.proxy.post(number, args);
    let space = p.hooks();
    assert!(turns_until(|| space.is_changing(FREE)), "a map has begun");
    p
}

/// A change to end a process in.
struct Case {
    name: &'static str,
    /// Prepares the mapping, and posts the call.
    post: fn(&mut Client),
    /// How many turns the change takes.
    turns: u64,
}

/// Ends a process between the groups of each kind of change.
fn ends_in_changes(c: &mut Checks) {
    let cases = [
        Case {
            name: "a map",
            post: |p| {
                let object = p.create(SIZE, ALL).expect("create");
                let (number, args) = p.map_args(MapRequest {
                    address: FREE,
                    ..read_write(object, SIZE)
                });
                p.proxy.post(number, args);
            },
            turns: 3,
        },
        Case {
            name: "a protect",
            post: |p| {
                let object = p.create(SIZE, ALL).expect("create");
                p.map(MapRequest {
                    address: FREE,
                    maximum: ANY.bits(),
                    ..read_write(object, SIZE)
                })
                .expect("map");
                let (number, args) = p.protect_args((FREE, SIZE), Permissions::READ_EXECUTE);
                p.proxy.post(number, args);
            },
            turns: 6,
        },
        Case {
            name: "an unmap",
            post: |p| {
                p.map_new(FREE, SIZE).expect("map");
                let (number, args) = p.unmap_args(FREE, SIZE);
                p.proxy.post(number, args);
            },
            turns: 3,
        },
    ];

    for case in cases {
        for after in 1..case.turns {
            ended_in(c, &case, after);
        }
    }
    ended_in_create(c);
}

/// Ends the process after `after` turns of the change.
fn ended_in(c: &mut Checks, case: &Case, after: u64) {
    let (mut p, _) = Client::new(&[]);
    let (slot, space) = (p.proxy.slot(), p.hooks());
    let id = process::object_id(p.proxy.process()).expect("proxy id");
    (case.post)(&mut p);
    assert!(turns_until(|| space.is_changing(FREE)), "it has begun");
    for _ in 1..after {
        turn();
    }
    assert!(space.is_changing(FREE), "it is not finished");

    let access = |page| memory::user_access(space.root, page);
    let before = (access(FREE), access(LAST));
    exit_beside(id, ENDED);
    turn();

    c.check(&format!(
        "an end after turn {after} of {} gives up the change",
        case.name
    ))
    .equals(
        (space.is_changing(FREE), access(FREE), access(LAST)),
        (true, before.0, before.1),
    );
    c.check("and the thread stops on its next turn")
        .equals(has_stopped(slot), true);
}

/// Ends a process while the pages of a new object are cleared. Nothing has
/// begun then, so it gives them back at once.
fn ended_in_create(c: &mut Checks) {
    let (mut p, _) = Client::new(&[]);
    let slot = p.proxy.slot();
    let id = process::object_id(p.proxy.process()).expect("proxy id");
    let before = resources();
    p.proxy.post(
        syscall::MEMORY_CREATE,
        [SIZE, u64::from(RW.bits()), 0, 0, 0],
    );
    // The clearing thread still owns the draft. Recount after it gives the draft back.
    let has_pages = turns_until(|| {
        memory::stats().expect("memory stats").frames_in_use > before.0.frames_in_use
    });

    exit_beside(id, ENDED);
    turn();
    c.check("a process that ends in memory_create had pages")
        .equals(has_pages, true);
    c.check("and gives them back before its thread stops")
        .equals((has_stopped(slot), resources()), (true, before));
}

/// Marks a thread that is not in a call.
fn ends_outside_calls(c: &mut Checks) {
    const PATTERN: [u8; 8] = [0x5a; 8];

    let mut victim = UserContext::new().expect("context");
    let mut pages = Pages::new(1).expect("a page");
    pages.write(0, &PATTERN).expect("bytes of one page");
    victim.map(FREE, pages).expect("map");
    victim
        .start(Program::Store, [FREE, 0, 0, 0])
        .expect("start");
    let (slot, root) = (
        victim.slot().expect("slot"),
        victim.root().expect("address space"),
    );
    exit_beside(process::object_id(victim.handle()).expect("id"), ENDED);
    turn();
    let mut found = [0; 8];
    memory::peek_user(UserAddress { root, virt: FREE }, &mut found).expect("a mapped page");
    c.check("a thread marked before its first entry runs no instruction")
        .equals((found, has_stopped(slot)), (PATTERN, true));
    c.check("its process has ended")
        .equals(victim.wait(), Ok(UserReturn::Exited(ENDED)));
    drop(victim);

    let mut victim = UserContext::new().expect("context");
    victim
        .start(Program::Spin, [u64::MAX, 0, 0, 0])
        .expect("start");
    let slot = victim.slot().expect("slot");
    turns_until(|| scheduler::ticks_charged(slot) > 0);
    let ran = scheduler::ticks_charged(slot);
    exit_beside(process::object_id(victim.handle()).expect("id"), ENDED);
    turn();
    c.check("a thread marked while its program runs stops in its next turn")
        .equals((ran > 0, has_stopped(slot)), (true, true));
    c.check("without another tick in its program")
        .equals(scheduler::ticks_charged(slot), ran);
    c.check("and that process has ended too")
        .equals(victim.wait(), Ok(UserReturn::Exited(ENDED)));
}

/// Which reason a process ends with.
fn reasons(c: &mut Checks) {
    let (mut p, _) = Proxy::new(&[]);
    let (_, to) = p.channel().expect("channel");
    p.post(syscall::RECEIVE, Proxy::receive_args(to, 64, 0));
    let slot = p.slot();
    let waits = || matches!(scheduler::state(slot), ThreadState::Blocked(_));
    assert!(turns_until(waits), "receive waits");
    scheduler::mark(slot, ThreadEnd::Exited(ENDED));
    c.check("a last thread that leaves alone ends its process with code 0")
        .equals(p.end(), UserReturn::Exited(0));
    drop(p);

    let (p, _) = Proxy::new(&[]);
    let id = process::object_id(p.process()).expect("proxy id");
    exit_beside(id, ENDED);
    exit_beside(id, ENDED + 1);
    c.check("the first reason stays")
        .equals(p.end(), UserReturn::Exited(ENDED));
    drop(p);

    // The mark arrives when the call to end has a reason of its own.
    let (mut p, _) = Proxy::new(&[]);
    let id = process::object_id(p.process()).expect("proxy id");
    p.post(syscall::SLEEP, [2, 0, 0, 0, 0]);
    arm(1, move || exit_beside(id, ENDED));
    c.check("a mark that arrives directly before the park is not lost")
        .equals(p.end(), UserReturn::Exited(ENDED));
}

/// Waits that end by a condition, without a wake.
fn conditions(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let device = objects::net_device().expect("a network device is bound");
    let (mut p, handles) = Proxy::new(&[(boot.console, READ), (device, READ | WRITE)]);
    let (console, device) = (handles[0], handles[1]);

    p.post(syscall::READ, [raw(console), DATA, 8, 0, 0]);
    arm(1, || console::inject_input(b"k"));
    let done = turns_until(|| p.is_done());
    c.check("input that arrives directly before the park ends the read")
        .equals(done.then(|| p.finish()), Some(Ok(1)));

    // The thread runs again inside its call, so one turn is enough.
    let (mut sleeper, _) = Proxy::new(&[]);
    sleeper.post(syscall::SLEEP, [1 << 20, 0, 0, 0, 0]);
    let bed = sleeper.slot();
    let sleeps = || matches!(scheduler::state(bed), ThreadState::Blocked(Block::Until(_)));
    assert!(turns_until(sleeps), "sleep parks");
    let asleep = scheduler::state(bed);
    let runs = scheduler::switch_ins(bed);
    let mut parks = 0;
    for _ in 0..3 {
        scheduler::wake(ThreadSet::only(bed));
        turn();
        parks += u32::from(scheduler::state(bed) == asleep);
    }
    c.check("a wake does not end sleep")
        .equals((scheduler::switch_ins(bed) - runs, parks), (3, 3));
    drop(sleeper);
    let started = clock::ticks();
    let slept = p.call(syscall::SLEEP, [3, 0, 0, 0, 0]);
    c.check("its deadline does")
        .equals((slept, clock::ticks() >= started + 3), (Ok(0), true));

    // The echo comes without a wake, because the device is only polled.
    post_wait_any(&mut p, (&[device], FOREVER));
    let end = clock::ticks() + 4 * net::POLL_TICKS;
    let early = turns_until(|| p.is_done() || clock::ticks() > end) && p.is_done();
    c.check("the time to look at the device again does not end the call")
        .equals(early, false);
    net::send(&frame(b"E-stop")).expect("send");
    let done = turns_until(|| p.is_done());
    c.check("a frame ends it without a wake")
        .equals(done.then(|| p.finish()), Some(Ok(0)));
    let mut received = [0; 64];
    net::receive(&mut received).expect("receive");

    // The second round waits. The first one copies the handles.
    post_wait_any(&mut p, (&[device], FOREVER));
    arm(2, || {
        net::send(&frame(b"E-stop")).expect("send");
        let end = clock::ticks() + PATIENCE_TICKS;
        while !net::ready() && clock::ticks() < end {}
    });
    let done = turns_until(|| p.is_done());
    c.check("so does one that arrives directly before the park")
        .equals(done.then(|| p.finish()), Some(Ok(0)));
    net::receive(&mut received).expect("receive");
    net::send(&frame(b"Q")).expect("quit");
}

/// A process that has read the console owns the input until its last handle to
/// read with is gone.
fn console_claims(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let copy = Rights::DUPLICATE | Rights::TRANSFER;
    let reader = || {
        let (mut p, handles) = current(&[(boot.console, READ | WRITE | copy)]);
        p.post(syscall::READ, [raw(handles[0]), DATA, 8, 0, 0]);
        arm(1, || console::inject_input(b"k"));
        p.finish().expect("read");
        (p, handles[0])
    };

    let (mut p, console) = reader();
    let second = p.duplicate(console, READ).expect("duplicate");
    p.duplicate(console, WRITE).expect("duplicate");
    let mut claims = [console::is_input_claimed(); 3];
    p.close(console).expect("close");
    claims[1] = console::is_input_claimed();
    p.close(second).expect("close");
    claims[2] = console::is_input_claimed();
    c.check("a close of the last handle with READ gives up the input")
        .equals(claims, [true, true, false]);
    drop(p);

    let (mut p, console) = reader();
    p.duplicate(console, WRITE).expect("duplicate");
    let (writer, _) = channel(&mut p);
    let record = HandleTransfer::new(console, TransferOperation::Move, READ).encode();
    p.write(PATH_A, &record);
    let before = console::is_input_claimed();
    let sent = p.call(syscall::CHANNEL_SEND, [raw(writer), DATA, 1, PATH_A, 1]);
    c.check("so does a message that takes it away").equals(
        (before, sent, console::is_input_claimed()),
        (true, Ok(0), false),
    );
    drop(p);

    let (mut p, console) = reader();
    p.duplicate(console, WRITE).expect("duplicate");
    let before = console::is_input_claimed();
    stop_calls::wait_with(
        &mut p,
        HandleTransfer::new(console, TransferOperation::Move, READ),
    );
    c.check("so does the request of a call that waits for its reply")
        .equals((before, console::is_input_claimed()), (true, false));
    drop(p);

    let (mut p, console) = reader();
    p.duplicate(console, WRITE).expect("duplicate");
    let request = ProcessRequest {
        job: 0,
        fault_port: 0,
        version: version::CURRENT,
        flags: 0,
        name: Name::EMPTY,
    };
    p.write(PATH_A, &request.encode());
    p.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0])
        .expect("process_create");
    let mut bytes = [0; ProcessCreated::SIZE];
    p.read(PATH_B, &mut bytes);
    let child = ProcessCreated::decode(&bytes).expect("process created");
    let record = HandleTransfer::new(console, TransferOperation::Move, READ).encode();
    p.write(PATH_A, &record);
    let before = console::is_input_claimed();
    let installed = p.call(
        syscall::PROCESS_INSTALL,
        [raw(child.process), PATH_A, 1, PATH_B, 0],
    );
    c.check("so does installing it in another process").equals(
        (before, installed, console::is_input_claimed()),
        (true, Ok(0), false),
    );
}

/// A frame to the peer, which sends one that starts with `E` back, and ends
/// after a `Q`.
fn frame(payload: &[u8]) -> Vec<u8> {
    let mut out = alloc::vec![
        0x02, 0, 0, 0, 0, 0x01, 0x52, 0x54, 0, 0x12, 0x34, 0x56, 0x88, 0xb5
    ];
    out.extend_from_slice(payload);
    out
}

/// A call that waits at one endpoint: its name, the round in which it waits,
/// and how a program posts it.
type EndpointCall = (&'static str, usize, fn(&mut Proxy, Handle));

/// Closes the handle that a call waits with, while the kernel keeps the
/// endpoint alive. Another thread does so during the wait, and a hook before it.
fn closed_handles(c: &mut Checks) {
    let (sender, receiver) = ipc::kernel_pair().expect("channel");
    let calls: [EndpointCall; 3] = [
        ("receive", 1, |p, end| {
            p.post(syscall::RECEIVE, Proxy::receive_args(end, 64, 0));
        }),
        ("wait_any", 2, |p, end| {
            post_wait_any(p, (&[end], FOREVER));
        }),
        ("object_wait", 1, |p, end| {
            post_object_wait(p, (end, Conditions::READABLE));
        }),
    ];

    for (name, round, post) in calls {
        for is_parked in [false, true] {
            let (mut p, handles) =
                Proxy::for_version(version::CURRENT, &[(receiver, READ | Rights::DUPLICATE)]);
            let mut sibling = p.sibling();
            let end = raw(handles[0]);
            let slot = p.slot();

            post(&mut p, handles[0]);
            if is_parked {
                let waits = || matches!(scheduler::state(slot), ThreadState::Blocked(_));
                assert!(turns_until(waits), "{name} waits");
                assert_eq!(registrations(), 1, "{name} is registered");
                let closed = sibling.call(syscall::CLOSE, [end, 0, 0, 0, 0]);
                closed.expect("close");
            } else {
                let id = process::object_id(p.process()).expect("proxy id");
                arm(round, move || {
                    crate::syscall::close_handle(id, end).expect("close");
                });
            }
            let done = turns_until(|| p.is_done());
            let when = if is_parked { "during" } else { "before" };
            c.check(&format!("a handle closed {when} the park ends {name}"))
                .equals(
                    done.then(|| p.finish()),
                    Some(Err(AxiomError::InvalidHandle)),
                );
            c.check("and the endpoint keeps no registration")
                .equals(registrations(), 0);
        }
    }

    process::close(sender).expect("close");
    process::close(receiver).expect("close");
}

/// Ends a process that holds full queues and a full handle table, while there
/// is no free object, no free kernel handle, and no free thread.
fn full_tables(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let copy = Rights::DUPLICATE | Rights::TRANSFER;
    let (mut p, handles) =
        Proxy::for_version(version::CURRENT, &[(boot.console, READ | WRITE | copy)]);
    let console = handles[0];
    let (_, idle) = p.channel().expect("channel");
    let own_references = objects::references(boot.console).expect("references");
    let (writer, reader) = channel(&mut p);
    // A message cannot name a handle twice.
    let records: Vec<u8> = (0..MESSAGE_HANDLES)
        .map(|_| p.duplicate(console, READ | copy).expect("duplicate"))
        .flat_map(|copy| HandleTransfer::new(copy, TransferOperation::Copy, READ).encode())
        .collect();
    let console_references = objects::references(boot.console).expect("references");
    p.write(PATH_A, &records);
    let message = [raw(writer), DATA, 8, PATH_A, MESSAGE_HANDLES as u64];
    for _ in 0..QUEUE_MESSAGES {
        p.call(syscall::CHANNEL_SEND, message).expect("send");
    }
    // The other end of the pair has a queue too.
    let message = [raw(reader), DATA, 8, PATH_A, MESSAGE_HANDLES as u64];
    let sent = (0..QUEUE_MESSAGES).all(|_| p.call(syscall::CHANNEL_SEND, message).is_ok());
    let queued = 2 * QUEUE_MESSAGES * MESSAGE_HANDLES;
    c.check("two queues are full of handles").equals(
        (sent, objects::references(boot.console)),
        (
            true,
            Ok(console_references + u32::try_from(queued).expect("small")),
        ),
    );
    process::refuse_handle_growth(p.process(), true);
    while p.duplicate(console, READ).is_ok() {}
    p.post(syscall::RECEIVE, Proxy::receive_args(idle, 64, 0));

    let mut sleepers = Vec::new();
    while let Ok(mut sleeper) = UserContext::new() {
        sleeper
            .start(Program::Sleeper, [u64::MAX, 0, 0, 0])
            .expect("start");
        sleepers.push(sleeper);
    }
    let taken = TakenStacks::all_but(0);
    let fillers = Fillers::new();
    c.check("no thread and no object is free").equals(
        (
            process::usermode::kernel_stacks_in_use(),
            objects::stats().live_objects,
        ),
        (
            u32::try_from(KERNEL_STACK_SLOTS).expect("small"),
            objects::with_objects(|arena, _| arena.capacity()),
        ),
    );

    let (slot, id) = (p.slot(), process::object_id(p.process()).expect("proxy id"));
    let waits = turns_until(|| matches!(scheduler::state(slot), ThreadState::Blocked(_)));
    drop(p);
    c.check("a process can still be killed and destroyed")
        .equals(
            (waits, process::is_live(id), scheduler::state(slot)),
            (true, false, ThreadState::Free),
        );
    c.check("with every handle in its queues")
        .equals(objects::references(boot.console), Ok(own_references - 1));
    drop(fillers);
    drop(taken);
}
