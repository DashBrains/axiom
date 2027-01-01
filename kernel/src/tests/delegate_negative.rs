//! Refusals, precedence, and limits for delegated process control.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{HandleInfo, HandleTransfer, MESSAGE_HANDLES, TransferOperation};
use abi::memory::{MapRequest, Permissions};
use abi::process::{CREATED_PROCESS_RIGHTS, CREATED_SPACE_RIGHTS, ExitInfo, Name, ProcessCreated};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user, version};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;
use core::sync::atomic::{AtomicBool, Ordering};
use handle_table::Access;

use crate::arch::paging::PageChange;
use crate::arch::testing::programs::Program;
use crate::arch::user::{ThreadStart, UserEntry};
use crate::objects::{self, Object, memory_object::MemoryObject, reaper};
use crate::process::{self, UserReturn, usermode::CODE_BASE};
use crate::tests::Counts;
use crate::tests::checks::Checks;
use crate::tests::delegated::{
    REQUEST, behind, create, end, exit_info, install_args, prepare, thread_create, thread_start,
};
use crate::tests::hooks::{
    Fillers, MappingPause, arm, hold_mapping_at, is_waiting, mapping_is_held, registrations,
    resources, turn, turns_until, warm_up,
};
use crate::tests::job_program::JobProgram;
use crate::tests::mem_client::{Client, FREE, PAGE, read_write};
use crate::tests::msg::{READ, WRITE, copying, moving, pair, query, receive, send};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

const WRONG: AxiomError = AxiomError::WrongKind;
const ABSENT: AxiomError = AxiomError::PageUnavailable;
const INVALID: AxiomError = AxiomError::InvalidArgument;
const STALE: AxiomError = AxiomError::InvalidHandle;
const DENIED: AxiomError = AxiomError::AccessDenied;
const FULL: AxiomError = AxiomError::OutOfMemory;
const BUSY: AxiomError = AxiomError::Busy;
const GONE: AxiomError = AxiomError::NotFound;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;
const HOLE: u64 = user::WINDOW_START;
const BUFFER: u64 = DATA + PAGE;

pub(super) fn run() {
    let mut c = Checks::new("delegate-negative");
    warm_up();
    let before = resources();
    for (name, check) in [
        (
            "refusals release everything",
            creation_errors as fn(&mut Checks),
        ),
        ("creation shortages leave nothing", creation_shortages),
        (
            "two holds on a changing output leave nothing",
            changing_output,
        ),
        ("process control refusals leave nothing", control_errors),
        ("thread name refusals leave nothing", thread_names),
        ("thread rights and state checks leave nothing", thread_rules),
        ("target address limits leave nothing", entry_limits),
        ("two callers starting one process leave nothing", start_race),
        ("mapping refusals leave nothing", mapping_rights),
        ("the process limit leaves nothing", process_limit),
        ("install refusals leave nothing", install_errors),
        ("a full target leaves nothing", install_capacity),
        ("install and start leave nothing", install_start),
        ("processes in messages leave nothing", process_messages),
        ("the runtime creation leaves nothing", runtime),
    ] {
        check(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (before.clone(), 0));
    }
    c.finish();
}

fn proxy() -> Proxy {
    Proxy::for_version(version::CURRENT, &[]).0
}

#[derive(Debug, PartialEq, Eq)]
struct HeldResources {
    counts: Counts,
    heap: usize,
    free_handles: usize,
    process_places: usize,
    registrations: u32,
}

fn held(p: &Proxy) -> HeldResources {
    let id = process::object_id(p.process()).expect("the caller");
    let free_handles = objects::with_objects(|arena, _| {
        let caller = arena
            .get(id)
            .expect("live caller")
            .as_process()
            .expect("process");
        caller.lock_handles().handles.free_slots()
    });
    let (counts, heap) = resources();
    HeldResources {
        counts,
        heap,
        free_handles,
        process_places: process::unsettled_for_test(),
        registrations: registrations(),
    }
}

fn refused<T: Debug + PartialEq>(
    (c, p): (&mut Checks, &mut Proxy),
    (name, error): (&str, AxiomError),
    call: impl FnOnce(&mut Proxy) -> Result<T, AxiomError>,
) {
    let before = held(p);
    let result = call(p);
    c.check(name)
        .equals((result, held(p)), (Err(error), before));
}

fn without_page(p: &mut Proxy, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    let space = p.space();
    space.change(BUFFER, PageChange::Leave);
    p.post(number, args);
    assert!(
        turns_until(|| is_waiting(p.slot()) || p.is_done()),
        "call returns or waits"
    );
    space.refuse();
    let result = p.finish();
    space.change(BUFFER, PageChange::Arrive);
    result
}

/// Fills the caller table without using its mailbox, which can be in a call.
fn fill_handles(p: &Proxy, source: Handle, free: usize) -> Vec<Handle> {
    process::refuse_handle_growth(p.process(), true);
    let id = process::object_id(p.process()).expect("the caller");
    objects::with_objects(|arena, _| {
        process::with_handles(arena, id, |arena, handles| {
            let (kind, _, object) = handles.resolve(source)?;
            (free..handles.free_slots())
                .map(|_| {
                    objects::delegate_resolved(
                        arena,
                        (Access::new(kind, Rights::READ), object),
                        handles,
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        })
    })
    .expect("fill handles")
}

fn close_fillers(p: &Proxy, fillers: Vec<Handle>) {
    process::refuse_handle_growth(p.process(), false);
    for handle in fillers {
        process::close_in(p.process(), handle).expect("close filler");
    }
}

fn call_create(p: &mut Proxy, output: u64) -> Result<u64, AxiomError> {
    p.call(syscall::PROCESS_CREATE, [PATH_A, output, 0, 0, 0])
}

fn creation_errors(c: &mut Checks) {
    let (mut old, _) = Proxy::new(&[]);
    c.check("a legacy program reaches none of the process control calls")
        .equals(
            [
                syscall::PROCESS_CREATE,
                syscall::PROCESS_INSTALL,
                syscall::PROCESS_END,
                syscall::PROCESS_EXIT_INFO,
            ]
            .map(|call| old.call(call, [0; 5])),
            [Err(INVALID); 4],
        );
    drop(old);

    let mut p = proxy();
    let own_space = p
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .expect("own space");
    let before = resources();
    let mut bad = REQUEST.encode();
    bad[20] = 2;
    p.write(PATH_A, &bad);
    c.check("bad flags precede the output check")
        .equals(call_create(&mut p, HOLE), Err(INVALID));
    c.check("an unmapped input is refused").equals(
        p.call(syscall::PROCESS_CREATE, [HOLE, PATH_B, 0, 0, 0]),
        Err(INVALID),
    );
    let stale = abi::process::ProcessRequest { job: 1, ..REQUEST };
    c.check("a wrong version precedes a stale job").equals(
        create(
            &mut p,
            abi::process::ProcessRequest {
                version: version::LEGACY,
                ..stale
            },
        ),
        Err(AxiomError::AbiMismatch),
    );
    c.check("a stale fault port takes precedence over a job of the wrong kind")
        .equals(
            create(
                &mut p,
                abi::process::ProcessRequest {
                    version: version::Version::new(0, 0),
                    job: own_space,
                    fault_port: 1,
                    ..REQUEST
                },
            ),
            Err(STALE),
        );
    c.check("a live handle of another kind is refused as a job")
        .equals(
            create(
                &mut p,
                abi::process::ProcessRequest {
                    job: own_space,
                    ..REQUEST
                },
            ),
            Err(AxiomError::WrongKind),
        );
    p.write(PATH_A, &stale.encode());
    c.check("bad output precedes the stale job")
        .equals(call_create(&mut p, HOLE), Err(INVALID));

    p.write(PATH_A, &REQUEST.encode());
    let taken = crate::memory::take_every_frame();
    let invalid = call_create(&mut p, HOLE);
    let full = call_create(&mut p, PATH_B);
    crate::memory::give_back(taken);
    c.check("a bad output wins over no free frame")
        .equals((invalid, full), (Err(INVALID), Err(FULL)));

    let space = p.space();
    space.change(BUFFER, PageChange::Leave);
    p.post(syscall::PROCESS_CREATE, [PATH_A, BUFFER, 0, 0, 0]);
    assert!(turns_until(|| is_waiting(p.slot())), "waits for the output");
    space.refuse();
    c.check("an absent output that cannot be supplied undoes creation")
        .equals(p.finish(), Err(AxiomError::PageUnavailable));
    space.change(BUFFER, PageChange::Arrive);
    c.check("refusals leave resource counts alone")
        .equals(resources(), before);

    for name in [b'"', b'\n', 0x80] {
        let mut bad = REQUEST.encode();
        bad[24] = name;
        p.write(PATH_A, &bad);
        c.check("a process name rejects a disallowed byte")
            .equals(call_create(&mut p, PATH_B), Err(INVALID));
    }
    let mut bad = REQUEST.encode();
    bad[55] = b'a';
    p.write(PATH_A, &bad);
    c.check("padding cannot hide another byte")
        .equals(call_create(&mut p, PATH_B), Err(INVALID));
}

fn creation_shortages(c: &mut Checks) {
    let mut p = proxy();
    let source = Handle::from_raw(
        u32::try_from(
            p.call(syscall::THREAD_SELF, [0; 5])
                .expect("a thread handle"),
        )
        .expect("handle width"),
    );

    for (name, request, error) in [
        (
            "an older provisional version is refused",
            version::Version::new(1, version::CURRENT.minor - 1),
            AxiomError::AbiMismatch,
        ),
        (
            "a later provisional version is refused",
            version::Version::new(1, version::CURRENT.minor + 1),
            AxiomError::AbiMismatch,
        ),
        (
            "another major version is refused",
            version::Version::new(2, 0),
            AxiomError::AbiMismatch,
        ),
    ] {
        let request = abi::process::ProcessRequest {
            version: request,
            ..REQUEST
        };
        refused((c, &mut p), (name, error), |p| create(p, request));
    }
    for (name, offset, byte, error) in [
        ("a reserved request byte must be zero", 56, 1, INVALID),
        ("a fault port needs version zero", 8, 1, INVALID),
        ("a job wider than a handle is stale", 4, 1, STALE),
    ] {
        let mut request = REQUEST.encode();
        *request.get_mut(offset).expect("request byte") = byte;
        p.write(PATH_A, &request);
        refused((c, &mut p), (name, error), |p| call_create(p, PATH_B));
    }

    p.write(PATH_A, &REQUEST.encode());
    p.write(BUFFER, &REQUEST.encode());
    refused(
        (c, &mut p),
        ("creation needs a writable output", INVALID),
        |p| call_create(p, CODE_BASE),
    );
    refused(
        (c, &mut p),
        ("a refused input page precedes the bad output", ABSENT),
        |p| without_page(p, syscall::PROCESS_CREATE, [BUFFER, HOLE, 0, 0, 0]),
    );

    let objects = Fillers::leaving(1);
    refused(
        (c, &mut p),
        ("creation needs two object slots", FULL),
        |p| call_create(p, PATH_B),
    );
    drop(objects);
    let handles = fill_handles(&p, source, 1);
    refused(
        (c, &mut p),
        ("creation needs two handle slots", FULL),
        |p| call_create(p, PATH_B),
    );
    close_fillers(&p, handles);
}

static CREATOR_PAUSED: AtomicBool = AtomicBool::new(false);
static LET_CREATOR_GO: AtomicBool = AtomicBool::new(false);

fn changing_output(c: &mut Checks) {
    for before_publish in [false, true] {
        let (mut p, _) = Client::new(&[]);
        let mut unmapper = p.proxy.sibling();
        // Warm the page tables so the two snapshots differ only if a call leaks.
        p.map_new(FREE, PAGE).expect("warm mapping");
        p.unmap(FREE, PAGE).expect("remove warm mapping");
        let source = unmapper.thread;
        let before = held(&p.proxy);
        p.map_new(FREE, PAGE).expect("map the output");
        let request = if before_publish {
            REQUEST
        } else {
            abi::process::ProcessRequest { job: 1, ..REQUEST }
        };
        p.proxy.write(PATH_A, &request.encode());
        let create_args = [PATH_A, FREE, 0, 0, 0];

        if before_publish {
            CREATOR_PAUSED.store(false, Ordering::Relaxed);
            LET_CREATOR_GO.store(false, Ordering::Relaxed);
            arm(1, || {
                CREATOR_PAUSED.store(true, Ordering::Relaxed);
                while !LET_CREATOR_GO.load(Ordering::Relaxed) {
                    turn();
                }
            });
            p.proxy.post(syscall::PROCESS_CREATE, create_args);
            assert!(
                turns_until(|| CREATOR_PAUSED.load(Ordering::Relaxed)),
                "the first creation hold finishes"
            );
        }

        let fillers = fill_handles(&p.proxy, source, 0);
        let (number, args) = p.unmap_args(FREE, PAGE);
        hold_mapping_at(Some((unmapper.slot, MappingPause::BeforeFinish)));
        unmapper.post(number, args);
        assert!(
            turns_until(mapping_is_held),
            "unmap has marked the output range"
        );
        if before_publish {
            LET_CREATOR_GO.store(true, Ordering::Relaxed);
        } else {
            p.proxy.post(syscall::PROCESS_CREATE, create_args);
        }
        assert!(
            turns_until(|| is_waiting(p.proxy.slot()) || p.proxy.is_done()),
            "create waits or returns"
        );
        let waited = is_waiting(p.proxy.slot());
        hold_mapping_at(None);
        assert_eq!(unmapper.finish(), Ok(0));
        let result = p.proxy.finish();
        close_fillers(&p.proxy, fillers);
        let message = if before_publish {
            "a changing output precedes a full table in the publish hold"
        } else {
            "a changing output precedes a stale job and a full table"
        };
        c.check(message).equals(
            (waited, result, held(&p.proxy)),
            (true, Err(INVALID), before),
        );
    }
}

fn control_errors(c: &mut Checks) {
    let mut p = proxy();
    let child = create(&mut p, REQUEST).expect("child");
    let read_only = p.duplicate(child.process, Rights::READ).expect("read only");
    let admin_only = p
        .duplicate(child.process, Rights::ADMIN)
        .expect("admin only");
    let stale = Handle::from_raw(1);
    for (name, target, error) in [
        ("end needs ADMIN", read_only, DENIED),
        ("end requires a process", child.address_space, WRONG),
        ("end refuses a stale handle", stale, STALE),
    ] {
        refused((c, &mut p), (name, error), |p| end(p, target));
    }

    for (name, target, output, error) in [
        (
            "exit info needs READ before looking at the output",
            admin_only,
            HOLE,
            DENIED,
        ),
        (
            "exit info requires a process before looking at the output",
            child.address_space,
            HOLE,
            WRONG,
        ),
        (
            "exit info refuses a stale handle before looking at the output",
            stale,
            HOLE,
            STALE,
        ),
        (
            "exit info checks write access before Busy",
            read_only,
            CODE_BASE,
            INVALID,
        ),
        (
            "exit info checks the output address before Busy",
            read_only,
            HOLE,
            INVALID,
        ),
    ] {
        refused((c, &mut p), (name, error), |p| {
            p.call(syscall::PROCESS_EXIT_INFO, [raw(target), output, 0, 0, 0])
        });
    }

    let args = [raw(read_only), BUFFER, 0, 0, 0];
    refused(
        (c, &mut p),
        ("Busy wins over an absent output page", BUSY),
        |p| without_page(p, syscall::PROCESS_EXIT_INFO, args),
    );
    end(&mut p, admin_only).expect("end with ADMIN");
    p.wait(read_only).expect("wait for settlement");
    refused(
        (c, &mut p),
        ("settled exit info needs the output page", ABSENT),
        |p| without_page(p, syscall::PROCESS_EXIT_INFO, args),
    );
}

fn thread_names(c: &mut Checks) {
    let mut p = proxy();
    let child = create(&mut p, REQUEST).expect("child");
    let read_only = p.duplicate(child.process, Rights::READ).expect("read only");

    for (name, target, flags, pointer, error) in [
        (
            "thread creation checks a stale handle before flags and name",
            1,
            1,
            HOLE,
            STALE,
        ),
        (
            "thread creation checks kind before flags and name",
            raw(child.address_space),
            1,
            HOLE,
            WRONG,
        ),
        (
            "thread creation checks WRITE before flags and name",
            raw(read_only),
            1,
            HOLE,
            DENIED,
        ),
        (
            "thread creation checks flags before a missing name page",
            raw(child.process),
            1,
            BUFFER,
            INVALID,
        ),
        (
            "thread creation rejects an unmapped name",
            raw(child.process),
            0,
            HOLE,
            INVALID,
        ),
    ] {
        refused((c, &mut p), (name, error), |p| {
            if pointer == BUFFER {
                without_page(p, syscall::THREAD_CREATE, [target, flags, pointer, 0, 0])
            } else {
                p.call(syscall::THREAD_CREATE, [target, flags, pointer, 0, 0])
            }
        });
    }
    refused(
        (c, &mut p),
        ("thread creation needs the name page", ABSENT),
        |p| {
            without_page(
                p,
                syscall::THREAD_CREATE,
                [raw(child.process), 0, BUFFER, 0, 0],
            )
        },
    );

    for (offset, byte) in [(0, b'"'), (0, b'\n'), (0, 0x80), (31, b'a')] {
        let mut name = [0; Name::SIZE];
        *name.get_mut(offset).expect("a name byte") = byte;
        p.write(BUFFER, &name);
        refused(
            (c, &mut p),
            ("thread creation refuses a malformed name", INVALID),
            |p| thread_create(p, child.process, BUFFER),
        );
    }

    let fillers = fill_handles(&p, child.process, 0);
    refused(
        (c, &mut p),
        ("bad thread name precedes resource exhaustion", INVALID),
        |p| thread_create(p, child.process, BUFFER),
    );
    close_fillers(&p, fillers);

    let ready = prepare(&p, child, (Program::Sleeper, [1 << 30, 0]));
    let thread = thread_create(&mut p, child.process, 0).expect("new thread");
    thread_start(&mut p, thread, ready).expect("start");
    refused(
        (c, &mut p),
        ("bad thread name precedes a running target", INVALID),
        |p| thread_create(p, child.process, BUFFER),
    );
    end(&mut p, child.process).expect("end");
    p.wait(read_only).expect("wait for settlement");
    refused(
        (c, &mut p),
        ("bad thread name precedes an ended target", INVALID),
        |p| thread_create(p, child.process, BUFFER),
    );
}

fn handle_rights(p: &mut Proxy, target: Handle) -> u32 {
    p.call(syscall::HANDLE_INFO, [raw(target), PATH_B, 0, 0, 0])
        .expect("handle_info");
    let mut record = [0; HandleInfo::SIZE];
    p.read(PATH_B, &mut record);
    let (words, _) = record.as_chunks::<4>();
    u32::from_le_bytes(*words.get(1).expect("the rights word"))
}

fn thread_rules(c: &mut Checks) {
    let mut p = proxy();
    let ProcessCreated {
        process: child,
        address_space,
        ..
    } = create(&mut p, REQUEST).expect("child");
    c.check("the two objects have the documented rights")
        .equals(
            [
                handle_rights(&mut p, child),
                handle_rights(&mut p, address_space),
            ],
            [CREATED_PROCESS_RIGHTS, CREATED_SPACE_RIGHTS].map(|rights| u32::from(rights.bits())),
        );
    let ready = prepare(
        &p,
        ProcessCreated {
            process: child,
            address_space,
            entry_library: 0,
        },
        (Program::Sleeper, [1 << 30, 0]),
    );
    let waiting = thread_create(&mut p, child, 0).expect("a second startable thread");
    let mut threads = Vec::new();
    for rights in [
        Rights::WRITE,
        Rights::WRITE | Rights::READ,
        Rights::WRITE | Rights::ADMIN,
    ] {
        let weak = p.duplicate(child, rights).expect("limited process handle");
        let thread = thread_create(&mut p, weak, 0).expect("create a thread");
        c.check("thread rights are limited by the process handle")
            .equals(handle_rights(&mut p, thread), u32::from(rights.bits()));
        threads.push(thread);
        c.check("only ADMIN starts a thread").equals(
            thread_start(&mut p, thread, ready),
            if rights.contains(Rights::ADMIN) {
                Ok(0)
            } else {
                Err(DENIED)
            },
        );
        p.close(weak).expect("close");
    }
    let (first, third) = (
        *threads.first().expect("first thread"),
        *threads.last().expect("third thread"),
    );
    let another = p
        .duplicate(child, Rights::WRITE | Rights::ADMIN)
        .expect("another process handle");
    c.check("a running process refuses another created thread")
        .equals(thread_create(&mut p, another, 0), Err(BUSY));
    c.check("a live thread is AlreadyExists").equals(
        thread_start(&mut p, third, ready),
        Err(AxiomError::AlreadyExists),
    );

    c.check("the other created thread cannot start after the first")
        .equals(thread_start(&mut p, waiting, ready), Err(BUSY));

    let owner = p.process();
    let grant = |rights| {
        process::grant_in(owner, Access::new(ObjectKind::Process, rights), owner)
            .expect("self handle")
    };
    let own = grant(Rights::WRITE);
    let read_only = grant(Rights::READ);
    let own_thread = thread_create(&mut p, own, 0).expect("a thread in the running caller");
    c.check("the caller may use a handle for its own process")
        .equals(
            handle_rights(&mut p, own_thread),
            u32::from(Rights::WRITE.bits()),
        );
    c.check("even its own process handle needs WRITE")
        .equals(thread_create(&mut p, read_only, HOLE), Err(DENIED));
    p.close(own_thread).expect("close");
    p.close(own).expect("close");
    p.close(read_only).expect("close");

    c.check("an external end succeeds")
        .equals(end(&mut p, child), Ok(0));
    c.check("an ended target takes no threads")
        .equals(thread_create(&mut p, child, 0), Err(GONE));
    c.check("a thread without ADMIN still fails the rights check")
        .equals(thread_start(&mut p, first, ready), Err(DENIED));
}

fn entry_limits(c: &mut Checks) {
    let mut p = proxy();
    let name = Name::decode([b'A'; Name::SIZE]).expect("all name bytes");
    let child = create(&mut p, abi::process::ProcessRequest { name, ..REQUEST }).expect("child");
    p.write(BUFFER, &Name::new("child-entry").expect("name").encode());
    let first = thread_create(&mut p, child.process, BUFFER).expect("first");
    let second = thread_create(&mut p, child.process, 0).expect("second");
    let at_lowest = ThreadStart {
        entry: user::WINDOW_START,
        stack: user::WINDOW_END,
        ..ThreadStart::default()
    };
    let outside = ThreadStart {
        entry: user::WINDOW_START - 1,
        ..at_lowest
    };
    c.check("entry below the limit is refused")
        .equals(thread_start(&mut p, first, outside), Err(INVALID));
    c.check("entry at the upper limit is refused").equals(
        thread_start(
            &mut p,
            first,
            ThreadStart {
                entry: user::WINDOW_END,
                ..at_lowest
            },
        ),
        Err(INVALID),
    );
    c.check("entry at the lower limit and stack at the top pass")
        .equals(thread_start(&mut p, first, at_lowest), Ok(0));

    let status = p.call(syscall::WAIT, [raw(child.process), PATH_B, 0, 0, 0]);
    let info = exit_info(&mut p, child.process);
    c.check("the unmapped instruction has the full memory fault record")
        .equals(
            (status, info),
            (
                Ok(0),
                Ok(ExitInfo::Faulted(abi::process::ExitFault {
                    address: Some(user::WINDOW_START),
                    instruction: user::WINDOW_START,
                    detail: (0x14u64 << 32) | 14,
                    class: 1,
                    cause: 1,
                    access: 4,
                })),
            ),
        );
    p.close(child.process).expect("close the process");
    c.check("a thread retains its limits after its process goes")
        .equals(
            [outside, at_lowest].map(|entry| thread_start(&mut p, second, entry)),
            [Err(INVALID), Err(GONE)],
        );
}

fn start_race(c: &mut Checks) {
    let mut p = proxy();
    let mut sibling = p.sibling();
    let child = create(&mut p, REQUEST).expect("child");
    let ready = prepare(&p, child, (Program::Sleeper, [1 << 30, 0]));
    let first = thread_create(&mut p, child.process, 0).expect("first thread");
    let second = thread_create(&mut p, child.process, 0).expect("second thread");
    p.write(PATH_A, &ready.encode());
    p.post(syscall::THREAD_START, [raw(first), PATH_A, 0, 0, 0]);
    sibling.post(syscall::THREAD_START, [raw(second), PATH_A, 0, 0, 0]);
    let started = [p.finish(), sibling.finish()];
    c.check("exactly one first start wins in a process").equals(
        started == [Ok(0), Err(BUSY)] || started == [Err(BUSY), Ok(0)],
        true,
    );

    let (live, created) = if started.first() == Some(&Ok(0)) {
        (first, second)
    } else {
        (second, first)
    };
    p.post(syscall::PROCESS_END, [raw(child.process), 0, 0, 0, 0]);
    assert!(
        turns_until(|| p.is_done()),
        "end finishes without a reaper step"
    );
    assert_eq!(p.finish(), Ok(0));
    let [live, created] = [live, created].map(|thread| {
        p.post(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0]);
        assert!(
            turns_until(|| p.is_done()),
            "start checks without a reaper step"
        );
        p.finish()
    });
    c.check("an ended process distinguishes a live thread from a created one")
        .equals((live, created), (Err(AxiomError::AlreadyExists), Err(GONE)));
}

fn mapping_rights(c: &mut Checks) {
    let (mut p, _) = Client::new(&[]);
    let child = create(&mut p.proxy, REQUEST).expect("child");
    let object = p.create(PAGE, Rights::READ).expect("read-only memory");
    let request = MapRequest {
        address: FREE,
        ..read_write(object, PAGE)
    };
    let wx = Permissions::from_bits(7).expect("known permission bits");
    c.check("mapping uses the caller's object rights and forbids write with execute")
        .equals(
            [
                request,
                MapRequest {
                    permissions: wx.bits(),
                    maximum: wx.bits(),
                    ..request
                },
            ]
            .map(|request| {
                p.proxy.write(PATH_A, &request.encode());
                p.proxy.call(
                    syscall::ADDRESS_SPACE_MAP,
                    [raw(child.address_space), PATH_A, 0, 0, 0],
                )
            }),
            [Err(DENIED), Err(INVALID)],
        );

    let driver = process::object_id(p.proxy.process()).expect("driver");
    let registers = objects::with_objects(|arena, _| {
        let space = process::address_space_id(arena, driver).expect("the driver's space");
        let registers = Object::Memory(MemoryObject::test_registers(space));
        let id = arena.insert(registers).expect("register object");
        process::with_handles(arena, driver, |_, handles| {
            handles.insert(
                Access::new(ObjectKind::MemoryRegion, Rights::READ | Rights::WRITE),
                id,
            )
        })
        .expect("a register handle")
    });
    p.proxy.write(
        PATH_A,
        &MapRequest {
            address: FREE,
            ..read_write(registers, PAGE)
        }
        .encode(),
    );
    c.check("device registers can only be mapped in their driver's space")
        .equals(
            p.proxy.call(
                syscall::ADDRESS_SPACE_MAP,
                [raw(child.address_space), PATH_A, 0, 0, 0],
            ),
            Err(DENIED),
        );
}

fn process_limit(c: &mut Checks) {
    let root = objects::boot_handles().expect("boot").root;
    let (mut p, grants) = Proxy::for_version(version::CURRENT, &[(root, Rights::READ)]);
    let file = p
        .open(
            *grants.first().expect("root"),
            "bin/hello",
            u64::from(Rights::READ.bits()),
        )
        .expect("program file");
    let children: Vec<_> = (0..31)
        .map(|_| create(&mut p, REQUEST).expect("room for a created process"))
        .collect();
    let child = *children.last().expect("a child");
    let id = behind(&p, child.process);
    c.check("31 created processes and their creator exhaust both paths")
        .equals(
            (create(&mut p, REQUEST), p.spawn(file, &[], b"")),
            (Err(FULL), Err(FULL)),
        );

    p.post(syscall::PROCESS_END, [raw(child.process), 0, 0, 0, 0]);
    assert!(
        turns_until(|| p.is_done()),
        "end completes without the reaper"
    );
    assert_eq!(p.finish(), Ok(0));
    while objects::with_objects(|arena, _| process::address_space_id(arena, id).is_ok()) {
        reaper::run_one_step();
    }
    p.write(PATH_A, &REQUEST.encode());
    p.post(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0]);
    assert!(
        turns_until(|| p.is_done()),
        "create completes without the reaper"
    );
    c.check("a released root does not count as a settled process")
        .equals(p.finish(), Err(FULL));

    p.post(syscall::SPAWN, [raw(file), 0, 0, 0, 0]);
    assert!(
        turns_until(|| p.is_done()),
        "spawn refuses the last place without the reaper"
    );
    c.check("spawn refuses a free root while the process is unsettled")
        .equals(p.finish(), Err(FULL));

    reaper::run_one_step();
    c.check("the settled result exists while its handle remains")
        .equals(exit_info(&mut p, child.process), Ok(ExitInfo::Ended));
    let another = create(&mut p, REQUEST).expect("new room");
    p.close(another.process).expect("free its place");
    let spawned = p
        .spawn(file, &[], b"")
        .expect("spawn uses the released place");
    p.close(spawned).expect("close spawned process");
}

fn install_errors(c: &mut Checks) {
    let mut p = proxy();
    let child = create(&mut p, REQUEST).expect("child");
    let target = child.process;
    let read_only = p.duplicate(target, READ).expect("process without WRITE");
    let (sender, reader) = pair(&mut p, 1, 8);
    let (other, _) = pair(&mut p, 1, 0);
    let (old, _) = p.channel().expect("legacy pair");
    let memory = p
        .call(
            syscall::MEMORY_CREATE,
            [
                PAGE,
                u64::from((READ | Rights::TRANSFER | Rights::DUPLICATE).bits()),
                0,
                0,
                0,
            ],
        )
        .map(crate::tests::msg::handle)
        .expect("transferable memory");
    let local = p.duplicate(other, WRITE).expect("without TRANSFER");
    let move_only = p
        .duplicate(other, WRITE | Rights::TRANSFER)
        .expect("without DUPLICATE");
    let stale = Handle::from_raw(0);

    for (name, args, error) in [
        ("stale target wins over every argument", [0; 5], STALE),
        (
            "wrong target kind wins over a bad count",
            [raw(reader), 0, 0, 0, 0],
            WRONG,
        ),
        (
            "target WRITE wins over a bad count",
            [raw(read_only), 0, 0, 0, 0],
            DENIED,
        ),
        (
            "empty install",
            [raw(target), PATH_A, 0, PATH_B, 0],
            INVALID,
        ),
        (
            "install is bounded at eight",
            [raw(target), PATH_A, 9, PATH_B, 0],
            INVALID,
        ),
        (
            "the input must be mapped",
            [raw(target), HOLE, 1, PATH_B, 0],
            INVALID,
        ),
    ] {
        refused((c, &mut p), (name, error), |p| {
            p.call(syscall::PROCESS_INSTALL, args)
        });
    }

    let bad_op = HandleTransfer {
        operation: 4,
        ..moving(stale, READ)
    };
    let bad_right = HandleTransfer {
        rights: 0x1_0000,
        ..moving(stale, READ)
    };
    let denied = moving(local, WRITE);
    let unsupported = moving(target, READ);
    let stale = moving(stale, READ);
    for (name, transfer, error) in [
        ("unknown operation", bad_op, INVALID),
        ("unknown right", bad_right, INVALID),
        ("move needs TRANSFER", denied, DENIED),
        ("copy needs DUPLICATE", copying(move_only, WRITE), DENIED),
        (
            "installed rights must be held",
            moving(move_only, READ),
            DENIED,
        ),
        ("cannot copy a reader", copying(reader, READ), DENIED),
        (
            "cannot install an old endpoint",
            moving(old, READ),
            UNSUPPORTED,
        ),
        (
            "cannot install a created process in itself",
            unsupported,
            UNSUPPORTED,
        ),
    ] {
        let args = install_args(&mut p, target, &[transfer]);
        refused((c, &mut p), (name, error), |p| {
            p.call(syscall::PROCESS_INSTALL, args)
        });
    }
    for operation in [TransferOperation::MoveLent, TransferOperation::CopyLent] {
        let args = install_args(
            &mut p,
            target,
            &[HandleTransfer::new(memory, operation, READ)],
        );
        refused(
            (c, &mut p),
            ("cannot install lent memory", UNSUPPORTED),
            |p| p.call(syscall::PROCESS_INSTALL, args),
        );
    }
    for (name, transfers, error) in [
        ("duplicate wins over stale", [stale, stale], INVALID),
        ("stale wins over missing TRANSFER", [denied, stale], STALE),
        ("stale wins over unsupported", [unsupported, stale], STALE),
        (
            "missing TRANSFER wins over unsupported",
            [unsupported, denied],
            DENIED,
        ),
    ] {
        let args = install_args(&mut p, target, &transfers);
        refused((c, &mut p), (name, error), |p| {
            p.call(syscall::PROCESS_INSTALL, args)
        });
        refused(
            (c, &mut p),
            ("native send has the same precedence", error),
            |p| send(p, sender, b"", &transfers),
        );
    }
    for (transfer, error) in [(stale, STALE), (denied, DENIED), (unsupported, UNSUPPORTED)] {
        let mut args = install_args(&mut p, target, &[transfer]);
        args[3] = BUFFER;
        refused(
            (c, &mut p),
            ("source refusal wins over absent output", error),
            |p| without_page(p, syscall::PROCESS_INSTALL, args),
        );
    }

    let mut args = install_args(&mut p, target, &[stale]);
    args[3] = HOLE;
    refused(
        (c, &mut p),
        ("the output mapping wins over a stale source", INVALID),
        |p| p.call(syscall::PROCESS_INSTALL, args),
    );
    let mut args = install_args(&mut p, target, &[copying(other, WRITE)]);
    p.write(BUFFER, &copying(other, WRITE).encode());
    args[1] = BUFFER;
    refused(
        (c, &mut p),
        ("an absent input can be refused", ABSENT),
        |p| without_page(p, syscall::PROCESS_INSTALL, args),
    );
    args[1] = PATH_A;
    args[3] = BUFFER;
    refused(
        (c, &mut p),
        ("an absent output can be refused", ABSENT),
        |p| without_page(p, syscall::PROCESS_INSTALL, args),
    );

    p.post(syscall::PROCESS_END, [raw(target), 0, 0, 0, 0]);
    assert!(
        turns_until(|| p.is_done()),
        "the child is marked before teardown"
    );
    assert_eq!(p.finish(), Ok(0));
    let valid = copying(other, WRITE);
    install_state_refusals(
        (c, &mut p),
        (target, [stale, denied, unsupported]),
        (valid, GONE),
    );
    p.wait(target).expect("the target settles");
    install_state_refusals(
        (c, &mut p),
        (target, [stale, denied, unsupported]),
        (valid, GONE),
    );

    let mut args = install_args(&mut p, target, &[valid]);
    args[3] = BUFFER;
    refused(
        (c, &mut p),
        ("settled target wins over absent output", GONE),
        |p| without_page(p, syscall::PROCESS_INSTALL, args),
    );
}

fn install_state_refusals(
    (c, p): (&mut Checks, &mut Proxy),
    (target, [stale, denied, unsupported]): (Handle, [HandleTransfer; 3]),
    (valid, state): (HandleTransfer, AxiomError),
) {
    for (name, transfer, error) in [
        ("stale source wins over target state", stale, STALE),
        ("denied source wins over target state", denied, DENIED),
        (
            "unsupported source wins over target state",
            unsupported,
            UNSUPPORTED,
        ),
        ("valid source reaches target state", valid, state),
    ] {
        let args = install_args(p, target, &[transfer]);
        refused((c, p), (name, error), |p| {
            p.post(syscall::PROCESS_INSTALL, args);
            assert!(
                turns_until(|| p.is_done()),
                "install refuses without a teardown turn"
            );
            p.finish()
        });
    }
}

fn install_capacity(c: &mut Checks) {
    let mut p = proxy();
    let child = create(&mut p, REQUEST).expect("child");
    let target = behind(&p, child.process);
    let object = behind(&p, child.address_space);
    objects::with_objects(|arena, _| {
        process::with_handles::<_, AxiomError>(arena, target, |arena, handles| {
            for _ in 7..handles.free_slots() {
                let access = Access::new(ObjectKind::AddressSpace, READ);
                objects::delegate_resolved(arena, (access, object), handles)?;
            }
            Ok(())
        })
        .expect("fill the target");
    });
    objects::with_objects(|arena, _| {
        process::process_mut(arena, target)
            .expect("target")
            .lock_handles()
            .handles
            .refuse_growth(true);
    });
    let sources: [Handle; MESSAGE_HANDLES] = core::array::from_fn(|_| pair(&mut p, 1, 0).0);
    let transfers = sources.map(|handle| moving(handle, READ));
    let marker = [0xa5; MESSAGE_HANDLES * size_of::<u64>()];
    p.write(PATH_B, &marker);
    let args = install_args(&mut p, child.process, &transfers);
    refused(
        (c, &mut p),
        ("eight handles cannot fit in seven free slots", FULL),
        |p| p.call(syscall::PROCESS_INSTALL, args),
    );
    let mut absent_output = args;
    absent_output[3] = BUFFER;
    refused(
        (c, &mut p),
        ("full target wins over absent output", FULL),
        |p| without_page(p, syscall::PROCESS_INSTALL, absent_output),
    );
    objects::with_objects(|arena, _| {
        process::process_mut(arena, target)
            .expect("target")
            .lock_handles()
            .handles
            .refuse_growth(false);
    });

    let page_refusal = without_page(&mut p, syscall::PROCESS_INSTALL, absent_output);
    let mut output = [0; MESSAGE_HANDLES * size_of::<u64>()];
    p.read(PATH_B, &mut output);
    let free = objects::with_objects(|arena, _| {
        arena
            .get(target)
            .expect("target")
            .as_process()
            .expect("process")
            .lock_handles()
            .handles
            .free_slots()
    });
    c.check("handle_growth_batch_atomic").equals(
        (
            page_refusal,
            output,
            free,
            sources
                .into_iter()
                .all(|handle| query(&mut p, handle).is_ok()),
        ),
        (Err(ABSENT), marker, 7, true),
    );
    let objects = sources.map(|source| behind(&p, source));
    let result = p.call(syscall::PROCESS_INSTALL, args);
    let mut output = [[0; size_of::<u64>()]; MESSAGE_HANDLES];
    p.read(PATH_B, output.as_flattened_mut());
    let installed = output.map(|word| crate::tests::msg::handle(u64::from_le_bytes(word)));
    let entries = objects::with_objects(|arena, _| {
        let child = arena
            .get(target)
            .expect("target")
            .as_process()
            .expect("process");
        installed.map(|handle| child.lock_handles().handles.resolve(handle))
    });
    c.check("eight output words identify the moved handles in order")
        .equals(
            (
                result,
                entries,
                sources
                    .into_iter()
                    .all(|source| query(&mut p, source) == Err(STALE)),
            ),
            (
                Ok(0),
                objects.map(|id| Ok((ObjectKind::Channel, READ, id))),
                true,
            ),
        );
}

fn install_start(c: &mut Checks) {
    let mut p = proxy();
    let mut sibling = p.sibling();
    let child = create(&mut p, REQUEST).expect("child");
    let start = prepare(&p, child, (Program::Sleeper, [1 << 30, 0]));
    let thread = thread_create(&mut p, child.process, 0).expect("thread");
    let (source, _) = pair(&mut p, 1, 0);
    let args = install_args(&mut p, child.process, &[moving(source, READ)]);
    p.write(BUFFER, &start.encode());
    CREATOR_PAUSED.store(false, Ordering::Relaxed);
    LET_CREATOR_GO.store(false, Ordering::Relaxed);
    arm(1, || {
        CREATOR_PAUSED.store(true, Ordering::Relaxed);
        while !LET_CREATOR_GO.load(Ordering::Relaxed) {
            turn();
        }
    });

    p.post(syscall::PROCESS_INSTALL, args);
    assert!(
        turns_until(|| CREATOR_PAUSED.load(Ordering::Relaxed)),
        "install copied its input"
    );
    sibling.post(syscall::THREAD_START, [raw(thread), BUFFER, 0, 0, 0]);
    assert_eq!(sibling.finish(), Ok(0));
    let before = held(&p);
    LET_CREATOR_GO.store(true, Ordering::Relaxed);
    c.check("starting while the install is between holds leaves its source")
        .equals(
            (p.finish(), held(&p), query(&mut p, source).is_ok()),
            (Err(BUSY), before, true),
        );
    let valid = moving(source, READ);
    let stale = moving(Handle::from_raw(0), READ);
    let denied = p.duplicate(source, WRITE).expect("without TRANSFER");
    let not_started = create(&mut p, REQUEST).expect("another created process");
    install_state_refusals(
        (c, &mut p),
        (
            child.process,
            [
                stale,
                moving(denied, WRITE),
                moving(not_started.process, READ),
            ],
        ),
        (valid, BUSY),
    );
    let mut args = install_args(&mut p, child.process, &[valid]);
    args[3] = BUFFER;
    refused(
        (c, &mut p),
        ("running target wins over absent output", BUSY),
        |p| without_page(p, syscall::PROCESS_INSTALL, args),
    );

    let own = process::grant_in(
        p.process(),
        Access::new(ObjectKind::Process, WRITE),
        p.process(),
    )
    .expect("authority to name the caller");
    let args = install_args(&mut p, own, &[valid]);
    refused(
        (c, &mut p),
        ("installing into the caller is Busy", BUSY),
        |p| p.call(syscall::PROCESS_INSTALL, args),
    );
    p.close(own).expect("close the caller's handle to itself");
}

fn process_messages(c: &mut Checks) {
    let root = objects::boot_handles().expect("boot").root;
    let (mut p, grants) = Proxy::for_version(version::CURRENT, &[(root, READ)]);
    let file = p
        .open(
            *grants.first().expect("root"),
            "bin/hello",
            u64::from(READ.bits()),
        )
        .expect("program");
    let (sender, receiver) = pair(&mut p, 1, 8);
    let (legacy, _) = p.channel().expect("legacy channel");
    let created = create(&mut p, REQUEST).expect("created child");
    let running = create(&mut p, REQUEST).expect("running child");
    let start = prepare(&p, running, (Program::Sleeper, [1 << 30, 0]));
    let thread = thread_create(&mut p, running.process, 0).expect("thread");
    thread_start(&mut p, thread, start).expect("start child");
    let first = thread_create(&mut p, created.process, 0).expect("first thread");
    refused(
        (c, &mut p),
        ("the first start has an invalid entry", INVALID),
        |p| thread_start(p, first, ThreadStart { entry: 0, ..start }),
    );
    let caller = process::object_id(p.process()).expect("creator");
    let first = behind(&p, first);
    let invalid = UserEntry {
        instruction_pointer: start.entry,
        stack_pointer: 0,
        args: [0; 6],
        thread_pointer: 0,
    };
    refused(
        (c, &mut p),
        ("the scheduler refuses an invalid first stack", INVALID),
        |_| {
            objects::with_objects(|arena, _| {
                process::start_thread(arena, (caller, first), (Some(&invalid), None))
            })
        },
    );
    let own = p
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .map(crate::tests::msg::handle)
        .expect("own space");

    for (source, error) in [
        (created.process, UNSUPPORTED),
        (running.process, UNSUPPORTED),
        (created.address_space, UNSUPPORTED),
        (own, DENIED),
    ] {
        refused(
            (c, &mut p),
            ("legacy send still refuses the handle", error),
            |p| p.send(legacy, b"", &[(source, READ)]),
        );
        refused((c, &mut p), ("spawn still refuses the grant", error), |p| {
            p.spawn(file, &[(source, READ)], b"")
        });
    }
    refused(
        (c, &mut p),
        (
            "a failed first start still leaves the process untransferable",
            UNSUPPORTED,
        ),
        |p| send(p, sender, b"", &[moving(created.process, READ)]),
    );
    refused(
        (c, &mut p),
        ("native send refuses the caller's own space", DENIED),
        |p| send(p, sender, b"", &[moving(own, READ)]),
    );

    let process_id = behind(&p, running.process);
    let space_id = behind(&p, created.address_space);
    let target = behind(&p, created.process);
    let args = install_args(
        &mut p,
        created.process,
        &[
            copying(running.process, READ),
            copying(created.address_space, READ),
        ],
    );
    assert_eq!(p.call(syscall::PROCESS_INSTALL, args), Ok(0));
    let mut output = [[0; size_of::<u64>()]; 2];
    p.read(PATH_B, output.as_flattened_mut());
    let installed = output.map(|word| crate::tests::msg::handle(u64::from_le_bytes(word)));
    let entries = objects::with_objects(|arena, _| {
        let child = arena
            .get(target)
            .expect("target")
            .as_process()
            .expect("a process");
        installed.map(|handle| child.lock_handles().handles.resolve(handle))
    });
    c.check("an install returns the child's ordered handles with exactly the named rights")
        .equals(
            entries,
            [
                Ok((ObjectKind::Process, READ, process_id)),
                Ok((ObjectKind::AddressSpace, READ, space_id)),
            ],
        );

    send(
        &mut p,
        sender,
        b"",
        &[
            copying(running.process, READ),
            moving(created.address_space, READ),
        ],
    )
    .expect("send both kinds");
    let (_, received, _) = receive(&mut p, receiver, 0, 2).expect("receive both kinds");
    let received: [abi::channel::ReceivedHandle; 2] = received.try_into().expect("two handles");
    let received = received.map(|item| {
        let handle = crate::tests::msg::handle(item.handle);
        (item.kind, item.rights, behind(&p, handle))
    });
    c.check("native messages carry the process and address space with exactly the named rights")
        .equals(
            (received, query(&mut p, created.address_space).err()),
            (
                [
                    (
                        ObjectKind::Process as u32,
                        u32::from(READ.bits()),
                        process_id,
                    ),
                    (
                        ObjectKind::AddressSpace as u32,
                        u32::from(READ.bits()),
                        space_id,
                    ),
                ],
                Some(STALE),
            ),
        );
    end(&mut p, created.process).expect("end without starting");
    p.wait(created.process)
        .expect("the process that never started settles");
    refused(
        (c, &mut p),
        (
            "an ended process that never started still cannot travel",
            UNSUPPORTED,
        ),
        |p| send(p, sender, b"", &[moving(created.process, READ)]),
    );
    end(&mut p, running.process).expect("end after starting");
    c.check("an ended process that started still travels")
        .equals(
            send(&mut p, sender, b"", &[moving(running.process, READ)]),
            Ok(0),
        );
}

fn runtime(c: &mut Checks) {
    let mut job = JobProgram::start("threadtest", b"");
    c.check("the runtime creates, fills, starts, and waits for a child")
        .equals(job.ask("delegated child"), Ok(String::from("ok")));
    c.check("the creator exits normally")
        .equals(job.end(), UserReturn::Exited(0));
}
