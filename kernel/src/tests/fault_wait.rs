//! `test-fault-wait`: a program touches a range that a change has not finished
//! (P5, ADR 0059).
//!
//! The kernel test carries the change out and gives the program a turn
//! between two groups of pages. A change gives up if the program ends.
//!
//! - **Allowed after the change:** the program waits, and goes on at the same
//!   instruction when the change is complete.
//! - **Not allowed after it:** the fault is real at once, also if a later change
//!   would allow the access.
//! - **Later changes:** the program waits for the end of one change only, and a
//!   program that only reads goes on while changes that allow it repeat.
//! - **Protect:** no page is writable while another one is executable.
//! - **Stops:** a mark ends the wait before the change is complete.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::Permissions;
use abi::{AxiomError, syscall};
use core::cell::Cell;
use mapping_table::{Mapping, Placement};
use object_arena::ObjectId;

use crate::arch::paging::UserAccess;
use crate::arch::testing::programs::{self, Program};
use crate::memory::{self, Pages};
use crate::objects::address_space::{self, CHANGE_GROUP, Change, NewMapping, Target};
use crate::objects::{self, with_objects};
use crate::process::usermode::{CODE_BASE, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    Space, exit_beside, has_stopped, is_waiting, registrations, resources, turn, turns_until,
    warm_up,
};
use crate::tests::mem_client::{ANY, FREE, PAGE};
use crate::tests::proxy::Proxy;
use crate::tests::smp_fixture::{Placement as CpuPlacement, cpu};

const NONE: Permissions = Permissions::NONE;
const R: Permissions = Permissions::READ;
const RW: Permissions = Permissions::READ_WRITE;
const RX: Permissions = Permissions::READ_EXECUTE;
/// A range of three groups, and its last page.
const SIZE: u64 = 3 * CHANGE_GROUP * PAGE;
const LAST: u64 = FREE + SIZE - PAGE;
/// The load and the store program end with this code, and the jump reaches a
/// `write` with a handle that does not exist.
const PASSED: UserReturn = UserReturn::Exited(0xdead);
const JUMPED: UserReturn = UserReturn::Exited(100 + AxiomError::InvalidHandle.code() as u64);
/// A code that no other end has.
const ENDED: u64 = 9;
/// Changes that repeat while a program reads.
const REPEATS: usize = 20;

pub(super) fn run() {
    let mut c = Checks::new("fault-wait");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        ("one change leaves nothing", one_change as fn(&mut Checks)),
        ("nor do later ones", later_changes),
        ("nor do changes that repeat", repeated_changes),
        ("nor do mixed permissions", mixed_permissions),
        ("nor a frame that is shown twice", shown_twice),
        ("nor does a stop", stops),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// A program that has not started, and an object of three groups whose first
/// and last page hold the test programs.
struct Victim {
    context: UserContext,
    space: Space,
    slot: usize,
    object: ObjectId,
}

impl Victim {
    /// `program` gets `address`, or for [`Program::Jump`] code there.
    fn new((program, address): (Program, u64)) -> Self {
        let context = UserContext::new().expect("context");
        let space = Space {
            id: context.space().expect("address space"),
            root: context.root().expect("address space"),
        };
        let slot = context.slot().expect("slot");
        let target = if program == Program::Jump {
            address + programs::offset(Program::Hello)
        } else {
            address
        };
        let entry = CODE_BASE + programs::offset(program);
        process::configure(context.handle(), entry, [target, 0, 0, 0]).expect("configure");

        let mut pages = Pages::new(SIZE / PAGE).expect("pages");
        for page in [0, SIZE - PAGE] {
            pages.write(page, programs::image()).expect("one page");
        }
        let mut pages = Some(pages);
        let object = with_objects(|arena, _| objects::insert_memory(arena, &mut pages))
            .expect("a memory object");
        Self {
            context,
            space,
            slot,
            object,
        }
    }

    fn start(&self) {
        process::start(self.context.handle()).expect("start");
    }

    fn begin_map(&self, permissions: Permissions) -> Change {
        let new = NewMapping {
            target: Target::At(FREE, Placement::InFree),
            length: SIZE,
            mapping: Mapping {
                object: self.object,
                offset: 0,
                permissions,
                maximum: ANY,
            },
        };
        with_objects(|arena, _| address_space::begin_map(arena, self.space.id, new))
            .ok()
            .expect("a free range")
    }

    fn map(&self, permissions: Permissions) {
        self.begin_map(permissions).complete(|| ()).expect("map");
    }

    fn begin_protect(&self, permissions: Permissions) -> Change {
        self.space.begin_protect((FREE, SIZE), permissions)
    }

    fn end(&self) -> UserReturn {
        self.context.wait().expect("the program ends")
    }
}

impl Drop for Victim {
    fn drop(&mut self) {
        objects::release(&[self.object]);
    }
}

/// What the kernel sees while the change goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum During {
    /// The program waits for the end of the change.
    Waits,
    /// The program has ended.
    Ends,
}

/// One access during one change: a name, the permissions before (or a new
/// mapping) and afterward (or an unmap), the program with its address, what it
/// does during the change, and whether the access works in the end.
type Case = (
    &'static str,
    (Option<Permissions>, Option<Permissions>),
    (Program, u64),
    (During, bool),
);

/// The program runs for the first time after the first group of pages.
fn one_change(c: &mut Checks) {
    use During::{Ends, Waits};
    use Program::{Jump, Load, Store};

    let cases: [Case; 12] = [
        (
            "a load from a range that is being mapped waits",
            (None, Some(R)),
            (Load, LAST),
            (Waits, true),
        ),
        (
            "a jump into one waits",
            (None, Some(RX)),
            (Jump, LAST),
            (Waits, true),
        ),
        (
            "a store to a range that becomes read-only is real at once",
            (None, Some(R)),
            (Store, LAST),
            (Ends, false),
        ),
        (
            "a store to a range that becomes writable waits",
            (Some(R), Some(RW)),
            (Store, LAST),
            (Waits, true),
        ),
        (
            "a load from one that gets its first permissions waits",
            (Some(NONE), Some(R)),
            (Load, LAST),
            (Waits, true),
        ),
        (
            "a jump into data that becomes code waits",
            (Some(RW), Some(RX)),
            (Jump, FREE),
            (Waits, true),
        ),
        (
            "a store to it is real at once",
            (Some(RW), Some(RX)),
            (Store, FREE),
            (Ends, false),
        ),
        (
            "a load from it needs no wait",
            (Some(RW), Some(RX)),
            (Load, FREE),
            (Ends, true),
        ),
        (
            "a store after WRITE was taken away is real at once",
            (Some(RW), Some(R)),
            (Store, FREE),
            (Ends, false),
        ),
        (
            "a load after READ was taken away is real at once",
            (Some(R), Some(NONE)),
            (Load, FREE),
            (Ends, false),
        ),
        (
            "a load from a range that is being unmapped is real at once",
            (Some(R), None),
            (Load, FREE),
            (Ends, false),
        ),
        (
            "a load beside the range is real at once",
            (None, Some(R)),
            (Load, FREE + SIZE),
            (Ends, false),
        ),
    ];
    for case in cases {
        in_one_change(c, case);
    }

    let victim = Victim::new((Load, FREE));
    victim.map(RW);
    let is_safe = Cell::new(true);
    let look = || {
        let pages = (0..SIZE / PAGE)
            .step_by(256)
            .filter_map(|page| memory::user_access(victim.space.root, FREE + page * PAGE));
        let (writable, executable) = pages.fold((false, false), |found, access| {
            (found.0 || access.writable, found.1 || access.executable)
        });
        is_safe.set(is_safe.get() && !(writable && executable));
    };
    for permissions in [RX, RW] {
        victim
            .begin_protect(permissions)
            .complete(look)
            .expect("protect");
    }
    c.check("no page is writable while another one is executable")
        .equals(is_safe.get(), true);
}

fn in_one_change(c: &mut Checks, case: Case) {
    let (name, (before, after), (program, address), (wanted, works)) = case;
    let victim = Victim::new((program, address));
    if let Some(before) = before {
        victim.map(before);
    }
    let change = match (before, after) {
        (None, Some(after)) => victim.begin_map(after),
        (Some(_), Some(after)) => victim.begin_protect(after),
        (_, None) => victim.space.begin_unmap(FREE, SIZE),
    };

    let seen = Cell::new(None);
    let look = || {
        if seen.get().is_none() {
            victim.start();
            assert!(turns_until(|| during(&victim).is_some()), "{name}");
        } else {
            turn();
        }
        let now = during(&victim);
        // Waiting is the same thing to the end, and an end stays one.
        assert!(
            seen.get().is_none() || seen.get() == now,
            "{}: {:?}, and then {now:?}",
            name,
            seen.get()
        );
        seen.set(now);
    };
    let change = change.complete(look);
    let wanted_change = match wanted {
        During::Waits => Ok(()),
        During::Ends => Err(AxiomError::NotFound),
    };

    let end = victim.end();
    let passed = if program == Program::Jump {
        JUMPED
    } else {
        PASSED
    };
    let is_fault = matches!(end, UserReturn::Fault(fault) if fault.address == Some(address));
    c.check(name).equals(
        (seen.get(), end == passed, is_fault, change),
        (Some(wanted), works, !works, wanted_change),
    );
}

fn during(victim: &Victim) -> Option<During> {
    if has_stopped(victim.slot) {
        Some(During::Ends)
    } else if is_waiting(victim.slot) {
        Some(During::Waits)
    } else {
        None
    }
}

/// Lets the program wait for `first` or end, and then makes the `later` changes
/// without a turn in between. Returns what the program does during the last one.
fn in_changes(victim: &Victim, first: Change, later: &[Permissions]) -> Option<During> {
    let slot = victim.slot;
    // The victim gets no turn between completing the first change and publishing the next.
    let _placement = CpuPlacement::new(slot, cpu(0));
    let has_started = Cell::new(false);
    let first = first.complete(|| {
        if !has_started.replace(true) {
            victim.start();
            assert!(turns_until(|| during(victim).is_some()), "the first access");
        }
    });
    if first == Err(AxiomError::NotFound) {
        assert_eq!(during(victim), Some(During::Ends));
        return Some(During::Ends);
    }
    first.expect("the first change");

    let runs = scheduler::switch_ins(slot);
    let (&last, between) = later.split_last().expect("a later change");
    for &permissions in between {
        victim
            .begin_protect(permissions)
            .complete(|| ())
            .expect("a change in between");
    }
    let seen = Cell::new(None);
    let change = victim.begin_protect(last).complete(|| {
        if seen.get().is_none() {
            let has_run = || has_stopped(slot) || scheduler::switch_ins(slot) > runs;
            turns_until(|| has_run() && during(victim).is_some());
            seen.set(during(victim));
        }
    });
    assert_eq!(
        change,
        if seen.get() == Some(During::Ends) {
            Err(AxiomError::NotFound)
        } else {
            Ok(())
        },
    );
    seen.get()
}

fn later_changes(c: &mut Checks) {
    let victim = Victim::new((Program::Store, FREE));
    victim.map(RW);
    let first = victim.begin_protect(R);
    let seen = in_changes(&victim, first, &[RW]);
    c.check("the store faults during the first change, before a later one can allow it")
        .equals(
            (seen, matches!(victim.end(), UserReturn::Fault(_))),
            (Some(During::Ends), true),
        );
    drop(victim);

    let victim = Victim::new((Program::Load, LAST));
    let first = victim.begin_map(RW);
    let seen = in_changes(&victim, first, &[R]);
    c.check("a program does not wait for a change after the one it waited for")
        .equals((seen, victim.end()), (Some(During::Ends), PASSED));
    drop(victim);

    let victim = Victim::new((Program::Load, LAST));
    let first = victim.begin_map(RW);
    let seen = in_changes(&victim, first, &[R, RW]);
    c.check("nor for a third one, if the second came and went before it ran")
        .equals((seen, victim.end()), (Some(During::Ends), PASSED));
    drop(victim);

    let victim = Victim::new((Program::Jump, FREE));
    victim.map(RW);
    let first = victim.begin_protect(RX);
    let seen = in_changes(&victim, first, &[NONE]);
    c.check("a later change that takes the access away makes the fault real")
        .equals(
            (seen, matches!(victim.end(), UserReturn::Fault(_))),
            (Some(During::Ends), true),
        );
}

/// A program reads the first and the last page around each call.
fn repeated_changes(c: &mut Checks) {
    let (mut p, _) = Proxy::new(&[]);
    let space = p.space();
    let pages = Pages::new(SIZE / PAGE).expect("pages");
    address_space::map_new_object(space.id, FREE, RW, pages).expect("map");
    p.read_around(FREE, LAST);

    let pauses = Cell::new(0);
    let calls = Cell::new(0);
    let proxy = core::cell::RefCell::new(&mut p);
    for round in 0..REPEATS {
        let permissions = if round % 2 == 0 { R } else { RW };
        space
            .begin_protect((FREE, SIZE), permissions)
            .complete(|| {
                let mut p = proxy.borrow_mut();
                p.post(syscall::TICKS, [0; 5]);
                pauses.set(pauses.get() + 1);
                calls.set(calls.get() + usize::from(turns_until(|| p.is_done())));
            })
            .expect("protect");
    }
    c.check("a program that may read all the time goes on while changes repeat")
        .equals((calls.get(), pauses.get() >= REPEATS), (pauses.get(), true));
}

/// What a program can do with a page that has `permissions`.
fn access(permissions: Permissions) -> Option<UserAccess> {
    permissions.contains(Permissions::READ).then(|| UserAccess {
        writable: permissions.contains(Permissions::WRITE),
        executable: permissions.contains(Permissions::EXECUTE),
    })
}

/// One protect over parts that had no access, read, and read and write.
fn mixed_permissions(c: &mut Checks) {
    const PART: u64 = CHANGE_GROUP * PAGE;

    let context = UserContext::new().expect("context");
    let space = Space {
        id: context.space().expect("address space"),
        root: context.root().expect("address space"),
    };
    let mut pages = Pages::new(SIZE / PAGE).expect("pages");
    for page in 0..SIZE / PAGE {
        pages
            .write(page * PAGE, &page.to_le_bytes())
            .expect("the start of a page");
    }
    let mut pages = Some(pages);
    let object = with_objects(|arena, _| objects::insert_memory(arena, &mut pages))
        .expect("a memory object");
    show(space, (FREE, SIZE), (object, RW));

    for after in [RX, R, NONE, RW] {
        for (part, permissions) in [NONE, R, RW].into_iter().enumerate() {
            let start = FREE + u64::try_from(part).expect("small") * PART;
            space
                .begin_protect((start, PART), permissions)
                .complete(|| ())
                .expect("prepare a part");
        }
        let is_safe = Cell::new(true);
        let at = |page: u64| memory::user_access(space.root, FREE + page * PAGE);
        space
            .begin_protect((FREE, SIZE), after)
            .complete(|| {
                let found = || (0..SIZE / PAGE).step_by(64).filter_map(at);
                let (writes, runs) = (
                    found().any(|access| access.writable),
                    found().any(|access| access.executable),
                );
                is_safe.set(is_safe.get() && !(writes && runs));
            })
            .expect("protect");

        let good = (0..SIZE / PAGE).filter(|&page| {
            let mut bytes = [0; 8];
            let shown = memory::read_user(space.address(FREE + page * PAGE), &mut bytes);
            let is_right = shown.is_some() && u64::from_le_bytes(bytes) == page;
            at(page) == access(after) && is_right == (after != NONE)
        });
        c.check("a protect over mixed permissions gives all pages the same ones")
            .equals((good.count() as u64, is_safe.get()), (SIZE / PAGE, true));
    }
    objects::release(&[object]);
}

/// Maps the start of `object` at `start`.
fn show(space: Space, (start, length): (u64, u64), (object, permissions): (ObjectId, Permissions)) {
    let new = NewMapping {
        target: Target::At(start, Placement::InFree),
        length,
        mapping: Mapping {
            object,
            offset: 0,
            permissions,
            maximum: ANY,
        },
    };
    with_objects(|arena, _| address_space::begin_map(arena, space.id, new))
        .ok()
        .expect("a free range")
        .complete(|| ())
        .expect("map");
}

/// One protect over two mappings of the same frames.
fn shown_twice(c: &mut Checks) {
    const PART: u64 = CHANGE_GROUP * PAGE;

    let context = UserContext::new().expect("context");
    let space = Space {
        id: context.space().expect("address space"),
        root: context.root().expect("address space"),
    };
    let pages = Pages::new(CHANGE_GROUP).expect("pages");
    let mut pages = Some(pages);
    let object = with_objects(|arena, _| objects::insert_memory(arena, &mut pages))
        .expect("a memory object");
    show(space, (FREE, PART), (object, RW));
    show(space, (FREE + PART, PART), (object, RW));

    let views = |page: u64| {
        [FREE, FREE + PART].map(|start| memory::user_access(space.root, start + page * PAGE))
    };
    let pauses = Cell::new(0);
    let is_safe = Cell::new(true);
    space
        .begin_protect((FREE, 2 * PART), RX)
        .complete(|| {
            pauses.set(pauses.get() + 1);
            let is_split = (0..CHANGE_GROUP).step_by(64).any(|page| {
                let [first, second] = views(page);
                let writes = |view: Option<UserAccess>| view.is_some_and(|view| view.writable);
                let runs = |view: Option<UserAccess>| view.is_some_and(|view| view.executable);
                (writes(first) && runs(second)) || (writes(second) && runs(first))
            });
            is_safe.set(is_safe.get() && !is_split);
        })
        .expect("protect");
    c.check("no frame is writable in one place and executable in the other")
        .equals(
            (pauses.get(), is_safe.get(), views(0)),
            (3, true, [access(RX); 2]),
        );
    objects::release(&[object]);
}

/// Ends a process whose program waits for a change.
fn stops(c: &mut Checks) {
    let victim = Victim::new((Program::Load, LAST));
    let id = process::object_id(victim.context.handle()).expect("id");
    let seen = Cell::new(None);
    let change = victim.begin_map(R).complete(|| {
        if seen.get().is_none() {
            victim.start();
            let waits = turns_until(|| is_waiting(victim.slot));
            let runs = scheduler::switch_ins(victim.slot);
            exit_beside(id, ENDED);
            let stops = turns_until(|| has_stopped(victim.slot));
            let runs = scheduler::switch_ins(victim.slot) - runs;
            seen.set(Some((waits, stops, registrations(), runs)));
        }
    });
    c.check("a marked thread stops before the change it waits for is complete")
        .equals(
            (seen.get(), change),
            (Some((true, true, 0, 1)), Err(AxiomError::NotFound)),
        );
    c.check("without a fault")
        .equals(victim.end(), UserReturn::Exited(ENDED));
}
