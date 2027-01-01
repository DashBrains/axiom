//! `test-limits`: programs grow a table past 1,000 handles and all 2,048 objects
//! of the kernel, and the heap has no room for another handle table.
//!
//! - **Handles:** a program fills four slabs, a refused growth leaves the table intact, the slots are used again in another order, and it ends with every
//!   slot in use.
//! - **Objects:** each call that makes an object is refused when there is no place
//!   for it, and nothing stays behind.
//! - **Heap:** almost every object is an end of a channel with a full queue, and
//!   all of that fits. When the heap has only small holes, a new process is refused.
//!   When it has no room at all, a new thread is refused too.
//! - **Ends:** two programs with ends of channels stop before the reaper runs.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{FOREVER, MESSAGE_HANDLES, QUEUE_MESSAGES};
use abi::conditions::Conditions;
use abi::fs::{CREATE, DIRECTORY};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;
use handle_table::SLAB_SLOTS;

use super::msg::{
    ALL, COPY, READ, WRITE, connect, copying, create_pair, current, handle, holds, moving, poll,
    receive, send, wait_args,
};
use crate::arch::paging::PageChange;
use crate::console::println;
use crate::memory::heap::HEAP_SIZE;
use crate::objects::{self, OBJECT_LIMIT, Thread, fault_port::Saved, reaper};
use crate::process::usermode::UserContext;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, ThreadState};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    Fillers, has_stopped, resources_and_job as resources, turns_until, warm_up,
};
use crate::tests::proxy::{DATA, Proxy, raw};

const FULL: AxiomError = AxiomError::OutOfMemory;
const PAGE: u64 = abi::user::PAGE_SIZE;

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut c = Checks::new("limits");

    handles(&mut c);
    c.check("full handle tables leave no handle, object, page, or byte")
        .equals(resources(), baseline.clone());
    end_together(&mut c);
    c.check("nor do two programs that end together")
        .equals(resources(), baseline.clone());
    objects(&mut c);
    c.check("nor does a kernel without a free object")
        .equals(resources(), baseline.clone());
    objects::with_objects(|arena, _| {
        arena.refuse_growth(true);
    });
    queues(&mut c);
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    c.check("nor do a thousand full queues")
        .equals(resources(), baseline.clone());
    no_table(&mut c);
    c.check("nor does a refused process")
        .equals(resources(), baseline.clone());
    no_record(&mut c);
    c.check("nor does a refused record")
        .equals(resources(), baseline);
    arena_growth(&mut c);
    c.finish();
}

fn arena_growth(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let pid = process::object_id(p.process()).expect("proxy process");
    let one_free = Fillers::leaving(1);
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    let before = resources();
    let refused = objects::with_objects(|arena, _| arena.ensure_slots(2, |_| Err::<(), _>(FULL)));
    assert_eq!((refused, resources()), (Err(FULL), before.clone()));
    let marker = [0x5a; abi::channel::ChannelPair::SIZE];
    p.write(DATA, &marker);
    let space = p.space();
    space.change(DATA, PageChange::Leave);
    p.post(syscall::CHANNEL_CREATE, [1, 0, DATA, 0, 0]);
    assert!(turns_until(|| matches!(
        scheduler::state(p.slot()),
        ThreadState::Blocked(scheduler::Block::Page)
    )));
    space.refuse();
    assert_eq!(p.finish(), Err(AxiomError::PageUnavailable));
    space.change(DATA, PageChange::Arrive);
    assert_eq!(resources(), before);

    objects::with_objects(|arena, _| {
        arena.refuse_growth(true);
    });
    let refused = p.call(syscall::CHANNEL_CREATE, [1, 0, DATA, 0, 0]);
    let mut output = [0; abi::channel::ChannelPair::SIZE];
    p.read(DATA, &mut output);
    c.check("arena_reservation_rollback")
        .equals((refused, output, resources()), (Err(FULL), marker, before));

    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    let (first, second) = create_pair(&mut p, 1, 0).expect("grow to fit two endpoints");
    let (ids, capacity) = objects::with_objects(|arena, _| {
        let handles = &process::process_ref(arena, pid)
            .expect("proxy process")
            .handles;
        let ids = [first, second].map(|handle| handles.resolve(handle).expect("live handle").2);
        (ids, arena.capacity())
    });
    c.check("arena_cross_1024")
        .equals((ids.map(|id| id.index()), capacity), ([1023, 1024], 1280));
    resources();
    p.close(first).expect("close the first end");
    p.close(second).expect("close the second end");
    drop(one_free);

    let ids: Vec<_> = objects::with_objects(|arena, _| {
        let mut ids = Vec::new();
        while let Ok(id) = arena.insert(objects::Object::Heap) {
            ids.push(id);
        }
        ids
    });
    let full = resources();
    c.check("the arena limit refuses one more object").equals(
        (
            live_objects(),
            p.call(syscall::FAULT_PORT_CREATE, [0; 5]),
            resources(),
        ),
        (OBJECT_LIMIT, Err(FULL), full),
    );
    let (&last, rest) = ids.split_last().expect("filler at the limit");
    objects::release(&[last]);
    let new = p
        .call(syscall::FAULT_PORT_CREATE, [0; 5])
        .expect("reuse the last place");
    let replacement = objects::with_objects(|arena, _| {
        process::process_ref(arena, pid)
            .expect("proxy process")
            .handles
            .resolve(handle(new))
            .expect("replacement handle")
            .2
    });
    c.check("the same place has another generation").equals(
        (
            replacement.index(),
            replacement.generation(),
            live_objects(),
        ),
        (last.index(), last.generation() + 1, OBJECT_LIMIT),
    );
    objects::with_objects(|arena, _| {
        process::with_handles_taken(arena, pid, |arena, handles| {
            handles.ensure(arena, SLAB_SLOTS)
        })
        .expect("build a withdrawal index with the later object");
    });
    let copy = p
        .duplicate(handle(new), WRITE)
        .expect("copy the late port writer");
    p.close(handle(new)).expect("close the replacement");
    p.close(copy).expect("close the last copy");
    objects::release(rest);
    resources();
}

// Keep the queue and heap pressure fixtures at their original scale.
const PRESSURE_OBJECTS: usize = 1024;

fn live_objects() -> usize {
    objects::stats().live_objects
}

/// Fills the fixture by delegating copies of the same kernel handle.
fn fill(p: &Proxy, source: Handle) -> Vec<Handle> {
    let mut copies = Vec::with_capacity(SLAB_SLOTS);
    while let Ok(copy) = process::delegate_into(p.process(), source, READ | COPY) {
        copies.push(copy);
    }
    copies
}

/// The slot that a handle names.
fn slot(handle: Handle) -> u32 {
    handle.to_raw() & 0xffff
}

fn handles(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.root, READ | COPY), (boot.console, WRITE | COPY)]);
    let &[root, console] = grants.as_slice() else {
        panic!("two handles");
    };
    let program = p
        .open(root, "bin/hello", READ.bits().into())
        .expect("open a program");

    let mut initial = (3..999)
        .map(|index| {
            if index % SLAB_SLOTS == 0 {
                p.duplicate(root, READ | COPY)
            } else {
                process::delegate_into(p.process(), boot.root, READ | COPY)
            }
            .expect("grow the table")
        })
        .collect::<Vec<_>>();
    initial.push(p.duplicate(root, READ | COPY).expect("slot 999"));
    c.check("handles_grow_to_1000")
        .equals(initial.last().copied().map(slot), Some(999));
    let mut first = initial;
    first.extend(fill(&p, boot.root));
    let mut slots: Vec<_> = first
        .iter()
        .chain([&root, &console, &program])
        .map(|&handle| slot(handle))
        .collect();
    slots.sort_unstable();
    c.check("a program uses every installed slot")
        .equals(slots.into_iter().eq(0..1024), true);

    let full = resources();
    c.check("one more is refused, whatever makes it").equals(
        [
            p.duplicate(root, READ).map(raw),
            p.call(syscall::MEMORY_CREATE, [PAGE, READ.bits().into(), 0, 0, 0]),
            p.call(syscall::FAULT_PORT_CREATE, [0; 5]),
            p.call(syscall::ADDRESS_SPACE_SELF, [0; 5]),
            p.call(syscall::THREAD_SELF, [0; 5]),
            p.create_thread().map(raw),
            p.open(root, "bin/hello", READ.bits().into()).map(raw),
            p.spawn(program, &[], b"").map(raw),
            p.channel().map(|_| 0),
        ],
        [Err(FULL); 9],
    );
    let last = *first.last().expect("a copy");
    p.close(last).expect("close");
    c.check("and one free slot is too few for a channel")
        .equals(create_pair(&mut p, 1, 0), Err(FULL));
    let again = p.duplicate(root, READ | COPY).expect("the free slot");
    c.check("no refusal has an effect")
        .equals(resources(), full.clone());

    let second = reuse(c, &p, (boot.root, &first, again));
    c.check("and holds as much as before")
        .equals(resources().0, full.0);
    grants_from_high_slots(c, &mut p, (program, console, &second));
    ends_full(c, p, (boot.root, second));
}

/// Closes every copy in another order than they were made in, and makes them again.
/// `again` took the place of the last of them.
fn reuse(
    c: &mut Checks,
    p: &Proxy,
    (source, first, again): (Handle, &[Handle], Handle),
) -> Vec<Handle> {
    /// Has no common divisor with the number of copies, 1021.
    const STRIDE: usize = 100;
    let mut order: Vec<_> = first.iter().copied().take(first.len() - 1).collect();
    order.push(again);
    for index in 0..order.len() {
        let handle = order.get(index * STRIDE % order.len());
        process::close_in(p.process(), *handle.expect("a copy")).expect("close each once");
    }

    let second = fill(p, source);
    let is_stale =
        |handle: &Handle| process::close_in(p.process(), *handle) == Err(AxiomError::InvalidHandle);
    c.check("a table that was full fills again")
        .equals(second.len(), first.len());
    c.check("and no old handle names a new entry")
        .equals(first.iter().chain([&again]).all(is_stale), true);
    second
}

fn grants_from_high_slots(
    c: &mut Checks,
    p: &mut Proxy,
    (program, console, copies): (Handle, Handle, &[Handle]),
) {
    let in_last_slot = copies.iter().find(|&&handle| slot(handle) == 1023);
    let in_last_slot = *in_last_slot.expect("a copy in the last slot");
    let freed = copies.iter().find(|&&handle| slot(handle) == 200);
    p.close(*freed.expect("a copy")).expect("close");

    // `hello` writes to its first handle.
    let child = p.spawn(program, &[(console, WRITE), (in_last_slot, READ)], b"");
    let child = child.expect("spawn");
    c.check("a spawn takes the last free slot")
        .equals((slot(child), p.duplicate(console, WRITE)), (200, Err(FULL)));
    c.check("and the child runs with a grant from the last slot")
        .equals(p.wait(child), Ok(ExitStatus::Exited(42)));
}

/// The program holds a full table, including over 200 channel ends. Another program holds the other
/// ends, and sees each of them go when the first one exits. The kernel still has its
/// handle to the process then.
fn ends_full(c: &mut Checks, mut p: Proxy, (source, copies): (Handle, Vec<Handle>)) {
    for handle in copies.into_iter().filter(|&handle| slot(handle) != 200) {
        process::close_in(p.process(), handle).expect("close");
    }
    let (mut other, _) = current(&[]);
    let (left, right) = connect(&mut p, &mut other);
    let mut waiting = other.sibling();

    let mut kept = Vec::with_capacity(SLAB_SLOTS);
    let mut moved = Vec::with_capacity(SLAB_SLOTS);
    let mut batch = Vec::with_capacity(MESSAGE_HANDLES);
    for _ in 0..(26 * MESSAGE_HANDLES + 1) {
        let (mine, far) = create_pair(&mut p, 1, 0).expect("channel pair");
        kept.push(mine);
        batch.push(moving(far, ALL));
        if batch.len() == MESSAGE_HANDLES {
            send(&mut p, left, b"", &batch).expect("move the ends");
            batch.clear();
            let (_, received, _) = receive(&mut other, right, 0, 8).expect("receive the ends");
            moved.extend(received.iter().map(|record| handle(record.handle)));
        }
    }
    // The rest of the slots, with the ends that no message moved.
    let filled = fill(&p, source);
    let is_open = |other: &mut Proxy, end: &Handle| {
        poll(other, *end, Conditions::CLOSED) == Err(AxiomError::TimedOut)
    };
    c.check("a program holds 200 ends of channels and no free slot")
        .equals(
            (
                moved.len() >= 200,
                kept.len() - moved.len() == batch.len(),
                filled.last().copied().map(slot) == Some(1023),
                moved.iter().all(|end| is_open(&mut other, end)),
            ),
            (true, true, true, true),
        );

    // A second thread of the other program waits at the last of them.
    let last = *moved.last().expect("an end");
    waiting.post(
        syscall::OBJECT_WAIT,
        wait_args(last, Conditions::CLOSED, FOREVER),
    );
    let waits = turns_until(|| matches!(scheduler::state(waiting.slot), ThreadState::Blocked(_)));
    p.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    let has_left = turns_until(|| has_stopped(p.slot()));

    // The reaper takes the thread off the process, and the rights of all ends away in
    // its next step. It has not closed a handle or woken a thread then.
    let before = live_objects();
    reaper::run_one_step();
    reaper::run_one_step();
    let has_work = reaper::has_work();
    let mut is_closed = |end: &Handle| {
        let args = wait_args(*end, Conditions::CLOSED, 0);
        other.post(syscall::OBJECT_WAIT, args);
        turns_until(|| other.is_done()) && other.finish() == holds(Conditions::CLOSED)
    };
    c.check("its exit closes every end at the same time")
        .equals(
            (waits, has_left, moved.iter().all(&mut is_closed)),
            (true, true, true),
        );
    c.check("while only the thread is gone")
        .equals((live_objects(), waiting.is_done()), (before - 1, false));
    c.check("and the reaper still has the ends to drop")
        .equals(has_work, true);
    c.check("then the process is settled")
        .equals(p.end(), UserReturn::Exited(7));
    let is_woken = turns_until(|| waiting.is_done());
    c.check("and the thread that waits at the last end is awake")
        .equals(
            (is_woken, waiting.finish()),
            (true, holds(Conditions::CLOSED)),
        );
}

/// The reaper finds two stopped programs with ends of channels. It takes each apart
/// from its own place in the table.
fn end_together(c: &mut Checks) {
    let (mut other, _) = current(&[]);
    let (mut p, _) = current(&[]);
    let (mut q, _) = current(&[]);
    let (_, from_p) = connect(&mut p, &mut other);
    let (_, from_q) = connect(&mut q, &mut other);

    p.post(syscall::EXIT, [3, 0, 0, 0, 0]);
    q.post(syscall::EXIT, [4, 0, 0, 0, 0]);
    let have_left = turns_until(|| has_stopped(p.slot()) && has_stopped(q.slot()));
    while reaper::has_work() {
        reaper::run();
    }

    c.check("two programs stop before the reaper runs, and both are settled")
        .equals(
            (have_left, p.end(), q.end()),
            (true, UserReturn::Exited(3), UserReturn::Exited(4)),
        );
    c.check("and the other ends of both are closed").equals(
        [from_p, from_q].map(|end| poll(&mut other, end, Conditions::CLOSED)),
        [holds(Conditions::CLOSED); 2],
    );
}

fn objects(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let rights = READ | WRITE | COPY;
    let (mut p, grants) = current(&[(boot.root, rights)]);
    let root = *grants.first().expect("one handle");
    let program = p
        .open(root, "bin/hello", READ.bits().into())
        .expect("open a program");
    let read = u64::from(READ.bits());
    let create = CREATE | u64::from(WRITE.bits());

    let fillers = Fillers::new();
    let full = resources();
    c.check("the kernel has 1,024 objects")
        .equals(live_objects(), PRESSURE_OBJECTS);
    c.check("each call that makes one is refused then").equals(
        [
            p.call(syscall::MEMORY_CREATE, [PAGE, read, 0, 0, 0]),
            p.call(syscall::FAULT_PORT_CREATE, [0; 5]),
            create_pair(&mut p, 1, 0).map(|_| 0),
            p.channel().map(|_| 0),
            p.create_thread().map(raw),
            p.spawn(program, &[], b"").map(raw),
            p.open(root, "bin/hello", read).map(raw),
            p.open(root, "bin", read | DIRECTORY).map(raw),
            p.open(root, "disk/hello.txt", read).map(raw),
            p.open(root, "new", create).map(raw),
        ],
        [Err(FULL); 10],
    );
    c.check("a handle to an object that exists is not").equals(
        [
            p.duplicate(root, READ).map(|copy| p.close(copy)),
            p.call(syscall::THREAD_SELF, [0; 5])
                .map(|thread| p.close(handle(thread))),
        ],
        [Ok(Ok(())); 2],
    );
    c.check("no refusal has an effect")
        .equals(resources(), full);
    drop(fillers);
    c.check("not even a new file")
        .equals(p.open(root, "new", read), Err(AxiomError::NotFound));

    let one_free = Fillers::leaving(1);
    let before = resources();
    c.check("a channel, new or old, needs two free places")
        .equals(
            (create_pair(&mut p, 1, 0), p.channel(), resources()),
            (Err(FULL), Err(FULL), before),
        );
    drop(one_free);

    // An address space, a thread, a process, and the memory of the program.
    let mut needed = 0;
    let child = loop {
        let _others = Fillers::leaving(needed);
        let before = resources();
        match p.spawn(program, &[], b"") {
            Ok(child) => break child,
            Err(error) => assert_eq!((error, resources()), (FULL, before), "{needed} free"),
        }
        needed += 1;
    };
    p.wait(child).expect("wait");
    p.close(child).expect("close");
    c.check("a program needs more, and one free place too few leaves nothing")
        .equals((4..10).contains(&needed), true);
}

/// A program with the ends of many channels.
struct Holder {
    p: Proxy,
    /// Copies of one handle. A message can name a handle once.
    consoles: Vec<Handle>,
    ends: Vec<Handle>,
}

/// Programs that hold the ends of as many channels as there can be.
fn hold_channels(
    c: &mut Checks,
    make: impl Fn(&mut Proxy) -> Result<(Handle, Handle), AxiomError>,
) -> Vec<Holder> {
    let boot = objects::boot_handles().expect("boot handles");
    let mut programs = Vec::new();
    while live_objects() + 8 < PRESSURE_OBJECTS {
        let (mut p, consoles) = current(&[(boot.console, READ | COPY); MESSAGE_HANDLES]);
        process::refuse_handle_growth(p.process(), true);
        let mut ends = Vec::with_capacity(SLAB_SLOTS);
        while let Ok((left, right)) = make(&mut p) {
            ends.extend([left, right]);
        }
        programs.push(Holder { p, consoles, ends });
    }
    c.check("programs hold more than 980 ends of channels")
        .equals(
            programs
                .iter()
                .map(|holder| holder.ends.len())
                .sum::<usize>()
                > 980,
            true,
        );
    programs
}

/// Prints the bytes of the heap that are in use, which `docs/status.md` states.
fn report_heap(what: &str) -> usize {
    let used = resources().1;
    println!("limits: heap with {what}: {used} of {HEAP_SIZE} bytes");
    used
}

fn queues(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    report_heap("the boot objects");
    let old = hold_channels(c, Proxy::channel);
    report_heap("old channels");
    drop(old);

    let mut programs = hold_channels(c, |p| create_pair(p, MESSAGE_LENGTH, 8));
    let empty = report_heap("new channels");
    let bytes = [0x5a; MESSAGE_LENGTH as usize];
    let mut is_every_send_done = true;
    for Holder { p, consoles, ends } in &mut programs {
        let copies: Vec<_> = consoles.iter().map(|&one| copying(one, READ)).collect();
        for &end in &*ends {
            for _ in 0..QUEUE_MESSAGES {
                is_every_send_done &= send(p, end, &bytes, &copies).is_ok();
            }
        }
    }
    let full = report_heap("new channels and full queues");
    c.check("all their queues fill up with messages of eight handles")
        .equals((is_every_send_done, full > empty), (true, true));

    // Two channels less leave four more places for objects.
    let Holder { p, ends, .. } = programs.first_mut().expect("a program");
    let is_busy = ends
        .iter()
        .all(|&end| send(p, end, b"", &[]) == Err(AxiomError::Busy));
    for end in ends.drain(..4) {
        p.close(end).expect("close");
    }
    let (mut q, grants) = current(&[(boot.root, READ)]);
    c.check("and a program still starts beside them").equals(
        (
            is_busy,
            q.open(
                *grants.first().expect("one handle"),
                "bin",
                READ.bits().into(),
            )
            .is_ok(),
        ),
        (true, true),
    );
}

/// 1,024 ends with four messages of this length are the whole budget for the bytes
/// of messages, 1 MiB.
const MESSAGE_LENGTH: u32 = 256;

/// Bytes of one slab of process handle slots.
const TABLE: usize = 3 * 1024;
/// Bytes of a hole that is too small for it, but not for anything else.
const HOLE: usize = 2 * 1024;
/// Blocks of this size take the rest of the heap. What they leave free on both sides
/// of a hole does not make the hole large enough for a table.
const REST: usize = 500;

fn block(bytes: usize) -> Option<Vec<u8>> {
    let mut block = Vec::new();
    block.try_reserve_exact(bytes).ok()?;
    Some(block)
}

/// Adds blocks of `bytes` to `blocks` until the heap has no room for another one.
fn take_all(bytes: usize, blocks: &mut Vec<Vec<u8>>) {
    while let Some(block) = block(bytes) {
        blocks.push(block);
    }
}

/// The heap has holes of 2 KiB, and no more room.
struct Crowded {
    tables: Vec<Vec<u8>>,
    /// Takes the place of a program's image.
    image: Vec<u8>,
    _rest: Vec<Vec<u8>>,
}

impl Crowded {
    fn new(image: usize) -> Self {
        let mut tables = Vec::with_capacity(HEAP_SIZE / TABLE);
        let mut rest = Vec::with_capacity(HEAP_SIZE / REST);
        let image = block(image).expect("room for the image");
        take_all(TABLE, &mut tables);
        take_all(REST, &mut rest);

        // Neighbors would make one hole, so this takes every second block. It goes
        // from the end of the heap to its start. So the part finds the place of its
        // own block first, and not an earlier hole.
        tables.sort_unstable_by_key(|block| block.as_ptr());
        for step in 1..=16 {
            drop(tables.remove(tables.len() - 1 - step));
            rest.push(block(TABLE - HOLE).expect("a part of the block"));
        }
        Self {
            tables,
            image,
            _rest: rest,
        }
    }
}

/// The table is all that has no room, because a hole of its size is enough for the
/// same call.
fn no_table(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.root, READ)]);
    let root = *grants.first().expect("one handle");
    let program = p
        .open(root, "bin/hello", READ.bits().into())
        .expect("open a program");
    let size = p.stat(program).expect("stat").size;

    let mut heap = Crowded::new(super::to_usize(size));
    let before = resources();
    let made = UserContext::new().map(drop);
    c.check("a heap without room for a handle table refuses a process")
        .equals((made, resources()), (Err(FULL), before));
    heap.tables.pop().expect("a block");
    let before = resources();
    let made = UserContext::new().map(drop);
    c.check("which works with room for one table")
        .equals((made, resources()), (Ok(()), before));

    heap.tables
        .push(block(TABLE).expect("the place of the table"));
    heap.image = Vec::new();
    let before = resources();
    c.check("a program's spawn is refused in the same way")
        .equals(
            (p.spawn(program, &[], b""), resources()),
            (Err(FULL), before.clone()),
        );
    heap.tables.pop().expect("a block");
    let child = p.spawn(program, &[], b"").expect("room for one table");
    c.check("and works in the same way")
        .equals((p.wait(child).is_ok(), p.close(child)), (true, Ok(())));
}

/// Bytes of the smallest blocks that fill the heap. The record of a thread needs more
/// than two of them, and that of a process too.
const CRUMB: usize = 64;

/// The heap has no room for the record of a thread or of a process.
struct Full {
    tables: Vec<Vec<u8>>,
    /// Neighbors, in the place of one table. Each one that goes makes the same hole
    /// larger.
    crumbs: Vec<Vec<u8>>,
    _rest: Vec<Vec<u8>>,
}

impl Full {
    fn new() -> Self {
        let mut tables = Vec::with_capacity(HEAP_SIZE / TABLE);
        let mut crumbs = Vec::with_capacity(TABLE / CRUMB);
        let mut rest = Vec::with_capacity(HEAP_SIZE / REST);
        take_all(TABLE, &mut tables);
        for bytes in [REST, REST / 3, CRUMB] {
            take_all(bytes, &mut rest);
        }

        drop(tables.pop().expect("a block"));
        take_all(CRUMB, &mut crumbs);
        Self {
            tables,
            crumbs,
            _rest: rest,
        }
    }
}

/// The heap has no room for the record of a thread, which `thread_create` makes after
/// it has taken a kernel stack. The creation of a process makes one too, after its
/// table, its stack, and its address space.
fn no_record(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let mut heap = Full::new();
    let before = resources();
    c.check("a heap without room for its record refuses a thread")
        .equals((p.create_thread(), resources()), (Err(FULL), before));
    let fault_crumbs = size_of::<Saved>().div_ceil(CRUMB);
    heap.crumbs.truncate(heap.crumbs.len() - fault_crumbs);
    let before = resources();
    c.check("room for only the fault allocation still refuses a thread")
        .equals((p.create_thread(), resources()), (Err(FULL), before));

    // The allocator refuses a hole whose rest cannot hold its two-word list entry.
    let thread_crumbs = (size_of::<Thread>() + 2 * size_of::<usize>()).div_ceil(CRUMB);
    heap.crumbs.truncate(heap.crumbs.len() - thread_crumbs);
    let thread = p
        .create_thread()
        .expect("room for a thread and its fault record");
    c.check("room for both allocations creates a thread")
        .equals(p.close(thread), Ok(()));

    // Each step has room for less than half a record more than the last one. So the
    // creation stops at each record.
    drop(heap);
    let mut heap = Full::new();
    heap.tables.pop().expect("a block");
    let mut refusals = 0;
    loop {
        let before = resources();
        match UserContext::new().map(drop) {
            Ok(()) => break,
            Err(error) => assert_eq!((error, resources()), (FULL, before), "step {refusals}"),
        }
        refusals += 1;
        heap.crumbs.pop().expect("a block");
    }
    // The process also gained the standing-thread list and its binding. One
    // crumb covers those fields and the growth of the thread object.
    let extra = fault_crumbs + 1;
    c.check("a process needs room for its records too, and no refusal leaves anything")
        .equals(
            ((7 + extra..20 + extra).contains(&refusals), refusals),
            (true, refusals),
        );
}
