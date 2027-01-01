//! `test-threads`, part two: calls and accesses of several threads beside each
//! other.
//!
//! - **Changes:** a thread loads from, stores to, and runs code in a range while
//!   another one maps, protects, or unmaps it. Some changes pause between
//!   groups or after the removal pass. Others repeat without a pause.
//! - **Outputs:** a call whose output lies in a changing range waits for the
//!   change before it waits for its event.
//! - **One range:** two changes of the same range, and a map beside an unmap.
//! - **New objects:** two threads are in `memory_create` at once.
//! - **One endpoint:** two threads receive, wait, and call there.
//! - **Closed handles:** a wait ends when another thread closes its handle.
//! - **Shared state:** the position of a file, a child, and the input.
//! - **Spawns:** a `spawn` beside the end of its process.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{CallRequest, FOREVER};
use abi::conditions::Conditions;
use abi::memory::{MapRequest, Permissions, STATE_FREE, STATE_MAPPED};
use abi::thread::ThreadExit;
use abi::{AxiomError, Handle, ObjectKind, Rights, fs, syscall, user, version};
use alloc::format;

use crate::arch::paging::PageChange;
use crate::arch::user::ThreadStart;
use crate::objects::address_space::CHANGE_GROUP;
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{
    MappingPause, creates_waiting, has_stopped, hold_changes, hold_creates, hold_mapping_at,
    is_waiting, mapping_is_held, registrations, release_changes, release_creates, resources,
    settles, turn, turns_until, waits_in,
};
use crate::tests::mem_client::{ALL, ANY, Client, FREE, PAGE, read_write};
use crate::tests::msg::{self, pair, send};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, Sibling, raw};
use crate::tests::threads::{
    current, end_at, handle, wait_args, waits_for_process, waits_for_thread,
};
use crate::{console, objects};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
const NONE: Permissions = Permissions::NONE;
const R: Permissions = Permissions::READ;
const RW: Permissions = Permissions::READ_WRITE;
const RX: Permissions = Permissions::READ_EXECUTE;

/// A range of three groups, and its last page.
const SIZE: u64 = 3 * CHANGE_GROUP * PAGE;
const LAST: u64 = FREE + SIZE - PAGE;
/// `mov eax, thread_exit`, `int 0x80`, `ud2`, on the first and the last page. A
/// thread that starts there leaves with its first argument.
const CODE: [u8; 9] = {
    let [a, b, c, d, ..] = syscall::THREAD_EXIT.to_le_bytes();
    [0xb8, a, b, c, d, 0xcd, 0x80, 0x0f, 0x0b]
};
/// The code of that thread.
const RAN: u64 = 77;
/// Where a thread stores a byte, behind the code.
const BEHIND: u64 = 64;
/// How often a range changes from data to code and back.
const REPEATS: u64 = 20;
/// Three pages for the records of three threads.
const PAGES: [u64; 3] = [DATA, DATA + user::PAGE_SIZE, DATA + 2 * user::PAGE_SIZE];

/// What a second thread does in the range.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Load,
    Store,
    /// A third thread starts there.
    Run,
}

/// What the kernel sees while the change is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum During {
    Waits,
    Works,
    /// The thread has stopped, before the change is complete.
    Faults,
}

/// One change of the whole range, from permissions (or a new mapping) to others
/// (or an unmap), and one access.
type Case = (
    &'static str,
    (Option<Permissions>, Option<Permissions>),
    (Access, u64),
    During,
);

pub(super) fn changes(c: &mut Checks) {
    use Access::{Load, Run, Store};
    use During::{Faults, Waits, Works};

    let cases: [Case; 12] = [
        (
            "a load beside a map waits",
            (None, Some(RX)),
            (Load, LAST),
            Waits,
        ),
        (
            "a jump beside a map waits",
            (None, Some(RX)),
            (Run, LAST),
            Waits,
        ),
        (
            "a store beside a map to read-only is a fault at once",
            (None, Some(R)),
            (Store, LAST),
            Faults,
        ),
        (
            "a store beside a protect that allows it waits",
            (Some(R), Some(RW)),
            (Store, LAST),
            Waits,
        ),
        (
            "a jump beside a protect that allows it waits",
            (Some(RW), Some(RX)),
            (Run, FREE),
            Waits,
        ),
        (
            "a load beside a protect that keeps READ goes on",
            (Some(RW), Some(RX)),
            (Load, FREE),
            Works,
        ),
        (
            "a store beside a protect that takes WRITE is a fault at once",
            (Some(RW), Some(RX)),
            (Store, FREE),
            Faults,
        ),
        (
            "a jump beside a protect that takes EXECUTE is a fault at once",
            (Some(RX), Some(RW)),
            (Run, FREE),
            Faults,
        ),
        (
            "a load beside a protect that takes READ is a fault at once",
            (Some(RW), Some(NONE)),
            (Load, FREE),
            Faults,
        ),
        (
            "a load beside an unmap is a fault at once",
            (Some(RW), None),
            (Load, FREE),
            Faults,
        ),
        (
            "a store beside an unmap is a fault at once",
            (Some(RW), None),
            (Store, FREE),
            Faults,
        ),
        (
            "a jump beside an unmap is a fault at once",
            (Some(RX), None),
            (Run, FREE),
            Faults,
        ),
    ];
    for case in cases {
        beside_change(c, case);
    }
}

/// A program with an object of three groups that has [`CODE`] on two pages, and
/// a second thread.
struct Changed {
    client: Client,
    sibling: Sibling,
    object: Handle,
}

impl Changed {
    fn new() -> Self {
        Self::with(Client::new(&[]).0)
    }

    fn with(mut client: Client) -> Self {
        let sibling = client.proxy.sibling();
        let object = client.create(SIZE, ALL).expect("create");
        client.map(request(object, RW)).expect("map");
        for page in [FREE, LAST] {
            client.proxy.write(page, &CODE);
        }
        Self {
            client,
            sibling,
            object,
        }
    }

    /// Posts `access` at `address` for the second thread, and returns the slot of
    /// the thread that makes it. A `runner` is a created thread.
    fn post(&mut self, (access, address): (Access, u64), runner: Handle) -> usize {
        self.sibling.read_around(0, 0);
        self.sibling.write_after(0);
        match access {
            Access::Load => self.sibling.read_around(0, address),
            Access::Store => self.sibling.write_after(address + BEHIND),
            Access::Run => {
                let start = ThreadStart {
                    entry: address,
                    stack: DATA,
                    args: [RAN, 0],
                    ..ThreadStart::default()
                };
                let args = self.client.proxy.start_args(runner, &start);
                self.sibling.post(syscall::THREAD_START, args);
                return self.client.proxy.slot_behind(runner);
            }
        }
        self.sibling.post(syscall::TICKS, [0; 5]);
        self.sibling.slot
    }

    /// Whether the access of [`post`](Self::post) has worked, once it is done.
    fn worked(&mut self, (access, address): (Access, u64), runner: Handle) -> bool {
        let done = self.sibling.finish().is_ok();
        let p = &self.client.proxy;
        done && match access {
            Access::Load => self.sibling.found().to_le_bytes()[..] == CODE[..8],
            Access::Store => {
                let mut byte = [0];
                p.read(address + BEHIND, &mut byte);
                byte == [42]
            }
            Access::Run => {
                let args = wait_args(runner, (FOREVER, DATA));
                self.sibling.call(syscall::THREAD_WAIT, args) == Ok(0)
                    && end_at(p, DATA) == Some(ThreadExit::Exited(RAN))
            }
        }
    }
}

/// The whole object at [`FREE`], with every permission allowed later.
fn request(object: Handle, permissions: Permissions) -> MapRequest {
    MapRequest {
        address: FREE,
        permissions: permissions.bits(),
        maximum: ANY.bits(),
        ..read_write(object, SIZE)
    }
}

/// The access comes while the change is marked. When a permission is revoked,
/// the removal pass must finish so every CPU has discarded the old translation.
fn beside_change(c: &mut Checks, (name, (before, after), access, wanted): Case) {
    let mut changed = Changed::new();
    let Changed { client, object, .. } = &mut changed;
    if let Some(before) = before {
        client.protect((FREE, SIZE), before).expect("protect");
    } else {
        client.unmap(FREE, SIZE).expect("unmap");
    }
    let (number, args) = match (before, after) {
        (None, Some(after)) => client.map_args(request(*object, after)),
        (_, Some(after)) => client.protect_args((FREE, SIZE), after),
        (_, None) => client.unmap_args(FREE, SIZE),
    };
    let runner = client.proxy.create_thread().expect("thread_create");
    let space = client.hooks();

    let only_gives = matches!((before, after), (Some(old), Some(new)) if new.contains(old));
    let point = if wanted == During::Faults && before.is_some() {
        MappingPause::BeforeFinish
    } else if only_gives {
        MappingPause::GivingAccess
    } else {
        MappingPause::BetweenGroups
    };
    hold_mapping_at(Some((client.proxy.slot(), point)));
    client.proxy.post(number, args);
    assert!(
        turns_until(mapping_is_held),
        "{name}: the change reached its pause"
    );
    let slot = changed.post(access, runner);
    let runs = matches!(access.0, Access::Run);
    let seen = |changed: &Changed| {
        if has_stopped(slot) && !runs || has_stopped(changed.sibling.slot) {
            Some(During::Faults)
        } else if is_waiting(slot) {
            Some(During::Waits)
        } else if changed.sibling.is_done() && !runs {
            Some(During::Works)
        } else {
            None
        }
    };
    let decided = turns_until(|| seen(&changed).is_some());
    let first = seen(&changed);
    // Nothing changes while the change is held.
    for _ in 0..3 {
        turn();
    }
    let is_held = space.is_changing(FREE) && !changed.client.proxy.is_done();
    let registered = registrations();
    let found = (decided, first, seen(&changed) == first, is_held, registered);
    hold_mapping_at(None);

    c.check(name).equals(
        found,
        (
            true,
            Some(wanted),
            true,
            true,
            u32::from(wanted == During::Waits),
        ),
    );
    if wanted == During::Faults {
        let end = changed.client.proxy.end();
        let address = match access {
            (Access::Store, address) => address + BEHIND,
            (_, address) => address,
        };
        c.check("and ends the process with its address").equals(
            matches!(end, UserReturn::Fault(fault) if fault.address == Some(address)),
            true,
        );
    } else {
        c.check("and works").equals(
            (
                changed.client.proxy.finish().is_ok(),
                changed.worked(access, runner),
            ),
            (true, true),
        );
    }
}

/// One thread changes the range from data to code and back, one stores to it or
/// runs its code each time that will be allowed, and one reads all the time.
pub(super) fn repeated_changes(c: &mut Checks) {
    let mut changed = Changed::new();
    let mut reader = changed.client.proxy.sibling();
    reader.read_around(FREE, LAST);
    reader.post(syscall::TICKS, [0; 5]);
    let space = changed.client.hooks();

    let (mut worked, mut reads) = (0, 0);
    for round in 0..2 * REPEATS {
        let (permissions, access) = if round % 2 == 0 {
            (RX, Access::Run)
        } else {
            (RW, Access::Store)
        };
        let address = if round % 4 < 2 { FREE } else { LAST };
        changed.client.proxy.write(address + BEHIND, &[0]);
        let runner = changed.client.proxy.create_thread().expect("thread_create");
        let (number, args) = changed.client.protect_args((FREE, SIZE), permissions);
        hold_changes();
        changed.client.proxy.post(number, args);
        assert!(turns_until(|| space.is_changing(address)), "it has begun");

        changed.post((access, address), runner);
        release_changes();
        let done = turns_until(|| {
            if reader.is_done() {
                reads += 1;
                reader.post(syscall::TICKS, [0; 5]);
            }
            changed.client.proxy.is_done() && changed.sibling.is_done()
        });
        assert!(done, "round {round} goes on");
        changed.client.proxy.finish().expect("protect");
        worked += u64::from(changed.worked((access, address), runner));
        changed.client.proxy.close(runner).expect("close");
    }
    c.check("stores and jumps work beside changes that repeat")
        .equals(worked, 2 * REPEATS);
    c.check("and a thread that may read all the time goes on")
        .equals((reads >= REPEATS, reader.finish().is_ok()), (true, true));
}

/// A call that waits for an event: its name, its number, its arguments with the
/// output at [`FREE`], and what it is blocked for.
type OutputCall = (&'static str, u64, [u64; 5], fn(Block) -> bool);

/// A call looks at its output before it waits for its event. While the range of
/// the output changes, it can only wait for the change.
pub(super) fn changing_outputs(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (client, grants) = Client::new(&[(boot.console, READ | COPY)]);
    let console = *grants.first().expect("one handle");
    let Changed { mut client, .. } = Changed::with(client);
    let space = client.hooks();
    let p = &mut client.proxy;
    let (_from, old) = p.channel().expect("channel");
    let created = p.create_thread().expect("thread_create");
    let other = current();
    let running = handle_table::Access::new(ObjectKind::Process, READ);
    let running = process::grant_in(p.process(), running, other.process()).expect("grant");

    let calls: [OutputCall; 4] = [
        (
            "thread_wait",
            syscall::THREAD_WAIT,
            wait_args(created, (FOREVER, FREE)),
            waits_for_thread,
        ),
        (
            "wait",
            syscall::WAIT,
            [raw(running), FREE, 0, 0, 0],
            waits_for_process,
        ),
        (
            "receive",
            syscall::RECEIVE,
            [raw(old), FREE, 8, 0, 0],
            is_message,
        ),
        (
            "a read of the input",
            syscall::READ,
            [raw(console), FREE, 8, 0, 0],
            |block| block == Block::Input,
        ),
    ];
    for (name, number, args, is_wait) in calls {
        let mut sibling = client.proxy.sibling();
        let mut waits_beside = |permissions, sibling: &mut Sibling| {
            let (protect, protect_args) = client.protect_args((FREE, SIZE), permissions);
            hold_changes();
            client.proxy.post(protect, protect_args);
            assert!(turns_until(|| space.is_changing(FREE)), "it has begun");
            sibling.post(number, args);
            let waits = turns_until(|| is_waiting(sibling.slot));
            release_changes();
            client.proxy.finish().expect("protect");
            waits
        };

        let refused = (waits_beside(R, &mut sibling), sibling.finish());
        c.check(&format!("{name} waits for a change that takes its output"))
            .equals(refused, (true, Err(AxiomError::InvalidArgument)));
        let waits = waits_beside(RW, &mut sibling);
        let allowed = (waits, waits_in(sibling.slot, is_wait));
        c.check("and for one that allows it, and then for its event")
            .equals(allowed, (true, true));
    }
}

/// Two threads change the same range.
pub(super) fn one_range(c: &mut Checks) {
    let mut changed = Changed::new();
    let Changed {
        client,
        sibling,
        object,
    } = &mut changed;
    let space = client.hooks();

    let (protect, protect_args) = client.protect_args((FREE, SIZE), RX);
    let (unmap, unmap_args) = client.unmap_args(FREE, SIZE);
    hold_changes();
    client.proxy.post(protect, protect_args);
    assert!(turns_until(|| space.is_changing(FREE)), "it has begun");
    sibling.post(unmap, unmap_args);
    let waits = turns_until(|| is_waiting(sibling.slot));
    release_changes();
    let results = (client.proxy.finish(), sibling.finish());
    let state = client.query(FREE).map(|region| region.state);
    c.check("an unmap waits for the protect of another thread, and then works")
        .equals(
            (waits, results, state),
            (true, (Ok(0), Ok(0)), Ok(STATE_FREE)),
        );

    client.map(request(*object, RW)).expect("map");
    let (map, map_args) = client.map_args(request(*object, RX));
    hold_changes();
    client.proxy.post(unmap, unmap_args);
    assert!(turns_until(|| space.is_changing(FREE)), "it has begun");
    sibling.post(map, map_args);
    let waits = turns_until(|| is_waiting(sibling.slot));
    release_changes();
    let results = (client.proxy.finish(), sibling.finish());
    let region = client.query(FREE).expect("query");
    c.check("a map waits for the unmap of another thread, and then works")
        .equals(
            (waits, results, region.state, region.permissions),
            (true, (Ok(0), Ok(FREE)), STATE_MAPPED, RX.bits()),
        );

    // Two unmaps of one range: the second one finds nothing.
    hold_changes();
    client.proxy.post(unmap, unmap_args);
    assert!(turns_until(|| space.is_changing(FREE)), "it has begun");
    sibling.post(unmap, unmap_args);
    let waits = turns_until(|| is_waiting(sibling.slot));
    release_changes();
    let results = (client.proxy.finish(), sibling.finish());
    c.check("of two unmaps at once, the second waits and finds the range free")
        .equals((waits, results), (true, (Ok(0), Err(AxiomError::NotFound))));
}

/// Two threads clear the pages of an object each, in turns.
pub(super) fn new_objects(c: &mut Checks) {
    const SECOND: u64 = FREE + 2 * SIZE;

    let (mut p, _) = Client::new(&[]);
    let mut sibling = p.proxy.sibling();
    let before = resources();
    let rights = u64::from(ALL.bits());
    let sizes = [SIZE, SIZE - PAGE];
    let [first, second] = sizes.map(|size| [size, rights, 0, 0, 0]);
    hold_creates();
    p.proxy.post(syscall::MEMORY_CREATE, first);
    sibling.post(syscall::MEMORY_CREATE, second);
    let has_pages = turns_until(|| resources() != before && creates_waiting() == 2);
    // Each of them needs many turns, one for each 64 pages. This is one more.
    turn();
    let both = (p.proxy.is_done(), sibling.is_done());
    release_creates();
    let objects = [p.proxy.finish(), sibling.finish()].map(|object| object.map(handle));
    c.check("two threads are in memory_create at the same time")
        .equals((has_pages, both), (true, (false, false)));

    let [first, second] = objects.map(|object| object.expect("memory_create"));
    let [first_size, second_size] =
        [first, second].map(|object| p.info(object).expect("memory_info").size);
    c.check("and each gets an object of its own size")
        .equals([first_size, second_size], sizes);
    for (object, address, size) in [(first, FREE, SIZE), (second, SECOND, SIZE - PAGE)] {
        p.map(MapRequest {
            address,
            ..read_write(object, size)
        })
        .expect("map");
    }
    let pages = SIZE / PAGE;
    for page in 0..pages {
        p.proxy.write(FREE + page * PAGE, &[0xA5; 8]);
    }
    let all = |start: u64, count: u64, byte: u8| {
        (0..count).all(|page| p.bytes(start + page * PAGE, 8) == [byte; 8])
    };
    c.check("whose pages belong to nobody else").equals(
        (all(FREE, pages, 0xA5), all(SECOND, pages - 1, 0)),
        (true, true),
    );
}

pub(super) fn one_endpoint(c: &mut Checks) {
    let mut p = current();
    let mut others = [p.sibling(), p.sibling()];

    // An old call waits again.
    let (from, to) = p.channel().expect("channel");
    for (sibling, page) in others.iter_mut().zip(PAGES) {
        sibling.post(syscall::RECEIVE, [raw(to), page, 8, 0, 0]);
        assert!(waits_in(sibling.slot, is_message), "receive waits");
    }
    p.write(PATH_A, b"xy");
    p.call(syscall::SEND, [raw(from), PATH_A, 1, 0, 0])
        .expect("send");
    let one = settles(|| others.iter().any(Sibling::is_done))
        && others
            .iter()
            .all(|other| other.is_done() || waits_in(other.slot, is_message));
    let done = others.iter().filter(|other| other.is_done()).count();
    c.check("one message ends one of two calls of receive, and the other waits again")
        .equals((one, done), (true, 1));
    p.call(syscall::SEND, [raw(from), PATH_A + 1, 1, 0, 0])
        .expect("send");
    let results = others.each_mut().map(Sibling::finish);
    let mut bytes = [DATA, DATA + PAGE].map(|page| {
        let mut byte = [0];
        p.read(page, &mut byte);
        byte
    });
    bytes.sort_unstable();
    c.check("until the next one, and each gets another message")
        .equals((results, bytes), ([Ok(1); 2], [*b"x", *b"y"]));

    // The result of `object_wait` is only a hint.
    let (writer, reader) = pair(&mut p, 64, 0);
    let args = msg::wait_args(reader, Conditions::READABLE, FOREVER);
    for sibling in &mut others {
        sibling.post(syscall::OBJECT_WAIT, args);
        assert!(waits_in(sibling.slot, is_message), "object_wait waits");
    }
    send(&mut p, writer, b"z", &[]).expect("send");
    let woken = others.each_mut().map(Sibling::finish);
    c.check("one message ends both calls of object_wait")
        .equals(woken, [msg::holds(Conditions::READABLE); 2]);
    for (sibling, page) in others.iter_mut().zip(PAGES) {
        let args = [raw(reader), page, 64, page + 128, 0, page + 256];
        sibling.post_six(syscall::CHANNEL_RECEIVE, args);
    }
    let mut results = others.each_mut().map(Sibling::finish);
    results.sort_unstable_by_key(Result::is_err);
    c.check("one thread gets it, and the other one Busy")
        .equals(results, [Ok(0), Err(AxiomError::Busy)]);
    for end in [from, to, writer, reader] {
        p.close(end).expect("close");
    }

    two_calls(c, (&mut p, &mut others));
}

fn is_message(block: Block) -> bool {
    matches!(block, Block::Message { .. })
}

/// Two threads wait for replies at one endpoint, and the later request is
/// answered first.
fn two_calls(c: &mut Checks, (p, others): (&mut Proxy, &mut [Sibling; 2])) {
    let (near, far) = pair(p, 64, 0);
    let mut requests = [[0; 4]; 2];
    for ((sibling, page), request) in others.iter_mut().zip(PAGES).zip(&mut requests) {
        let record = CallRequest {
            request_bytes: page,
            reply_bytes: page + 128,
            info: page + 256,
            request_length: 4,
            reply_capacity: 64,
            ..CallRequest::default()
        };
        let [_, name, ..] = page.to_le_bytes();
        p.write(page, &[b'i', b'd', b'q', name]);
        p.write(page + 512, &record.encode());
        let args = [raw(near), page + 512, FOREVER, 0, 0];
        sibling.post(syscall::CHANNEL_CALL, args);
        assert!(waits_in(sibling.slot, is_message), "channel_call waits");

        let output = [raw(far), PATH_A, 64, 0, 0, PATH_B];
        p.call_six(syscall::CHANNEL_RECEIVE, output)
            .expect("the request");
        p.read(PATH_A, request);
    }
    let [[a, b, ..], [e, f, ..]] = requests;
    c.check("two calls at one endpoint have two IDs")
        .equals([a, b] == [e, f], false);

    let mut early = alloc::vec::Vec::new();
    for ([low, high, _, name], sibling) in requests.into_iter().zip(&mut *others).rev() {
        p.write(PATH_A, &[low, high, b'r', name]);
        early.push(sibling.is_done());
        p.call(syscall::CHANNEL_SEND, [raw(far), PATH_A, 4, 0, 0])
            .expect("reply");
        let done = settles(|| sibling.is_done());
        early.push(done);
    }
    let results = others.each_mut().map(Sibling::finish);
    let replies = [DATA, DATA + PAGE].map(|page| {
        let mut reply = [0; 4];
        p.read(page + 128, &mut reply);
        reply
    });
    let expected = [DATA, DATA + PAGE].map(|page| {
        let [_, name, ..] = page.to_le_bytes();
        [b'i', b'd', b'r', name]
    });
    c.check("replies in the other order each reach their own caller")
        .equals(
            (early, results, replies),
            (alloc::vec![false, true, false, true], [Ok(0); 2], expected),
        );
}

/// A call that waits with one handle: its name, how a thread posts it, and its
/// result once the handle is gone.
type HandleCall = (
    &'static str,
    Handle,
    fn(&mut Proxy, &mut Sibling, Handle),
    AxiomError,
);

/// Another thread closes the handle that a call waits with, while another handle
/// keeps the object.
pub(super) fn closed_handles(c: &mut Checks) {
    let mut p = current();
    let mut sibling = p.sibling();
    let (_from, old) = p.channel().expect("channel");
    let target = p.sibling();
    let mut copy = |source, rights| p.duplicate(source, rights).expect("duplicate");
    let (first, second) = (copy(old, READ), copy(old, READ));
    let (thread, second_thread) = (copy(target.thread, READ), copy(target.thread, READ));
    let other = current();
    let access = handle_table::Access::new(ObjectKind::Process, READ);
    let process = process::grant_in(p.process(), access, other.process()).expect("grant");
    // Only one handle of a new channel can read, so a copy that writes keeps
    // the endpoint.
    let [third, fourth] = [(); 2].map(|()| {
        let (end, _far) = pair(&mut p, 64, 0);
        p.duplicate(end, WRITE).expect("duplicate");
        end
    });

    let calls: [HandleCall; 7] = [
        (
            "receive",
            first,
            |_, sibling, end| sibling.post(syscall::RECEIVE, [raw(end), DATA, 8, 0, 0]),
            AxiomError::InvalidHandle,
        ),
        (
            "wait_any",
            second,
            |p, sibling, end| {
                p.write(PATH_A, &end.to_raw().to_le_bytes());
                sibling.post(syscall::WAIT_ANY, [PATH_A, 1, FOREVER, 0, 0]);
            },
            AxiomError::InvalidHandle,
        ),
        (
            "object_wait at a channel",
            third,
            |_, sibling, end| {
                let args = msg::wait_args(end, Conditions::READABLE, FOREVER);
                sibling.post(syscall::OBJECT_WAIT, args);
            },
            AxiomError::InvalidHandle,
        ),
        (
            "object_wait for a thread",
            second_thread,
            |_, sibling, thread| {
                let args = msg::wait_args(thread, Conditions::SETTLED, FOREVER);
                sibling.post(syscall::OBJECT_WAIT, args);
            },
            AxiomError::InvalidHandle,
        ),
        (
            "object_wait for a process",
            process,
            |_, sibling, process| {
                let args = msg::wait_args(process, Conditions::SETTLED, FOREVER);
                sibling.post(syscall::OBJECT_WAIT, args);
            },
            AxiomError::InvalidHandle,
        ),
        (
            "thread_wait",
            thread,
            |_, sibling, thread| {
                sibling.post(syscall::THREAD_WAIT, wait_args(thread, (FOREVER, DATA)));
            },
            AxiomError::InvalidHandle,
        ),
        (
            "channel_call",
            fourth,
            |p, sibling, end| {
                let record = CallRequest {
                    request_bytes: DATA,
                    reply_bytes: DATA + 128,
                    info: DATA + 256,
                    request_length: 2,
                    reply_capacity: 64,
                    ..CallRequest::default()
                };
                p.write(PATH_B, &record.encode());
                sibling.post(syscall::CHANNEL_CALL, [raw(end), PATH_B, FOREVER, 0, 0]);
            },
            AxiomError::OutcomeUnknown,
        ),
    ];
    for (name, handle, post, expected) in calls {
        post(&mut p, &mut sibling, handle);
        let is_wait =
            |block| is_message(block) || waits_for_thread(block) || waits_for_process(block);
        let waits = waits_in(sibling.slot, is_wait);
        p.close(handle).expect("close");
        c.check(&format!("a handle that another thread closes ends {name}"))
            .equals((waits, sibling.finish()), (true, Err(expected)));
        c.check("and the object keeps no registration")
            .equals(registrations(), 0);
    }
}

/// State that the threads of a process share.
pub(super) fn shared(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = Proxy::for_version(
        version::CURRENT,
        &[(boot.root, READ | COPY), (boot.console, READ | COPY)],
    );
    let [root, console] = *grants else {
        panic!("two handles");
    };
    let mut others = [p.sibling(), p.sibling()];

    let file = p
        .open(root, "bin/hello", u64::from(READ.bits()))
        .expect("open");
    let whole = p.read_file(file, PATH_A, 128).expect("read");
    p.seek(file, 0, fs::SEEK_SET).expect("seek");
    for (sibling, page) in others.iter_mut().zip(PAGES) {
        sibling.post(syscall::READ, [raw(file), page, 64, 0, 0]);
    }
    let results = others.each_mut().map(Sibling::finish);
    let read = [DATA, DATA + PAGE].map(|page| {
        let mut bytes = [0; 64];
        p.read(page, &mut bytes);
        bytes
    });
    let is_split = whole.split_at_checked(64).is_some_and(|(first, second)| {
        let [a, b] = &read;
        (a[..] == *first && b[..] == *second) || (a[..] == *second && b[..] == *first)
    });
    let position = p.seek(file, 0, fs::SEEK_CURRENT);
    c.check("two reads of one file get different parts, and the position moves twice")
        .equals((results, is_split, position), ([Ok(64); 2], true, Ok(128)));

    p.seek(file, 0, fs::SEEK_SET).expect("seek");
    let space = p.space();
    space.change(DATA, PageChange::Leave);
    let [late, early] = &mut others;
    late.post(syscall::READ, [raw(file), DATA, 64, 0, 0]);
    let waits = turns_until(|| is_waiting(late.slot));
    early.post(syscall::READ, [raw(file), DATA + PAGE, 64, 0, 0]);
    let first = early.finish();
    space.change(DATA, PageChange::Arrive);
    let results = (waits, first, late.finish());
    let read = [DATA + PAGE, DATA].map(|page| {
        let mut bytes = [0; 64];
        p.read(page, &mut bytes);
        bytes
    });
    let position = p.seek(file, 0, fs::SEEK_CURRENT);
    c.check("a read that waited for its page goes on behind the read of another thread")
        .equals(
            (results, read.as_flattened() == whole, position),
            ((true, Ok(64), Ok(64)), true, Ok(128)),
        );

    let child = p.spawn(file, &[], b"").expect("spawn");
    for (sibling, page) in others.iter_mut().zip(PAGES) {
        sibling.post(syscall::WAIT, [raw(child), page, 0, 0, 0]);
    }
    let results = others.each_mut().map(Sibling::finish);
    let status = [DATA, DATA + PAGE].map(|page| {
        let mut record = [0; abi::process::ExitStatus::SIZE];
        p.read(page, &mut record);
        abi::process::ExitStatus::decode(&record)
    });
    let [first, second] = status;
    c.check("two threads that wait for one child both get its status")
        .equals(
            (results, first.is_some(), first == second),
            ([Ok(0); 2], true, true),
        );

    let start = clock::ticks();
    for (sibling, ticks) in others.iter_mut().zip([1 << 20, 3]) {
        sibling.post(syscall::SLEEP, [ticks, 0, 0, 0, 0]);
    }
    let [long, short] = &mut others;
    let woken = short.finish();
    let has_slept = clock::ticks() >= start + 3;
    assert!(
        waits_in(long.slot, |block| matches!(block, Block::Until(_))),
        "the other one still sleeps"
    );
    let ThreadState::Blocked(Block::Until(deadline)) = scheduler::state(long.slot) else {
        panic!("the other one still sleeps");
    };
    clock::advance_to(deadline);
    c.check("two threads sleep, each until its own deadline")
        .equals((woken, has_slept, long.finish()), (Ok(0), true, Ok(0)));

    for (sibling, page) in others.iter_mut().zip(PAGES) {
        sibling.post(syscall::READ, [raw(console), page, 1, 0, 0]);
        assert!(
            waits_in(sibling.slot, |block| block == Block::Input),
            "it waits"
        );
    }
    console::inject_input(b"a");
    let one = settles(|| others.iter().any(Sibling::is_done));
    let done = others.iter().filter(|other| other.is_done()).count();
    console::inject_input(b"b");
    let results = others.each_mut().map(Sibling::finish);
    c.check("two threads that read the input get a byte each")
        .equals((one, done, results), (true, 1, [Ok(1); 2]));

    // The claim belongs to the process and not to the threads that read.
    for sibling in &mut others {
        sibling.post(syscall::THREAD_EXIT, [0; 5]);
        let slot = sibling.slot;
        assert!(
            settles(|| scheduler::state(slot) == ThreadState::Free),
            "it leaves"
        );
    }
    let kept = console::is_input_claimed();
    p.close(console).expect("close");
    c.check("the process keeps the input after the threads that read have left")
        .equals((kept, console::is_input_claimed()), (true, false));
}

/// One thread spawns, and another one ends the process in the same turn.
pub(super) fn spawns(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let before = resources();
    for sibling_exits in [false, true] {
        let (mut p, grants) = Proxy::for_version(version::CURRENT, &[(boot.root, READ | COPY)]);
        let mut sibling = p.sibling();
        let root = *grants.first().expect("one handle");
        let file = p
            .open(root, "bin/hello", u64::from(READ.bits()))
            .expect("open");
        let spawn = [raw(file), PATH_B, 0, PATH_A, 0];
        let exit = [9, 0, 0, 0, 0];
        if sibling_exits {
            p.post(syscall::SPAWN, spawn);
            sibling.post(syscall::EXIT, exit);
        } else {
            sibling.post(syscall::SPAWN, spawn);
            p.post(syscall::EXIT, exit);
        }
        let end = p.end();
        drop((p, grants));
        c.check("a spawn beside the end of its process leaves no child")
            .equals((end, resources()), (UserReturn::Exited(9), before.clone()));
    }
}
