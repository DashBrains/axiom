//! How many entries there can be. Each process has its own part of them.

use abi::wait_set::{MAX_CAPACITY, PROCESS_ENTRIES};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

use super::{
    Checks, SETTLED, add, close, create, entries, entry, new_set, paused, remove, try_add,
};
use crate::tests::hooks::{Fillers, resources};
use crate::tests::msg::{current, handle};
use crate::tests::processes::{hold, id};
use crate::tests::proxy::{Proxy, raw};

const FULL: AxiomError = AxiomError::OutOfMemory;

pub(super) fn each(c: &mut Checks) {
    of_an_object(c);
    of_one_object_across_processes(c);
    of_a_set(c);
    of_the_tables(c);
    of_all(c);
}

/// Four entries of one process for one object, in all its sets.
fn of_an_object(c: &mut Checks) {
    let (target, _) = current(&[]);
    let mut programs = [current(&[]).0, current(&[]).0];
    let mut first_numbers = Vec::new();
    for (p, name) in programs.iter_mut().zip([
        "a program has four entries for one object, in all its sets and with all its handles",
        "and so has a second program",
    ]) {
        let handles = [hold(p, &target), hold(p, &target)];
        let sets = [new_set(p, 8), new_set(p, 8)];
        let mut results = Vec::new();
        for at in 0..5 {
            let (set, handle) = (sets[at % 2], handles[at / 2 % 2]);
            results.push(try_add(p, set, entry(handle, 0, SETTLED)));
        }
        // A paused entry counts too.
        let pause = try_add(p, sets[0], paused(entry(handles[0], 0, SETTLED)));
        c.check(name).equals(
            (
                results.iter().filter(|result| result.is_ok()).count(),
                results[4],
                pause,
            ),
            (4, Err(FULL), Err(FULL)),
        );
        first_numbers.push((sets[0], handles[0], results[0].expect("an entry")));
    }

    let [p, _] = &mut programs;
    let (set, handle, number) = first_numbers[0];
    remove(p, (set, number)).expect("remove");
    c.check("a removed entry makes room for one").equals(
        [(); 2].map(|()| try_add(p, set, entry(handle, 0, SETTLED)).is_ok()),
        [true, false],
    );

    // Both programs did the same, so their handles have the same numbers.
    let same = first_numbers[1].1 == handle;
    let [p, second] = &mut programs;
    close(p, handle);
    let target = [id(&target)];
    c.check("a closed handle takes no entry of a program that has the same number")
        .equals(
            (same, entries(id(p), &target), entries(id(second), &target)),
            (true, 2, 4),
        );
}

/// 128 watchers across 32 processes cap one object; a 33rd process gets OutOfMemory.
fn of_one_object_across_processes(c: &mut Checks) {
    use abi::process::{Name, ProcessRequest};
    use abi::{ObjectKind, Rights};
    use handle_table::Access;
    use wait_set::{MAX_OBJECT_WATCHERS, Watch};

    use crate::objects::{self, wait_set as sets};
    use crate::process::{self, EmptyProcess};

    let (target, _) = current(&[]);
    let target_id = id(&target);
    let (mut watcher, _) = current(&[]);
    let h = hold(&watcher, &target);
    let set = new_set(&mut watcher, 4);

    let request = ProcessRequest {
        job: 0,
        fault_port: 0,
        version: abi::version::CURRENT,
        flags: 0,
        name: Name::EMPTY,
    };
    let mut owners = Vec::with_capacity(MAX_OBJECT_WATCHERS / 4);
    let mut first_entry = None;
    for _ in 0..(MAX_OBJECT_WATCHERS / 4) {
        let mut draft = EmptyProcess::new(request).expect("empty watcher owner");
        let created = objects::with_objects(|arena, kernel| {
            EmptyProcess::ensure_room(arena, kernel).expect("kernel handles");
            let created = draft.publish((arena, kernel), None);
            let (_, _, owner_id) = kernel.resolve(created.process).expect("owner");
            let (set_id, watch_handle) =
                process::with_handles(arena, owner_id, |arena, handles| {
                    arena.retain(target_id).expect("retain target");
                    let watch_handle = handles
                        .insert(Access::new(ObjectKind::Process, Rights::READ), target_id)
                        .expect("insert watched handle");
                    let set_handle = sets::create(arena, handles, (owner_id, 4)).expect("set");
                    let (_, _, set_id) = handles.resolve(set_handle).expect("set id");
                    Ok::<_, AxiomError>((set_id, watch_handle))
                })
                .expect("prepare owner set");
            let watch = Watch {
                object: target_id,
                handle: watch_handle,
                key: 0,
                conditions: Some(SETTLED),
                is_once: false,
                is_polled: false,
            };
            for _ in 0..4 {
                let number = sets::add(arena, set_id, (watch, false)).expect("add watcher");
                if first_entry.is_none() {
                    first_entry = Some((set_id, number));
                }
            }
            created
        });
        owners.push(created);
    }

    c.check("the 129th watcher on one object returns OutOfMemory across processes")
        .equals(
            (
                try_add(&mut watcher, set, entry(h, 0, SETTLED)),
                try_add(&mut watcher, set, paused(entry(h, 0, SETTLED))),
            ),
            (Err(FULL), Err(FULL)),
        );

    let (first_set, first_number) = first_entry.expect("first watcher");
    objects::with_objects(|arena, _| {
        assert!(sets::remove(arena, (first_set, first_number)));
    });
    c.check("removing one watcher opens room for one more up to 128")
        .equals(
            [(); 2].map(|()| try_add(&mut watcher, set, entry(h, 0, SETTLED)).is_ok()),
            [true, false],
        );

    for owner in owners {
        objects::close_kernel_handle(owner.process).expect("close watcher owner");
        objects::close_kernel_handle(owner.address_space).expect("close watcher space");
    }
}

/// A set has room for its capacity.
fn of_a_set(c: &mut Checks) {
    let (target, _) = current(&[]);
    let (mut p, _) = current(&[]);
    let set = new_set(&mut p, 2);
    let watched = entry(hold(&p, &target), 0, SETTLED);
    let first = add(&mut p, set, watched);
    add(&mut p, set, watched);
    let refused = try_add(&mut p, set, watched);
    remove(&mut p, (set, first)).expect("remove");
    c.check("a set has as many entries as its capacity").equals(
        (refused, try_add(&mut p, set, watched).is_ok()),
        (Err(FULL), true),
    );
}

/// No free object, and no free handle. The refused call leaves nothing.
fn of_the_tables(c: &mut Checks) {
    let (mut p, _) = current(&[]);
    let fillers = Fillers::new();
    let before = resources();
    let refused = create(&mut p, MAX_CAPACITY);
    c.check("no set without a free object")
        .equals((refused, resources()), (Err(FULL), before));
    drop(fillers);

    let own = new_set(&mut p, 1);
    let copy = [raw(own), abi::wait_set::RIGHTS.bits().into(), 0, 0, 0];
    crate::process::refuse_handle_growth(p.process(), true);
    let mut copies = Vec::new();
    while let Ok(copy) = p.call(syscall::DUPLICATE, copy) {
        copies.push(handle(copy));
    }
    let before = resources();
    let refused = create(&mut p, 1);
    c.check("nor without a free handle")
        .equals((refused, resources()), (Err(FULL), before));
    copies.truncate(3);
    for copy in copies {
        close(&mut p, copy);
    }
    let rest = PROCESS_ENTRIES - MAX_CAPACITY - 1;
    c.check("and the refused calls took no room").equals(
        [MAX_CAPACITY, rest, 1].map(|capacity| create(&mut p, capacity).is_ok()),
        [true, true, false],
    );
}

/// Takes all the entries that a process can have.
fn take_all(p: &mut Proxy) -> [Handle; 3] {
    [MAX_CAPACITY, MAX_CAPACITY - 1, 1].map(|capacity| new_set(p, capacity))
}

/// 2,048 entries of one process, and 8,192 of all.
fn of_all(c: &mut Checks) {
    let mut programs: Vec<_> = (0..5).map(|_| current(&[]).0).collect();
    let (last, first) = programs.split_last_mut().expect("programs");
    let mut refused = Vec::new();
    let mut sets = Vec::new();
    for p in first {
        sets.push(take_all(p));
        refused.push(create(p, 1));
    }
    c.check("each of four programs has 2,048 entries and not one more")
        .equals(refused, alloc::vec![Err(FULL); 4]);
    c.check("a fifth one finds none left")
        .equals(create(last, 1), Err(FULL));

    close(&mut programs[0], sets[0][2]);
    let [first, .., last] = &mut programs[..] else {
        panic!("five programs");
    };
    c.check("the one that a closed set gives back is for any program")
        .equals(
            [create(last, 1).is_ok(), create(first, 1).is_ok()],
            [true, false],
        );
}
