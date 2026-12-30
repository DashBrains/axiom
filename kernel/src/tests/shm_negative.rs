//! Authority, capacity, and lifetime checks for shared memory and waits.

#![expect(clippy::expect_used, reason = "a QEMU case fails by panicking")]

use abi::channel::{MAX_WAIT, WaitCondition as Ready, WaitEntry};
use abi::memory::{MapRequest, Permissions, RegionInfo};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use alloc::vec::Vec;
use handle_table::Access;

use crate::arch::FaultClass;
use crate::ipc;
use crate::objects::{self, Object, PROCESS_HANDLES};
use crate::process::{self, UserReturn, usermode::UserContext};

use super::checks::Checks;
use super::counts;
use super::proxy::{PATH_A, Proxy, raw};
use super::shm::{ALL, COPY, PAGE, RW, client, create, entry, handle, map, mapping, wait};

const READ: Rights = Rights::READ;
const DUP: Rights = Rights::DUPLICATE;
const TRANSFER: Rights = Rights::TRANSFER;
const DENIED: AxiomError = AxiomError::AccessDenied;
const INVALID: AxiomError = AxiomError::InvalidArgument;

pub(super) fn run() {
    let mut c = Checks::new("shm-negative");
    let baseline = counts();

    copies(&mut c, version::LEGACY);
    copies(&mut c, version::CURRENT);
    refused_kinds(&mut c);
    mapping_permissions(&mut c);
    queue_ownership(&mut c);
    wait_arguments(&mut c);
    c.check("all resource counts are back at their start")
        .equals(counts(), baseline);
    c.finish();
}

fn copies(c: &mut Checks, version: version::Version) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = Proxy::for_version(
        version,
        &[(boot.root, READ | COPY), (boot.root, READ | DUP)],
    );
    let [root, local] = grants.as_slice() else {
        panic!("two directories")
    };
    let hello = p.open(*root, "bin/hello", flags(READ)).expect("open hello");
    let (send, receive) = p.channel().expect("channel");
    let baseline = counts();

    c.check("a directory without TRANSFER cannot leave by send")
        .equals(p.send(send, b"", &[(*local, READ)]), Err(DENIED));
    c.check("a directory without TRANSFER cannot leave by spawn")
        .equals(p.spawn(hello, &[(*local, READ)], b""), Err(DENIED));
    c.check("the refusals leave all resource counts at their start")
        .equals(counts(), baseline);

    let copy = p.duplicate(*local, READ | DUP).expect("copy locally");
    c.check("duplicate cannot add TRANSFER to its source")
        .equals(p.send(send, b"", &[(copy, READ)]), Err(DENIED));
    p.close(copy).expect("close");
    let file = p
        .open(*local, "bin/hello", flags(READ | DUP))
        .expect("open locally");
    c.check("open cannot add TRANSFER to its directory")
        .equals(p.send(send, b"", &[(file, READ)]), Err(DENIED));
    p.close(file).expect("close");

    let file = p
        .open(*root, "bin/hello", flags(READ | DUP))
        .expect("open underneath transferable root");
    let duplicate = p
        .duplicate(*root, READ | DUP)
        .expect("duplicate transferable directory");
    if version == version::LEGACY {
        c.check("a 1.0 open with DUPLICATE keeps the source TRANSFER")
            .equals(p.send(send, b"", &[(file, READ | DUP)]), Ok(()));
        let (_, files) = p.receive(receive, 0, 1).expect("receive copy");
        let [received] = files.as_slice() else {
            panic!("one received file")
        };
        c.check("a 1.0 send with DUPLICATE passes TRANSFER on")
            .equals(p.send(send, b"", &[(*received, READ)]), Ok(()));
        let (_, files) = p.receive(receive, 0, 1).expect("receive again");
        let [received] = files.as_slice() else {
            panic!("one received file")
        };
        c.check("a 1.0 send may still omit DUPLICATE")
            .equals(p.send(send, b"", &[(*received, READ)]), Err(DENIED));

        let child = p
            .spawn(hello, &[(duplicate, READ | DUP)], b"")
            .expect("spawn from local duplicate");
        c.check("1.0 duplicate and spawn each preserve TRANSFER with DUPLICATE")
            .equals(
                p.child_grants(child),
                Ok((alloc::vec![(ObjectKind::Directory, READ | COPY)], 1)),
            );
        p.close(child).expect("close child");
        c.check("1.0 open cannot name TRANSFER").equals(
            p.open(*root, "bin/hello", flags(READ | TRANSFER)),
            Err(INVALID),
        );
        c.check("1.0 duplicate cannot name TRANSFER")
            .equals(p.duplicate(*root, READ | TRANSFER), Err(INVALID));
        c.check("1.0 send cannot name TRANSFER")
            .equals(p.send(send, b"", &[(*root, TRANSFER)]), Err(INVALID));
        c.check("1.0 spawn cannot name TRANSFER")
            .equals(p.spawn(hello, &[(*root, TRANSFER)], b""), Err(INVALID));
        c.check("1.0 does not reach channel_wait")
            .equals(wait(&mut p, &[entry(send, Ready::Send)], 0), Err(INVALID));
    } else {
        c.check("a current open grants only named rights")
            .equals(p.send(send, b"", &[(file, READ)]), Err(DENIED));
        c.check("a current duplicate grants only named rights")
            .equals(p.spawn(hello, &[(duplicate, READ)], b""), Err(DENIED));
        c.check("opening with TRANSFER requires it on the directory")
            .equals(
                p.open(*local, "bin/hello", flags(READ | TRANSFER)),
                Err(DENIED),
            );
        let file = p
            .open(*root, "bin/hello", flags(READ | COPY))
            .expect("open with TRANSFER");
        c.check("a current open can grant TRANSFER")
            .equals(p.send(send, b"", &[(file, READ | DUP)]), Ok(()));
        let (_, files) = p.receive(receive, 0, 1).expect("receive attenuated file");
        let [received] = files.as_slice() else {
            panic!("one received file")
        };
        c.check("a current send strips an omitted TRANSFER")
            .equals(p.send(send, b"", &[(*received, READ)]), Err(DENIED));

        let memory = create(&mut p, PAGE, ALL);
        let child = p
            .spawn(hello, &[(memory, READ | DUP)], b"")
            .expect("spawn with memory");
        c.check("a current spawn gives the memory object only the named rights")
            .equals(
                p.child_grants(child),
                Ok((alloc::vec![(ObjectKind::MemoryRegion, READ | DUP)], 1)),
            );
        p.close(child).expect("close child");
        let local = create(&mut p, PAGE, READ | DUP);
        c.check("a non-transferable memory object cannot leave by send")
            .equals(p.send(send, b"", &[(local, READ)]), Err(DENIED));
        c.check("a non-transferable memory object cannot leave by spawn")
            .equals(p.spawn(hello, &[(local, READ)], b""), Err(DENIED));
    }
}

fn refused_kinds(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = client(&[(boot.root, READ)]);
    let [root] = grants.as_slice() else {
        panic!("one root directory")
    };
    let hello = p.open(*root, "bin/hello", flags(READ)).expect("open hello");
    let (send, _) = p.channel().expect("channel");

    let owner = UserContext::new().expect("object owner");
    let thread = process::thread_handle(owner.handle()).expect("thread");
    let space = process::address_space_object(owner.handle()).expect("address space");
    let space = objects::with_objects(|arena, kernel| {
        arena.retain(space).expect("retain address space");
        kernel
            .insert(Access::new(ObjectKind::AddressSpace, READ), space)
            .expect("kernel space handle")
    });

    // Production handles to these objects lack the rights to reach the kind check.
    for (kind, source) in [
        (ObjectKind::Task, boot.shell),
        (ObjectKind::Process, owner.handle()),
        (ObjectKind::Thread, thread),
        (ObjectKind::AddressSpace, space),
    ] {
        let source = process::grant_in(p.process(), Access::new(kind, COPY | READ), source)
            .expect("test-only handle with transfer rights");
        c.check("send refuses a non-transferable kind even with both copy rights")
            .equals(
                (kind, p.send(send, b"", &[(source, READ)])),
                (kind, Err(AxiomError::Unsupported)),
            );
        c.check("spawn refuses a non-transferable kind even with both copy rights")
            .equals(
                (kind, p.spawn(hello, &[(source, READ)], b"")),
                (kind, Err(AxiomError::Unsupported)),
            );
        p.close(source).expect("close test grant");
    }

    objects::close_kernel_handle(space).expect("close space");
    objects::close_kernel_handle(thread).expect("close thread");
}

fn flags(rights: Rights) -> u64 {
    rights.bits().into()
}

fn mapping_permissions(c: &mut Checks) {
    let (send, receive) = ipc::kernel_pair().expect("channel pair");
    let (mut p, sends) = client(&[(send, RW)]);
    let (mut q, receives) = client(&[(receive, RW)]);
    let [send_handle] = sends.as_slice() else {
        panic!("one sender")
    };
    let [receive_handle] = receives.as_slice() else {
        panic!("one receiver")
    };
    objects::close_kernel_handle(send).expect("close kernel sender");
    objects::close_kernel_handle(receive).expect("close kernel receiver");

    let object = create(&mut p, PAGE, ALL);
    p.send(*send_handle, b"", &[(object, READ)])
        .expect("send read-only handle");
    let (_, handles) = q.receive(*receive_handle, 0, 1).expect("receive object");
    let [limited] = handles.as_slice() else {
        panic!("one object")
    };

    c.check("read-only grant cannot request write permission")
        .equals(
            map(&mut q, *limited, mapping(PAGE, Permissions::READ_WRITE)),
            Err(DENIED),
        );
    c.check("read-only grant cannot reserve later write permission")
        .equals(
            map(
                &mut q,
                *limited,
                MapRequest {
                    maximum: Permissions::READ_WRITE.bits(),
                    ..mapping(PAGE, Permissions::READ)
                },
            ),
            Err(DENIED),
        );
    let address = map(&mut q, *limited, mapping(PAGE, Permissions::READ)).expect("read-only map");
    let space = handle(q.call(syscall::ADDRESS_SPACE_SELF, [0; 5]).expect("space"));
    q.call(
        syscall::ADDRESS_SPACE_QUERY,
        [raw(space), address, PATH_A, 0, 0],
    )
    .expect("query");
    let mut record = [0; RegionInfo::SIZE];
    q.read(PATH_A, &mut record);
    c.check("the receiver's mapping maximum is read-only")
        .equals(
            RegionInfo::decode(&record).maximum,
            Permissions::READ.bits(),
        );

    q.close(*limited).expect("close the memory handle");
    q.write_after(address);
    q.post(syscall::TICKS, [0; 5]);
    let UserReturn::Fault(fault) = q.end() else {
        panic!("a store to shared read-only memory must fault")
    };
    c.check("a ring-3 write through the receiver's read-only map faults")
        .equals(
            (fault.class, fault.address),
            (FaultClass::MemoryAccess, Some(address)),
        );
}

fn queue_ownership(c: &mut Checks) {
    let (send, receive) = ipc::kernel_pair().expect("channel");
    let (mut p, writers) = client(&[(send, Rights::WRITE)]);
    let (mut q, readers) = client(&[(receive, READ | DUP)]);
    let [write] = writers.as_slice() else {
        panic!("one writer")
    };
    let [read] = readers.as_slice() else {
        panic!("one reader")
    };
    objects::close_kernel_handle(send).expect("close kernel sender");
    objects::close_kernel_handle(receive).expect("close kernel receiver");
    let baseline = counts();

    let object = create(&mut p, PAGE, ALL);
    p.send(*write, b"", &[(object, READ)]).expect("enqueue");
    p.close(object).expect("the queue is now the only owner");

    let duplicates: Vec<_> = (1..PROCESS_HANDLES)
        .map(|_| q.duplicate(*read, READ).expect("fill the handle table"))
        .collect();
    c.check("a full handle table leaves the queued memory object in place")
        .equals(q.receive(*read, 0, 1), Err(AxiomError::OutOfMemory));
    for handle in duplicates {
        q.close(handle).expect("make room");
    }

    let filled: Vec<_> = objects::with_objects(|arena, _| {
        let mut filled = Vec::new();
        while let Ok(id) = arena.insert(Object::Heap) {
            filled.push(id);
        }
        filled
    });
    let received = q.receive(*read, 0, 1);
    for batch in filled.chunks(PROCESS_HANDLES) {
        objects::release(batch);
    }
    let (_, handles) = received.expect("receive works with a full arena");
    let [memory] = handles.as_slice() else {
        panic!("one memory object")
    };
    c.check("the queue keeps the memory alive and receive needs no arena slot")
        .equals(
            map(&mut q, *memory, mapping(PAGE, Permissions::READ)).is_ok(),
            true,
        );
    q.close(*memory).expect("close the moved handle");

    // Make a separate pair so the mapping above cannot mask a lost reference
    // in the endpoint destruction path.
    let before_destroy = counts();
    let (other, target) = p.channel().expect("another pair");
    let object = create(&mut p, PAGE, ALL);
    p.send(other, b"", &[(object, READ)])
        .expect("enqueue to a doomed queue");
    p.close(object)
        .expect("only the doomed queue owns this object");
    p.close(target).expect("destroy the queue");
    p.close(other).expect("destroy the peer");
    c.check("destroying an unread queue releases its memory object")
        .equals(counts(), before_destroy);
    assert_ne!(
        counts(),
        baseline,
        "the mapping still owns the first object"
    );
}

fn wait_arguments(c: &mut Checks) {
    let (mut p, _) = client(&[]);
    let (send, receive) = p.channel().expect("channel");
    let only_read = p.duplicate(send, READ).expect("read-only endpoint");
    let only_write = p
        .duplicate(receive, Rights::WRITE)
        .expect("write-only endpoint");
    let memory = create(&mut p, PAGE, ALL);

    let send = entry(send, Ready::Send);
    let recv = entry(receive, Ready::Receive);
    for (name, request, expected) in [
        (
            "checks every entry even with earlier readiness",
            entry(memory, Ready::Receive),
            AxiomError::WrongKind,
        ),
        ("sending needs WRITE", entry(only_read, Ready::Send), DENIED),
        (
            "receiving needs READ",
            entry(only_write, Ready::Receive),
            DENIED,
        ),
        (
            "reader loss is unsupported on old channels",
            entry(receive, Ready::PeerHasNoReader),
            AxiomError::Unsupported,
        ),
        (
            "an unknown condition is invalid",
            WaitEntry {
                condition: 4,
                ..recv
            },
            INVALID,
        ),
        (
            "a nonzero reserved field is invalid",
            WaitEntry {
                reserved: 1,
                ..recv
            },
            INVALID,
        ),
        (
            "a handle wider than 32 bits is invalid",
            WaitEntry {
                endpoint: u64::MAX,
                ..recv
            },
            AxiomError::InvalidHandle,
        ),
        (
            "a stale handle is invalid",
            entry(Handle::from_raw(0), Ready::Receive),
            AxiomError::InvalidHandle,
        ),
    ] {
        c.check(name)
            .equals(wait(&mut p, &[send, request], 0), Err(expected));
    }

    c.check("a stale handle takes precedence over an unsupported condition")
        .equals(
            wait(
                &mut p,
                &[
                    entry(receive, Ready::PeerHasNoReader),
                    entry(Handle::from_raw(0), Ready::Receive),
                ],
                0,
            ),
            Err(AxiomError::InvalidHandle),
        );
    c.check("a wrong kind takes precedence over an unsupported condition")
        .equals(
            wait(
                &mut p,
                &[
                    entry(receive, Ready::PeerHasNoReader),
                    entry(memory, Ready::Receive),
                ],
                0,
            ),
            Err(AxiomError::WrongKind),
        );
    c.check("the peer-reader condition requires WRITE even on an old channel")
        .equals(
            wait(&mut p, &[entry(only_read, Ready::PeerHasNoReader)], 0),
            Err(DENIED),
        );
    c.check("an invalid record takes precedence over a stale handle")
        .equals(
            wait(
                &mut p,
                &[
                    entry(Handle::from_raw(0), Ready::Receive),
                    WaitEntry {
                        condition: 4,
                        ..recv
                    },
                ],
                0,
            ),
            Err(INVALID),
        );
    p.send(handle(send.endpoint), b"", &[])
        .expect("queue one message");
    c.check("wait returns the first of two ready entries")
        .equals(wait(&mut p, &[send, recv], 0), Ok(0));
    c.check("wait accepts exactly eight entries")
        .equals(wait(&mut p, &[recv; MAX_WAIT], 0), Ok(0));
    for (name, count) in [
        ("count of zero", 0),
        ("count above eight", MAX_WAIT as u64 + 1),
    ] {
        c.check(name).equals(
            p.call(syscall::CHANNEL_WAIT, [PATH_A, count, 0, 0, 0]),
            Err(INVALID),
        );
    }
    c.check("wait rejects a buffer outside the user window")
        .equals(p.call(syscall::CHANNEL_WAIT, [0, 1, 0, 0, 0]), Err(INVALID));
}
