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
use abi::fs::{CREATE, DIRECTORY, EXCLUSIVE};
use abi::memory::{MapRequest, Permissions};
use abi::process::{ExitStatus, Name, ProcessCreated, ProcessRequest};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use handle_table::SLAB_SLOTS;

use super::msg::{
    ALL, COPY, READ, WRITE, connect, copying, create_pair, current, handle, holds, moving, poll,
    receive, send, wait_args,
};
use crate::arch::paging::PageChange;
use crate::console::println;
use crate::memory::frame::FRAME_BYTES;
use crate::memory::{self, heap};
use crate::objects::{
    self, BOOT_OBJECT_SLOTS, OBJECT_LIMIT, ObjectArena, PROCESS_BYTES, Process, Thread,
    fault_port::Saved, reaper,
};
use crate::process::usermode::UserContext;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    Fillers, LaterSlab, PATIENCE_TICKS, has_stopped, resources_and_job as resources, turns_until,
    warm_up,
};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::smp_fixture::cpu;
use heap::BOOT_HEAP_BYTES;
use mapping_table::Span;
use object_arena::ObjectId;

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
    single_slab_withdrawal(&mut c);
    later_slab_withdrawal(&mut c);
    heap_growth();
    c.finish();
}

static HEAP_RACE: AtomicUsize = AtomicUsize::new(0);
const RACE_CPUS: usize = 0b1111;
const RACE_ARMED: usize = 0b1_0000;

pub(crate) fn at_heap_growth() {
    let here = 1 << crate::arch::cpu_index().get();
    if HEAP_RACE.load(Ordering::Acquire) == 0 {
        return;
    }
    HEAP_RACE.fetch_or(here, Ordering::AcqRel);
    let deadline = clock::ticks() + PATIENCE_TICKS;
    while HEAP_RACE.load(Ordering::Acquire) & RACE_CPUS != RACE_CPUS {
        assert!(clock::ticks() < deadline, "four CPUs reach heap growth");
        core::hint::spin_loop();
    }
}

fn heap_growth() {
    let limit = memory::test_heap_partial_growth_rollback();
    println!("limits: heap_partial_growth_rollback and heap_growth_keeps_emergency_reserve passed");
    let before = memory::stats().expect("heap stats");
    let too_large = limit - before.heap_used + 1;
    assert_eq!(
        heap::provision(too_large, || block(too_large).ok_or(FULL)),
        Err(FULL)
    );
    assert_eq!(
        memory::stats().expect("heap stats").heap_size,
        before.heap_size
    );
    heap_race();
    range_growth();
    ramfs_growth();
    saturated_exit(limit);
}

fn heap_race() {
    if crate::arch::testing::apic_id(cpu(3)).is_none() {
        return;
    }
    let mut callers = [0, 1, 2, 3].map(|index| {
        let ((proxy, _), placement) = Proxy::on_cpu(cpu(index), &[]);
        (proxy, placement)
    });
    let mut pressure = Vec::with_capacity(BOOT_HEAP_BYTES / REST + 64);
    take_all(REST, &mut pressure);
    let before = memory::stats().expect("heap stats").heap_size;
    HEAP_RACE.store(RACE_ARMED, Ordering::Release);
    for (caller, _) in &mut callers {
        caller.post(
            syscall::MEMORY_CREATE,
            [2048 * PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
        );
    }
    assert!(turns_until(|| callers
        .iter()
        .all(|(caller, _)| caller.is_done())));
    assert_eq!(HEAP_RACE.swap(0, Ordering::AcqRel), RACE_ARMED | RACE_CPUS);
    drop(pressure);
    assert_eq!(
        memory::stats().expect("heap stats").heap_size,
        before + heap::EXTENT_BYTES
    );
    resources();
    for (index, (caller, placement)) in callers.iter_mut().enumerate() {
        let object = handle(caller.finish().expect("memory object"));
        placement.set(cpu((index + 1) % 4));
        let space = own_space(caller);
        let span = Span::new(MAP_AT, PAGE).expect("one page");
        assert_eq!(map_pages(caller, (space, object), span), Ok(MAP_AT));
        caller
            .call(syscall::MEMORY_INFO, [raw(object), MAP_AT, 0, 0, 0])
            .expect("write from a different CPU");
        placement.set(cpu(index));
        caller.read_around(MAP_AT, MAP_AT);
        assert!(
            caller
                .call(syscall::MEMORY_INFO, [raw(object), DATA, 0, 0, 0])
                .is_ok()
        );
        assert_eq!(caller.found(), 2048 * PAGE);
        caller.close(space).expect("close observation handle");
        caller.close(object).expect("release the pages");
    }
    println!("limits: four CPUs grew the heap together");
}

const MAP_AT: u64 = abi::user::WINDOW_START + 0x3000_0000;

fn own_space(p: &mut Proxy) -> Handle {
    handle(
        p.call(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .expect("address space"),
    )
}

fn map_pages(
    p: &mut Proxy,
    (space, object): (Handle, Handle),
    span: Span,
) -> Result<u64, AxiomError> {
    let request = MapRequest {
        object: raw(object),
        length: span.length(),
        address: span.start(),
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    p.write(DATA, &request.encode());
    p.call(syscall::ADDRESS_SPACE_MAP, [raw(space), DATA, 0, 0, 0])
}

fn range_growth() {
    let (mut p, _) = current(&[]);
    let request = ProcessRequest {
        job: 0,
        fault_port: 0,
        version: abi::version::CURRENT,
        flags: 0,
        name: Name::EMPTY,
    };
    p.write(PATH_A, &request.encode());
    p.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0])
        .expect("empty address space");
    let mut result = [0; ProcessCreated::SIZE];
    p.read(PATH_B, &mut result);
    let child = ProcessCreated::decode(&result).expect("process handles");
    let object = handle(
        p.call(
            syscall::MEMORY_CREATE,
            [PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
        )
        .expect("memory object"),
    );

    let pressure = Crumbs::fill();
    let before = memory::stats().expect("heap stats").heap_size;
    let span = Span::new(MAP_AT, PAGE).expect("one page");
    let fixed = memory::FixedHeap::new();
    assert_eq!(
        map_pages(&mut p, (child.address_space, object), span),
        Err(FULL)
    );
    drop(fixed);
    assert_eq!(
        map_pages(&mut p, (child.address_space, object), span),
        Ok(MAP_AT)
    );
    assert_eq!(
        memory::stats().expect("heap stats").heap_size,
        before + heap::EXTENT_BYTES
    );
    drop(pressure);
    p.close(child.address_space)
        .expect("close empty space handle");
    p.close(child.process).expect("end the mapped process");
    p.close(object).expect("close the memory object");
    println!("limits: user range preparation grew the heap");
}

fn ramfs_growth() {
    let root = objects::boot_handles().expect("boot handles").root;
    let (mut p, grants) = current(&[(root, READ | WRITE)]);
    let root = *grants.first().expect("root grant");
    for dir in ["heap-open", "heap-mkdir", "heap-rename"] {
        p.mkdir(root, dir).expect("fixture directory");
    }
    let writable = u64::from((READ | WRITE).bits()) | CREATE | EXCLUSIVE;
    let check_growth = |operation: &mut dyn FnMut() -> Result<(), AxiomError>| {
        let pressure = Crumbs::fill();
        let before = memory::stats().expect("heap stats").heap_size;
        let fixed = memory::FixedHeap::new();
        assert_eq!(operation(), Err(FULL));
        drop(fixed);
        operation().expect("the operation succeeds once growth is enabled");
        assert_eq!(
            memory::stats().expect("heap stats").heap_size,
            before + heap::EXTENT_BYTES
        );
        drop(pressure);
    };
    let mut file = None;
    check_growth(&mut || {
        p.open(root, "heap-open/file", writable)
            .map(|opened| file = Some(opened))
    });
    let file = file.expect("created file");
    check_growth(&mut || {
        p.write(DATA, b"heap");
        p.call(syscall::WRITE, [raw(file), DATA, 4, 0, 0])
            .map(|written| assert_eq!(written, 4))
    });
    assert_eq!(p.stat(file).expect("file size").size, 4);
    check_growth(&mut || p.mkdir(root, "heap-mkdir/child"));
    check_growth(&mut || p.rename(root, "heap-open/file", "heap-rename/file"));
    p.close(file).expect("close file");
    p.unlink(root, "heap-rename/file").expect("remove file");
    for dir in ["heap-mkdir/child", "heap-open", "heap-mkdir", "heap-rename"] {
        p.rmdir(root, dir).expect("remove fixture directory");
    }
    println!("limits: RAMFS mutations grew the heap");
}

fn saturated_exit(limit: usize) {
    let (mut p, _) = current(&[]);
    let (mut next, _) = current(&[]);
    let object = handle(
        p.call(
            syscall::MEMORY_CREATE,
            [8192 * PAGE, (READ | WRITE | COPY).bits().into(), 0, 0, 0],
        )
        .expect("process holds a large memory object through exit"),
    );
    let space = own_space(&mut p);
    let span = Span::new(MAP_AT, 8192 * PAGE).expect("large mapping");
    assert_eq!(map_pages(&mut p, (space, object), span), Ok(MAP_AT));
    let (writer, reader) = connect(&mut p, &mut next);
    for _ in 0..SLAB_SLOTS {
        p.duplicate(object, READ)
            .expect("live handle in a later slab");
    }
    send(&mut p, writer, b"unread", &[]).expect("live queued message");
    let next_space = own_space(&mut next);
    let next_object = handle(
        next.call(
            syscall::MEMORY_CREATE,
            [PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
        )
        .expect("mapping source"),
    );
    let mut blocks = Vec::with_capacity(limit / TABLE);
    let mut taken = Vec::with_capacity(super::to_usize(
        memory::stats().expect("memory stats").usable_frames,
    ));
    while let Ok(block) = heap::provision(TABLE, || block(TABLE).ok_or(FULL)) {
        blocks.push(block);
    }
    assert_eq!(memory::stats().expect("heap stats").heap_size, limit);
    let crumbs = Crumbs::fill();
    assert_eq!(next.create_thread(), Err(FULL));

    while let Ok(frame) = memory::allocate_frame() {
        assert!(taken.len() < taken.capacity(), "the frame list is prepaid");
        taken.push(frame);
    }
    let exhausted = memory::stats().expect("memory stats");
    assert_eq!(
        exhausted.usable_frames - exhausted.frames_in_use - exhausted.promised_frames,
        260
    );
    let span = Span::new(MAP_AT, PAGE).expect("fresh page table");
    assert_eq!(
        map_pages(&mut next, (next_space, next_object), span),
        Err(FULL)
    );
    memory::dma::allocate().expect("DMA can take a reserved frame");
    p.post(syscall::EXIT, [5, 0, 0, 0, 0]);
    assert!(turns_until(|| has_stopped(p.slot())));
    while reaper::has_work() {
        reaper::run();
    }
    assert_eq!(p.end(), UserReturn::Exited(5));
    let after_exit = memory::stats().expect("memory stats");
    assert!(exhausted.frames_in_use + 1 - after_exit.frames_in_use >= 8192);
    assert_eq!(
        poll(&mut next, reader, Conditions::CLOSED),
        holds(Conditions::CLOSED)
    );
    assert_eq!(after_exit.heap_size, limit);
    memory::give_back(taken);
    drop(blocks.pop().expect("a table-sized allocation"));
    let made = next.create_thread().expect("allocation after release");
    next.close(made).expect("release the object");
    drop((blocks, crumbs));
    resources();
    println!("limits: heap cap, saturated process exit, and reuse passed");
}

// Disabled outside the two-CPU growth fixture. The first entrant waits
// without holding OBJECTS until the other CPU reaches the same syscall.
static CHANNEL_RACE: AtomicUsize = AtomicUsize::new(usize::MAX);

pub(crate) fn race_channel_create() {
    if CHANNEL_RACE
        .try_update(Ordering::AcqRel, Ordering::Acquire, |arrivals| {
            (arrivals < 2).then(|| arrivals + 1)
        })
        .is_ok()
    {
        let deadline = clock::ticks() + PATIENCE_TICKS;
        while CHANNEL_RACE.load(Ordering::Acquire) < 2 {
            assert!(
                clock::ticks() < deadline,
                "both CPUs reach channel creation"
            );
            core::hint::spin_loop();
        }
    }
}

fn backing() -> (usize, usize) {
    objects::with_objects(|arena, _| (arena.capacity(), arena.slab_stages))
}

fn behind(p: &Proxy, handle: Handle) -> ObjectId {
    let pid = process::object_id(p.process()).expect("proxy process");
    objects::with_objects(|arena, _| {
        process::process_ref(arena, pid)
            .expect("process")
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("live handle")
            .2
    })
}

fn arena_growth(c: &mut Checks) {
    let concurrent = [cpu(1), cpu(2)]
        .into_iter()
        .all(|cpu| crate::arch::testing::apic_id(cpu).is_some());
    let make = |cpu| {
        if concurrent {
            let ((p, _), placement) = Proxy::on_cpu(cpu, &[]);
            (p, Some(placement))
        } else {
            (current(&[]).0, None)
        }
    };
    let (mut p, _first_cpu) = make(cpu(1));
    let (mut q, _second_cpu) = make(cpu(2));
    let one_free = Fillers::leaving(1);
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });

    let slab_hole = block(ObjectArena::SLAB_BYTES).expect("space for exactly one new slab");
    let heap = Full::new(1);
    assert!(block(CRUMB).is_none(), "no room for a channel queue");
    drop(slab_hole);
    let original_backing = backing();
    let before = resources();
    let marker = [0x5a; abi::channel::ChannelPair::SIZE];
    p.write(DATA, &marker);
    let refused = p.call(syscall::CHANNEL_CREATE, [1, 0, DATA, 0, 0]);
    let mut output = [0; abi::channel::ChannelPair::SIZE];
    p.read(DATA, &mut output);
    c.check("arena_reservation_rollback").equals(
        (refused, output, resources(), backing()),
        (
            Err(FULL),
            marker,
            before,
            (original_backing.0, original_backing.1 + 1),
        ),
    );
    drop(heap);

    let before = resources();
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
    assert_eq!((refused, output, resources()), (Err(FULL), marker, before));

    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    let stages = backing().1;
    if concurrent {
        CHANNEL_RACE.store(0, Ordering::Release);
    }
    let args = [1, 0, DATA, 0, 0];
    p.post(syscall::CHANNEL_CREATE, args);
    q.post(syscall::CHANNEL_CREATE, args);
    assert!(turns_until(|| p.is_done() && q.is_done()));
    assert_eq!((p.finish(), q.finish()), (Ok(0), Ok(0)));
    if concurrent {
        assert_eq!(CHANNEL_RACE.swap(usize::MAX, Ordering::AcqRel), 2);
    }

    let mut ids = [0; 4];
    let (left, right) = ids.split_at_mut(2);
    for (proxy, slots) in [(&mut p, left), (&mut q, right)] {
        let mut bytes = [0; abi::channel::ChannelPair::SIZE];
        proxy.read(DATA, &mut bytes);
        let ([first, second], []) = bytes.as_chunks::<8>() else {
            panic!("two handles in the pair");
        };
        let pair = [*first, *second].map(|word| handle(u64::from_le_bytes(word)));
        for (handle, id) in pair.into_iter().zip(slots) {
            *id = behind(proxy, handle).index();
            proxy.close(handle).expect("close the end");
        }
    }
    ids.sort_unstable();
    c.check("arena_cross_1024").equals(
        (ids, backing()),
        ([1023, 1024, 1025, 1026], (1280, stages + 1)),
    );
    resources();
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
        (OBJECT_LIMIT, Err(FULL), full.clone()),
    );
    let space = p
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .expect("the address space already has an object slot");
    p.close(handle(space))
        .expect("close the address space handle");
    assert_eq!(resources(), full);
    let (&last, rest) = ids.split_last().expect("filler at the limit");
    objects::release(&[last]);
    let new = p
        .call(syscall::FAULT_PORT_CREATE, [0; 5])
        .expect("reuse the last place");
    let replacement = behind(&p, handle(new));
    c.check("the same place has another generation").equals(
        (
            replacement.index(),
            replacement.generation(),
            live_objects(),
        ),
        (last.index(), last.generation() + 1, OBJECT_LIMIT),
    );
    p.close(handle(new)).expect("close the replacement");
    objects::release(rest);
    resources();
}

fn single_slab_withdrawal(c: &mut Checks) {
    let (mut owner, _) = current(&[]);
    let (mut peer, _) = current(&[]);

    // First pair: both ends in owner, plus repeated handles of different rights.
    let (left, right) = create_pair(&mut owner, 1, 0).expect("both ends in one table");
    owner.duplicate(left, WRITE).expect("copy writer of left");
    owner.duplicate(right, WRITE).expect("copy writer of right");

    // A legacy channel and a wait set between two native pairs.
    owner.call(syscall::CHANNEL, [0; 5]).expect("legacy pair");
    let set = handle(
        owner
            .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("wait set between pairs"),
    );

    // Second pair and a write-only handle whose reader stays live in peer.
    let (end, other_end) = connect(&mut owner, &mut peer);
    owner
        .duplicate(end, WRITE)
        .expect("copy writer of connected end");
    let (peer_read, peer_opposite) = create_pair(&mut peer, 1, 0).expect("peer pair");
    send(&mut peer, other_end, b"", &[copying(peer_read, WRITE)]).expect("send write-only handle");
    let (_, received, _) = receive(&mut owner, end, 0, 1).expect("receive write-only handle");
    let writer_only = handle(received.first().expect("received write-only handle").handle);

    let local = [left, right].map(|end| behind(&owner, end));
    let end_id = behind(&owner, end);
    let peer_read_id = behind(&owner, writer_only);
    let set_id = behind(&owner, set);
    let pid = process::object_id(owner.process()).expect("proxy process");
    objects::with_objects(|arena, _| {
        process::with_handles(arena, pid, |_, handles| {
            assert_eq!(handles.capacity(), SLAB_SLOTS);
            Ok::<_, AxiomError>(())
        })
        .expect("single-slab handle table");
    });

    owner.post(syscall::EXIT, [0; 5]);
    assert!(turns_until(|| has_stopped(owner.slot())));
    let mut withdrawn = None;
    for _ in 0..8 {
        reaper::run_one_step();
        withdrawn = objects::with_objects(|arena, _| {
            let channel = |id| {
                arena
                    .get(id)
                    .expect("endpoint still has handles")
                    .as_channel()
                    .expect("channel")
            };
            if channel(end_id).has_writer() {
                return None;
            }
            let local_closed = local
                .into_iter()
                .all(|id| !channel(id).has_writer() && !channel(id).has_reader());
            let peer_reader_kept =
                channel(peer_read_id).has_reader() && channel(peer_read_id).has_writer();
            let set_closed = arena
                .get_mut(set_id)
                .expect("set")
                .as_wait_set_mut()
                .expect("wait set")
                .entries
                .is_closed();
            Some((
                arena.references(end_id),
                local_closed,
                peer_reader_kept,
                set_closed,
            ))
        });
        if withdrawn.is_some() {
            break;
        }
    }
    c.check("single-slab withdrawal keeps peer reader and clears all repeated rights")
        .equals(withdrawn, Some((Ok(2), true, true, true)));
    assert_eq!(owner.end(), UserReturn::Exited(0));
    c.check("the peer sees the withdrawn channel and keeps its own pair open")
        .equals(
            (
                poll(&mut peer, other_end, Conditions::CLOSED),
                poll(&mut peer, peer_opposite, Conditions::CLOSED),
            ),
            (holds(Conditions::CLOSED), Err(AxiomError::TimedOut)),
        );
}

fn later_slab_withdrawal(c: &mut Checks) {
    let (mut owner, _) = current(&[]);
    let (mut peer, _) = current(&[]);
    let _lower = LaterSlab::fill();
    let (left, right) = create_pair(&mut owner, 1, 0).expect("both ends in one table");
    owner.duplicate(left, WRITE).expect("copy just the writer");
    let set = handle(
        owner
            .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("set between pairs"),
    );
    let (end, other_end) = connect(&mut owner, &mut peer);
    owner.duplicate(end, WRITE).expect("first writer copy");
    let port = handle(
        owner
            .call(syscall::FAULT_PORT_CREATE, [0; 5])
            .expect("port"),
    );
    let (end_id, port_id) = (behind(&owner, end), behind(&owner, port));
    let local = [left, right].map(|end| behind(&owner, end));
    let set = behind(&owner, set);
    assert!(
        [end_id, port_id]
            .into_iter()
            .all(|id| usize::from(id.index()) >= BOOT_OBJECT_SLOTS)
    );

    let pid = process::object_id(owner.process()).expect("proxy process");
    objects::with_objects(|arena, _| {
        process::with_handles(arena, pid, |arena, handles| {
            handles.ensure(arena, SLAB_SLOTS)
        })
        .expect("build the withdrawal index");
        arena.retain(port_id).expect("observe the withdrawn port");
    });
    owner.duplicate(end, WRITE).expect("second writer copy");

    owner.post(syscall::EXIT, [0; 5]);
    assert!(turns_until(|| has_stopped(owner.slot())));
    let mut withdrawn = None;
    for _ in 0..8 {
        reaper::run_one_step();
        withdrawn = objects::with_objects(|arena, _| {
            let channel = |id| {
                arena
                    .get(id)
                    .expect("endpoint still has handles")
                    .as_channel()
                    .expect("channel")
            };
            if channel(end_id).has_writer() {
                return None;
            }
            let local_closed = local.into_iter().all(|id| {
                let end = channel(id);
                !end.has_writer() && !end.has_reader()
            });
            let objects::Object::FaultPort(port) = arena.get(port_id).expect("retained port")
            else {
                panic!("fault port");
            };
            let port_closed = port.receiver_withdrawn();
            let set_closed = arena
                .get_mut(set)
                .expect("set")
                .as_wait_set_mut()
                .expect("wait set")
                .entries
                .is_closed();
            Some((
                arena.references(end_id),
                port_closed,
                local_closed,
                set_closed,
            ))
        });
        if withdrawn.is_some() {
            break;
        }
    }
    c.check("later slab rights go together before individual handles")
        .equals(withdrawn, Some((Ok(3), true, true, true)));
    assert_eq!(owner.end(), UserReturn::Exited(0));
    c.check("the peer sees the withdrawn channel").equals(
        poll(&mut peer, other_end, Conditions::CLOSED),
        holds(Conditions::CLOSED),
    );
    objects::release(&[port_id]);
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
            p.call(syscall::ADDRESS_SPACE_SELF, [0; 5])
                .map(|space| p.close(handle(space))),
        ],
        [Ok(Ok(())); 3],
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
    println!("limits: heap with {what}: {used} of {BOOT_HEAP_BYTES} bytes");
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
    _fixed: memory::FixedHeap,
}

impl Crowded {
    fn new(image: usize) -> Self {
        let mut tables = Vec::with_capacity(BOOT_HEAP_BYTES / TABLE);
        let mut rest = Vec::with_capacity(BOOT_HEAP_BYTES / REST);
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
            _fixed: memory::FixedHeap::new(),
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

type CrumbLink = Option<alloc::boxed::Box<[Crumb; 1]>>;

struct Crumb {
    next: CrumbLink,
    _bytes: [u8; CRUMB - size_of::<CrumbLink>()],
}

// The links live in the allocations themselves. An auxiliary vector might
// need to grow after the heap only has isolated 64-byte holes.
struct Crumbs(CrumbLink);

impl Crumbs {
    fn fill() -> Self {
        let mut crumbs = Self(None);
        loop {
            let mut allocation = Vec::new();
            if allocation.try_reserve_exact(1).is_err() {
                return crumbs;
            }
            allocation.push(Crumb {
                next: crumbs.0.take(),
                _bytes: [0; CRUMB - size_of::<CrumbLink>()],
            });
            let Ok(crumb) = allocation.into_boxed_slice().try_into() else {
                panic!("one pressure allocation");
            };
            crumbs.0 = Some(crumb);
        }
    }
}

impl Drop for Crumbs {
    fn drop(&mut self) {
        while let Some(mut crumb) = self.0.take() {
            let [crumb] = crumb.as_mut();
            self.0 = crumb.next.take();
        }
    }
}

/// The heap has no room for the record of a thread or of a process.
struct Full {
    tables: Vec<Vec<u8>>,
    /// Neighboring blocks in the space of the freed tables. Releasing one
    /// grows its hole by one crumb.
    crumbs: Vec<Vec<u8>>,
    _rest: Vec<Vec<u8>>,
    _fixed: memory::FixedHeap,
}

impl Full {
    fn new(crumb_tables: usize) -> Self {
        let mut tables = Vec::with_capacity(BOOT_HEAP_BYTES / TABLE);
        let mut crumbs = Vec::with_capacity(crumb_tables * (TABLE / CRUMB));
        let mut rest = Vec::with_capacity(BOOT_HEAP_BYTES / REST);
        take_all(TABLE, &mut tables);
        for bytes in [REST, REST / 3, CRUMB] {
            take_all(bytes, &mut rest);
        }

        for _ in 0..crumb_tables {
            drop(tables.pop().expect("a block"));
        }
        take_all(CRUMB, &mut crumbs);
        Self {
            tables,
            crumbs,
            _rest: rest,
            _fixed: memory::FixedHeap::new(),
        }
    }
}

/// The heap has no room for the record of a thread, which `thread_create` makes after
/// it has taken a kernel stack. The creation of a process makes one too, after its
/// table, its stack, and its address space.
fn no_record(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let mut heap = Full::new(1);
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
    let mut heap = Full::new(2);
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
    // The process and thread records include their prepaid reaper work.
    // The control and reply slots and the address-space control are separate.
    // Spare room in the table hole can absorb some crumbs, and the allocator
    // can need extra space for alignment and the free-list entries.
    let control_crumbs = (PROCESS_BYTES - size_of::<Process>()).div_ceil(CRUMB);
    let space_crumbs = (objects::address_space::ROOT_BYTES - FRAME_BYTES).div_ceil(CRUMB);
    let process_crumbs = (size_of::<Process>() + 2 * size_of::<usize>()).div_ceil(CRUMB);
    let needed = fault_crumbs + 1 + control_crumbs + space_crumbs + thread_crumbs + process_crumbs;
    c.check("a process needs room for its records too, and no refusal leaves anything")
        .equals(
            ((needed - 4..needed + 9).contains(&refusals), refusals),
            (true, refusals),
        );
}
