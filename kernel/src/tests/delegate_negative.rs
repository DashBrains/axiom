//! Refusals, precedence, and limits for delegated process control.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::HandleInfo;
use abi::memory::{MapRequest, Permissions};
use abi::process::{CREATED_PROCESS_RIGHTS, CREATED_SPACE_RIGHTS, ExitInfo, Name, ProcessCreated};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user, version};
use alloc::string::String;
use alloc::vec::Vec;
use handle_table::Access;

use crate::arch::paging::PageChange;
use crate::arch::testing::programs::Program;
use crate::arch::user::ThreadStart;
use crate::objects::{self, Object, memory_object::MemoryObject, reaper};
use crate::process::{self, UserReturn};
use crate::tests::checks::Checks;
use crate::tests::delegated::{
    REQUEST, behind, create, end, exit_info, prepare, thread_create, thread_start,
};
use crate::tests::hooks::{is_waiting, registrations, resources, turns_until, warm_up};
use crate::tests::job_program::JobProgram;
use crate::tests::mem_client::{Client, FREE, PAGE, read_write};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

const INVALID: AxiomError = AxiomError::InvalidArgument;
const STALE: AxiomError = AxiomError::InvalidHandle;
const DENIED: AxiomError = AxiomError::AccessDenied;
const FULL: AxiomError = AxiomError::OutOfMemory;
const BUSY: AxiomError = AxiomError::Busy;
const GONE: AxiomError = AxiomError::NotFound;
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
        ("thread rights and state checks leave nothing", thread_rules),
        ("target address limits leave nothing", entry_limits),
        ("two callers starting one process leave nothing", start_race),
        ("mapping refusals leave nothing", mapping_rights),
        ("the process limit leaves nothing", process_limit),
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

fn call_create(p: &mut Proxy, output: u64) -> Result<u64, AxiomError> {
    p.call(syscall::PROCESS_CREATE, [PATH_A, output, 0, 0, 0])
}

fn creation_errors(c: &mut Checks) {
    let (mut old, _) = Proxy::new(&[]);
    c.check("a legacy program reaches none of the three calls")
        .equals(
            [
                syscall::PROCESS_CREATE,
                syscall::PROCESS_END,
                syscall::PROCESS_EXIT_INFO,
            ]
            .map(|call| old.call(call, [0; 5])),
            [Err(INVALID); 3],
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
        process::with_handles_taken(arena, driver, |_, handles| {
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

fn runtime(c: &mut Checks) {
    let mut job = JobProgram::start("threadtest", b"");
    c.check("the runtime creates, fills, starts, and waits for a child")
        .equals(job.ask("delegated child"), Ok(String::from("ok")));
    c.check("the creator exits normally")
        .equals(job.end(), UserReturn::Exited(0));
}
