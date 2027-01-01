//! Error precedence and refusal without effects for message channels.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(clippy::indexing_slicing, reason = "fixed offsets in ABI fixtures")]

use abi::channel::{FOREVER, HandleTransfer, MessageInfo, QUEUE_MESSAGES, TransferOperation};
use abi::conditions::Conditions;
use abi::memory::{MapRequest, Permissions};
use abi::process::{Name, ProcessCreated, ProcessRequest};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use alloc::vec::Vec;
use handle_table::Access;

use super::checks::Checks;
use super::msg::{
    ALL, COPY, INFO, READ, WRITE, copying, current, handle, holds, moving, pair, poll, query,
    receive, resources, send,
};
use super::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::arch::paging::PageChange;
use crate::objects::{self, Object};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};

const INVALID: AxiomError = AxiomError::InvalidArgument;
const STALE: AxiomError = AxiomError::InvalidHandle;
const DENIED: AxiomError = AxiomError::AccessDenied;
const UNSUPPORTED: AxiomError = AxiomError::Unsupported;
const BUSY: AxiomError = AxiomError::Busy;
const CLOSED: AxiomError = AxiomError::PeerClosed;
const BLOCKED: AxiomError = AxiomError::TransferBlocked;
const OOM: AxiomError = AxiomError::OutOfMemory;
const BAD: u64 = u64::MAX;

pub(super) fn run() {
    let mut c = Checks::new("msg-negative");
    let baseline = resources();
    arguments(&mut c);
    c.check("arguments return frames, objects and heap")
        .equals(resources(), baseline.clone());
    waits(&mut c);
    c.check("refused waits return frames, objects and heap")
        .equals(resources(), baseline.clone());
    absent_pages(&mut c);
    aliased_outputs(&mut c);
    c.check("page refusals return frames, objects and heap")
        .equals(resources(), baseline.clone());
    authority(&mut c);
    failed_spawn_writer(&mut c);
    c.check("authority checks return frames, objects and heap")
        .equals(resources(), baseline.clone());
    transfers_and_cycles(&mut c);
    c.check("cycle checks return frames, objects and heap")
        .equals(resources(), baseline.clone());
    exhaustion(&mut c);
    c.check("exhaustion returns frames, objects and heap")
        .equals(resources(), baseline);
    c.finish();
}

fn arguments(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.console, READ | COPY)]);
    let (left, right) = pair(&mut p, 4, 2);
    let (legacy, _) = p.channel().expect("old pair");
    let write_only = p.duplicate(left, WRITE).expect("new writer");
    let old_info = query(&mut p, legacy).expect("legacy channel info");
    c.check("old channel reports original limits and no reader-loss flag")
        .equals(
            (old_info.max_bytes, old_info.max_handles, old_info.flags),
            (256, 4, 0),
        );

    let take = [raw(right), DATA, 0, PATH_B, 0, INFO];
    for (name, max_bytes, max_handles, out) in [
        ("zero byte limit", 0, 0, INFO),
        ("byte limit above 8192", 8193, 0, INFO),
        ("handle limit above eight", 8192, 9, INFO),
        ("bad pair output", 8192, 8, BAD),
    ] {
        c.check(name).equals(
            p.call(syscall::CHANNEL_CREATE, [max_bytes, max_handles, out, 0, 0]),
            Err(INVALID),
        );
    }
    c.check("stale handle beats an invalid info pointer")
        .equals(p.call(syscall::HANDLE_INFO, [0, BAD, 0, 0, 0]), Err(STALE));
    c.check("handle_info rejects a bad pointer on a live handle")
        .equals(
            p.call(syscall::HANDLE_INFO, [raw(left), BAD, 0, 0, 0]),
            Err(INVALID),
        );
    c.check("handle_info needs no rights").equals(
        query(&mut p, write_only).expect("writer info").rights,
        u32::from(WRITE.bits()),
    );

    p.space().change(PATH_A, PageChange::Leave);
    c.check("stale sending endpoint wins over absent records")
        .equals(
            p.call(syscall::CHANNEL_SEND, [0, BAD, 1, PATH_A, 1]),
            Err(STALE),
        );
    c.check("oversized count wins over absent records").equals(
        p.call(syscall::CHANNEL_SEND, [raw(left), BAD, 1, PATH_A, BAD]),
        Err(INVALID),
    );
    p.space().change(PATH_A, PageChange::Arrive);
    c.check("wrong kind beats send length").equals(
        p.call(syscall::CHANNEL_SEND, [raw(grants[0]), BAD, BAD, BAD, BAD]),
        Err(AxiomError::WrongKind),
    );
    let read_only = grants[0];
    c.check("wrong kind beats absent write right").equals(
        p.call(syscall::CHANNEL_SEND, [raw(read_only), 0, 0, 0, 0]),
        Err(AxiomError::WrongKind),
    );
    c.check("unsupported legacy endpoint beats invalid limits")
        .equals(
            p.call(syscall::CHANNEL_SEND, [raw(legacy), BAD, BAD, BAD, BAD]),
            Err(UNSUPPORTED),
        );
    c.check("old send rejects the new endpoint").equals(
        p.call(syscall::SEND, [raw(left), BAD, BAD, BAD, BAD]),
        Err(UNSUPPORTED),
    );
    c.check("old receive rejects the new endpoint").equals(
        p.call(syscall::RECEIVE, [raw(right), BAD, BAD, BAD, BAD]),
        Err(UNSUPPORTED),
    );
    c.check("new send rejects bytes above the channel's limit")
        .equals(send(&mut p, left, b"12345", &[]), Err(INVALID));
    c.check("new send checks payload mapping").equals(
        p.call(syscall::CHANNEL_SEND, [raw(left), BAD, 1, PATH_A, 0]),
        Err(INVALID),
    );
    c.check("new send checks record mapping").equals(
        p.call(syscall::CHANNEL_SEND, [raw(left), DATA, 0, BAD, 1]),
        Err(INVALID),
    );
    c.check("receive checks its endpoint before its buffers")
        .equals(p.call_six(syscall::CHANNEL_RECEIVE, [BAD; 6]), Err(STALE));
    c.check("receive checks kind before capacity").equals(
        p.call_six(
            syscall::CHANNEL_RECEIVE,
            [raw(grants[0]), BAD, BAD, BAD, BAD, BAD],
        ),
        Err(AxiomError::WrongKind),
    );
    c.check("receive needs READ")
        .equals(receive(&mut p, write_only, 0, 0), Err(DENIED));
    c.check("new receive rejects the old endpoint")
        .equals(receive(&mut p, legacy, 0, 0), Err(UNSUPPORTED));

    let second_grant = p.duplicate(grants[0], READ | COPY).expect("second grant");
    let third = p.duplicate(grants[0], READ | COPY).expect("third grant");
    c.check("send enforces the destination's own handle limit")
        .equals(
            send(
                &mut p,
                left,
                b"",
                &[
                    copying(grants[0], READ),
                    copying(second_grant, Rights::NONE),
                    copying(third, Rights::NONE),
                ],
            ),
            Err(INVALID),
        );
    let wide = HandleTransfer {
        handle: raw(grants[0]) | (1 << 32),
        ..moving(grants[0], READ)
    };
    c.check("send refuses high bits in a transfer handle")
        .equals(send(&mut p, left, b"", &[wide]), Err(STALE));

    let overlap_cases = [
        (
            "receive refuses bytes overlapping handle records",
            [raw(right), DATA, 4, DATA, 1, INFO],
        ),
        (
            "receive refuses handle records overlapping the header",
            [raw(right), DATA, 4, INFO, 1, INFO],
        ),
        (
            "receive refuses high bits in byte capacity",
            [raw(right), DATA, (1 << 32) | 4, PATH_B, 1, INFO],
        ),
        (
            "receive refuses high bits in handle capacity",
            [raw(right), DATA, 4, PATH_B, (1 << 32) | 1, INFO],
        ),
    ];
    for (name, args) in overlap_cases {
        c.check(name)
            .equals(p.call_six(syscall::CHANNEL_RECEIVE, args), Err(INVALID));
    }

    let mut bad_info = take;
    bad_info[5] = BAD;
    c.check("receive checks output before empty queue")
        .equals(p.call_six(syscall::CHANNEL_RECEIVE, bad_info), Err(INVALID));
    c.check("receive rejects overlapping virtual outputs")
        .equals(
            p.call_six(
                syscall::CHANNEL_RECEIVE,
                [raw(right), INFO, 4, BAD, 0, INFO],
            ),
            Err(INVALID),
        );
    let sentinel = [0x6e; MessageInfo::SIZE];
    p.write(INFO, &sentinel);
    c.check("an empty queue with a writer returns Busy")
        .equals(p.call_six(syscall::CHANNEL_RECEIVE, take), Err(BUSY));
    let mut after = [0; MessageInfo::SIZE];
    p.read(INFO, &mut after);
    c.check("failed receive leaves its output untouched")
        .equals(after, sentinel);

    let (transit, inbox) = pair(&mut p, 1, 1);
    send(&mut p, transit, b"", &[moving(left, READ)]).expect("create a read-only endpoint");
    let (_, received, _) = receive(&mut p, inbox, 0, 1).expect("take read-only endpoint");
    let just_reader = handle(received[0].handle);
    c.check("send without WRITE beats a bad payload pointer")
        .equals(
            p.call(syscall::CHANNEL_SEND, [raw(just_reader), BAD, 1, 0, 0]),
            Err(DENIED),
        );
    let (mut legacy, _) = Proxy::for_version(version::LEGACY, &[]);
    c.check("1.0 cannot call channel_create").equals(
        legacy.call(syscall::CHANNEL_CREATE, [1, 0, INFO, 0, 0]),
        Err(INVALID),
    );
}

/// Every failure of `object_wait`, each also where a later one applies too. A
/// refused call does not wait, whatever its deadline is.
fn waits(c: &mut Checks) {
    const READABLE: Conditions = Conditions::READABLE;
    const WRITABLE: Conditions = Conditions::WRITABLE;
    const GONE: Conditions = Conditions::CLOSED;
    const SETTLED: Conditions = Conditions::SETTLED;
    /// The timer of a wait set.
    const TIMER: u64 = 16;
    const KIND: AxiomError = AxiomError::WrongKind;

    let boot = objects::boot_handles().expect("boot handles");
    let net = objects::with_objects(|arena, handles| {
        let id = arena
            .insert(Object::NetDevice(wait_set::Watchers::EMPTY))
            .expect("an object");
        handles
            .insert(Access::new(ObjectKind::NetDevice, READ | COPY), id)
            .expect("a handle")
    });
    let (mut p, grants) =
        current(&[boot.console, net, boot.root].map(|handle| (handle, READ | COPY)));
    process::close(net).expect("close the kernel's handle");
    let (console, net, directory) = (grants[0], grants[1], grants[2]);
    let file = p
        .open(directory, "bin/hello", READ.bits().into())
        .expect("a file");
    let space = p
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .map(handle)
        .expect("an address space");
    let (left, right) = pair(&mut p, 4, 2);
    let (legacy, _) = p.channel().expect("old pair");
    let (other, _) = current(&[]);
    let access = Access::new(ObjectKind::Process, READ | COPY);
    let other = process::grant_in(p.process(), access, other.process()).expect("a process");
    let thread = p
        .call(syscall::THREAD_CREATE, [0; 5])
        .map(handle)
        .expect("a thread that never starts");
    let writer = p.duplicate(right, WRITE | COPY).expect("a writer");
    let blind_thread = p.duplicate(thread, Rights::DUPLICATE).expect("no READ");
    let blind_process = p.duplicate(other, COPY).expect("no READ");
    let blind_console = p.duplicate(console, COPY).expect("no READ");
    let stale = p.duplicate(console, READ).expect("duplicate");
    p.close(stale).expect("close");
    send(&mut p, left, b"x", &[]).expect("a message that nobody takes");

    let ask = |p: &mut Proxy, [object, conditions, deadline]: [u64; 3]| {
        p.call(syscall::OBJECT_WAIT, [object, conditions, deadline, 0, 0])
    };
    let bits = |conditions: Conditions| u64::from(conditions.bits());
    for (name, (object, conditions), expected) in [
        ("a stale handle", (raw(stale), bits(READABLE)), STALE),
        (
            "a handle wider than 32 bits",
            (raw(right) | (1 << 32), bits(READABLE)),
            STALE,
        ),
        (
            "a stale handle comes before no condition",
            (raw(stale), 0),
            STALE,
        ),
        ("no condition", (raw(right), 0), INVALID),
        ("a timer", (raw(right), TIMER), INVALID),
        ("an unknown bit", (raw(right), 32), INVALID),
        (
            "a timer beside a condition that holds",
            (raw(right), bits(READABLE) | TIMER),
            INVALID,
        ),
        (
            "conditions wider than 32 bits",
            (raw(right), bits(READABLE) | (1 << 32)),
            INVALID,
        ),
        (
            "a bad condition comes before the kind",
            (raw(console), 0),
            INVALID,
        ),
        ("a console", (raw(console), bits(READABLE)), KIND),
        ("a network device", (raw(net), bits(READABLE)), KIND),
        ("a file", (raw(file), bits(READABLE)), KIND),
        ("a directory", (raw(directory), bits(READABLE)), KIND),
        ("an address space", (raw(space), bits(SETTLED)), KIND),
        (
            "the kind comes before the right",
            (raw(blind_console), bits(SETTLED)),
            KIND,
        ),
        (
            "a channel does not settle",
            (raw(right), bits(SETTLED)),
            UNSUPPORTED,
        ),
        (
            "also beside a condition that holds",
            (raw(right), bits(READABLE | SETTLED)),
            UNSUPPORTED,
        ),
        (
            "an old channel cannot lose its reader",
            (raw(legacy), bits(GONE)),
            UNSUPPORTED,
        ),
        (
            "a process is not readable",
            (raw(other), bits(READABLE)),
            UNSUPPORTED,
        ),
        (
            "a process is not writable",
            (raw(other), bits(WRITABLE)),
            UNSUPPORTED,
        ),
        (
            "a process does not close",
            (raw(other), bits(GONE)),
            UNSUPPORTED,
        ),
        (
            "a thread is not readable",
            (raw(thread), bits(READABLE)),
            UNSUPPORTED,
        ),
        (
            "a thread is not writable",
            (raw(thread), bits(WRITABLE)),
            UNSUPPORTED,
        ),
        (
            "a thread does not close",
            (raw(thread), bits(GONE)),
            UNSUPPORTED,
        ),
        (
            "a condition of another kind comes before the right",
            (raw(blind_thread), bits(SETTLED | GONE)),
            UNSUPPORTED,
        ),
        ("readable needs READ", (raw(writer), bits(READABLE)), DENIED),
        (
            "also beside a condition that needs only WRITE",
            (raw(writer), bits(READABLE | WRITABLE)),
            DENIED,
        ),
        (
            "a process settles for READ",
            (raw(blind_process), bits(SETTLED)),
            DENIED,
        ),
        (
            "so does a thread",
            (raw(blind_thread), bits(SETTLED)),
            DENIED,
        ),
    ] {
        c.check(name)
            .equals(ask(&mut p, [object, conditions, 0]), Err(expected));
        assert_eq!(ask(&mut p, [object, conditions, FOREVER]), Err(expected));
    }
    for done in [file, directory, space] {
        p.close(done).expect("make room in the table");
    }
    c.check("a condition that holds comes before a passed deadline")
        .equals(poll(&mut p, right, READABLE | GONE), holds(READABLE));
    c.check("a deadline that has passed is the last failure")
        .equals(poll(&mut p, right, GONE), Err(AxiomError::TimedOut));

    let (transit, inbox) = pair(&mut p, 1, 1);
    send(&mut p, transit, b"", &[moving(right, READ)]).expect("move without WRITE");
    let (_, received, _) = receive(&mut p, inbox, 0, 1).expect("take it");
    let reader = received[0].handle;
    for (name, conditions) in [
        ("writable needs WRITE", WRITABLE),
        ("closed needs WRITE", GONE),
        ("also beside a condition that holds", READABLE | GONE),
    ] {
        c.check(name)
            .equals(ask(&mut p, [reader, bits(conditions), 0]), Err(DENIED));
        assert_eq!(
            ask(&mut p, [reader, bits(conditions), FOREVER]),
            Err(DENIED)
        );
    }
    c.check("the right that a condition needs is enough")
        .equals(
            [
                poll(&mut p, writer, WRITABLE | GONE),
                poll(&mut p, handle(reader), READABLE),
            ],
            [holds(WRITABLE), holds(READABLE)],
        );

    // What `channel_wait` had: one record for an end that has room.
    let mut record = [0; 16];
    record[..8].copy_from_slice(&raw(left).to_le_bytes());
    record[8] = 2;
    p.write(PATH_A, &record);
    c.check("the number of channel_wait is unknown")
        .equals(p.call(73, [PATH_A, 1, 0, 0, 0]), Err(INVALID));
}

fn refuse_page(proxy: &Proxy) {
    let deadline = clock::ticks() + 500;
    while scheduler::state(proxy.slot()) != ThreadState::Blocked(Block::Page) {
        assert!(
            clock::ticks() < deadline,
            "proxy did not park on its absent page"
        );
        scheduler::kernel_yield();
    }
    proxy.space().refuse();
}

fn absent_pages(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.console, READ | COPY)]);
    let (left, right) = pair(&mut p, 4, 2);
    let space = p.space();
    p.write(PATH_A, &moving(grants[0], READ).encode());
    space.change(DATA, PageChange::Leave);
    p.post(syscall::CHANNEL_SEND, [raw(left), DATA, 1, PATH_A, 1]);
    refuse_page(&p);
    c.check("refused send payload page reports PageUnavailable")
        .equals(p.finish(), Err(AxiomError::PageUnavailable));
    space.change(DATA, PageChange::Arrive);
    c.check("refused send payload page keeps the source")
        .equals(query(&mut p, grants[0]).is_ok(), true);
    c.check("refused send payload page leaves the queue empty")
        .equals(receive(&mut p, right, 4, 2), Err(BUSY));

    send(&mut p, left, b"data", &[moving(grants[0], READ)]).expect("queue message");
    let marker = [0x7a; MessageInfo::SIZE];
    p.write(INFO, &marker);
    p.write(PATH_B, &marker);
    p.write(DATA, &marker);
    space.change(DATA, PageChange::Leave);
    p.post_six(
        syscall::CHANNEL_RECEIVE,
        [raw(right), DATA, 4, PATH_B, 2, INFO],
    );
    refuse_page(&p);
    c.check("refused receive output page reports PageUnavailable")
        .equals(p.finish(), Err(AxiomError::PageUnavailable));
    space.change(DATA, PageChange::Arrive);
    let mut outputs = [[0; MessageInfo::SIZE]; 3];
    for (out, address) in outputs.iter_mut().zip([INFO, PATH_B, DATA]) {
        p.read(address, out);
    }
    c.check("refused receive page writes no output")
        .equals(outputs, [marker; 3]);
    c.check("refused receive page keeps the queued message and handle")
        .equals(
            receive(&mut p, right, 4, 2).map(|(bytes, handles, _)| (bytes, handles.len())),
            Ok((b"data".to_vec(), 1)),
        );

    send(&mut p, left, b"next", &[]).expect("queue next message");
    p.write(DATA, &marker);
    p.write(INFO, &marker);
    space.change(DATA, PageChange::Leave);
    let process = process::object_id(p.process()).expect("proxy process id");
    super::hooks::arm(1, move || {
        objects::with_objects(|arena, _| {
            let process = arena
                .get(process)
                .expect("proxy object")
                .as_process()
                .expect("a process");
            let (_, _, id) = process
                .lock_handles()
                .handles
                .resolve(right)
                .expect("receiver");
            let end = crate::ipc::endpoint_mut(arena, id).expect("receiver endpoint");
            let removed = end.pop_message().expect("queued message");
            assert!(removed.handles().is_empty());
            end.wake(crate::ipc::Interest::Room);
        });
        space.change(DATA, PageChange::Arrive);
    });
    c.check("receive rechecks the queue after another receiver takes its message")
        .equals(
            p.call_six(
                syscall::CHANNEL_RECEIVE,
                [raw(right), DATA, 4, PATH_B, 0, INFO],
            ),
            Err(BUSY),
        );
    let mut outputs = [[0; MessageInfo::SIZE]; 2];
    p.read(DATA, &mut outputs[0]);
    p.read(INFO, &mut outputs[1]);
    c.check("receive with a vanished message writes nothing")
        .equals(outputs, [marker; 2]);
}

fn aliased_outputs(c: &mut Checks) {
    let console = objects::boot_handles().expect("boot handles").console;
    let (mut p, grants) = current(&[(console, READ | COPY)]);
    let (left, right) = pair(&mut p, 4, 1);
    let object = handle(
        p.call(
            syscall::MEMORY_CREATE,
            [4096, (READ | WRITE).bits().into(), 0, 0, 0],
        )
        .expect("shared output page"),
    );
    let space = p
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .expect("address space");
    let map = MapRequest {
        object: raw(object),
        length: 4096,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    p.write(PATH_A, &map.encode());
    let first = p
        .call(syscall::ADDRESS_SPACE_MAP, [space, PATH_A, 0, 0, 0])
        .expect("first alias");
    let second = p
        .call(syscall::ADDRESS_SPACE_MAP, [space, PATH_A, 0, 0, 0])
        .expect("second alias");
    assert_ne!(first, second);
    send(&mut p, left, b"data", &[copying(grants[0], READ)]).expect("queue message");
    c.check("distinct virtual outputs may alias one physical page")
        .equals(
            p.call_six(
                syscall::CHANNEL_RECEIVE,
                [raw(right), first, 4, PATH_B, 1, second],
            ),
            Ok(0),
        );
    let mut header = [0; 8];
    p.read(first, &mut header);
    c.check("the header is written after the aliased byte output")
        .equals(header, [4, 0, 0, 0, 1, 0, 0, 0]);
    let mut received = [0; 4];
    p.read(PATH_B, &mut received);
    let received = Handle::from_raw(u32::from_le_bytes(received));
    c.check("aliasing leaves ownership of the received handle intact")
        .equals(
            query(&mut p, received).expect("received handle").kind,
            ObjectKind::Console as u32,
        );
}

fn failed_spawn_writer(c: &mut Checks) {
    let root = objects::boot_handles().expect("boot handles").root;
    let (mut p, grants) = current(&[(root, READ | COPY)]);
    let program = p
        .open(grants[0], "bin/hello", READ.bits().into())
        .expect("hello");
    let (left, right) = pair(&mut p, 1, 1);
    let (transit, _inbox) = pair(&mut p, 1, 1);
    let writer = p.duplicate(left, WRITE | COPY).expect("writer to grant");
    send(&mut p, transit, b"", &[moving(left, READ)]).expect("keep reader without a writer");
    c.check("spawn rolls back a writer grant when a later grant fails")
        .equals(
            p.spawn(program, &[(writer, WRITE), (stale_handle(), READ)], b""),
            Err(STALE),
        );
    p.close(writer).expect("close original writer");
    c.check("a failed spawn leaves no counted writer behind")
        .equals(receive(&mut p, right, 1, 0), Err(CLOSED));
}

fn authority(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.root, READ | COPY), (boot.console, READ | COPY)]);
    let (left, right) = pair(&mut p, 4, 2);
    let (carry, receive_end) = pair(&mut p, 4, 2);
    let (old, _) = p.channel().expect("legacy channel");
    let reader = grants[1];
    let file = p
        .open(grants[0], "bin/hello", u64::from(READ.bits()))
        .expect("hello");
    let stale = Handle::from_raw(0);
    p.write(
        PATH_A,
        &ProcessRequest {
            job: 0,
            fault_port: 0,
            version: version::CURRENT,
            flags: 0,
            name: Name::EMPTY,
        }
        .encode(),
    );
    p.call(syscall::PROCESS_CREATE, [PATH_A, PATH_B, 0, 0, 0])
        .expect("create a child");
    let mut output = [0; ProcessCreated::SIZE];
    p.read(PATH_B, &mut output);
    let child = ProcessCreated::decode(&output).expect("process handles");
    c.check("duplicate cannot add a second reader")
        .equals(p.duplicate(carry, READ), Err(DENIED));
    c.check("copy cannot add a second reader").equals(
        send(&mut p, left, b"", &[copying(carry, READ)]),
        Err(DENIED),
    );
    c.check("spawn cannot add a second reader")
        .equals(p.spawn(file, &[(carry, READ)], b""), Err(DENIED));
    c.check("old send cannot add a second reader")
        .equals(p.send(old, b"", &[(carry, READ)]), Err(DENIED));
    c.check("a grant may copy a writer")
        .equals(p.spawn(file, &[(carry, WRITE)], b"").is_ok(), true);

    let bad_operation = HandleTransfer {
        operation: 4,
        ..moving(stale, READ)
    };
    let bad_rights = HandleTransfer {
        rights: 0x1_0000,
        ..moving(stale, READ)
    };
    for (name, transfers, error) in [
        (
            "unknown operation beats stale transfer",
            alloc::vec![bad_operation],
            INVALID,
        ),
        (
            "unknown right beats stale transfer",
            alloc::vec![bad_rights],
            INVALID,
        ),
        (
            "same value twice beats stale transfer",
            alloc::vec![moving(stale, READ); 2],
            INVALID,
        ),
        (
            "stale transfer beats endpoint identity",
            alloc::vec![moving(left, READ), moving(stale, READ)],
            STALE,
        ),
        (
            "sending endpoint cannot travel",
            alloc::vec![moving(left, READ)],
            INVALID,
        ),
        (
            "destination cannot travel",
            alloc::vec![moving(right, READ)],
            INVALID,
        ),
        (
            "rights cannot widen",
            alloc::vec![moving(reader, WRITE)],
            DENIED,
        ),
        (
            "access beats unsupported across records",
            alloc::vec![moving(old, READ), moving(reader, WRITE)],
            DENIED,
        ),
        (
            "legacy endpoint cannot travel in new messages",
            alloc::vec![moving(old, READ)],
            UNSUPPORTED,
        ),
        (
            "a created process cannot travel",
            alloc::vec![moving(child.process, READ)],
            UNSUPPORTED,
        ),
        (
            "console cannot be lent",
            alloc::vec![HandleTransfer::new(
                reader,
                TransferOperation::CopyLent,
                READ
            )],
            UNSUPPORTED,
        ),
    ] {
        c.check(name)
            .equals(send(&mut p, left, b"", &transfers), Err(error));
    }
    p.close(child.process).expect("close created process");
    p.close(child.address_space)
        .expect("close its address space");
    let alias = p.duplicate(right, WRITE | COPY).expect("destination alias");
    c.check("a destination alias is also refused").equals(
        send(&mut p, left, b"", &[moving(alias, WRITE)]),
        Err(INVALID),
    );
    let local = p
        .duplicate(reader, READ | Rights::DUPLICATE)
        .expect("non-transferable alias");
    c.check("move needs TRANSFER")
        .equals(send(&mut p, left, b"", &[moving(local, READ)]), Err(DENIED));
    let move_only = p
        .duplicate(reader, READ | Rights::TRANSFER)
        .expect("non-duplicate alias");
    c.check("copy needs DUPLICATE").equals(
        send(&mut p, left, b"", &[copying(move_only, READ)]),
        Err(DENIED),
    );
    let memory = handle(
        p.call(
            syscall::MEMORY_CREATE,
            [4096, (READ | Rights::EXECUTE | COPY).bits().into(), 0, 0, 0],
        )
        .expect("memory"),
    );
    c.check("lent memory cannot grant EXECUTE").equals(
        send(
            &mut p,
            carry,
            b"",
            &[HandleTransfer::new(
                memory,
                TransferOperation::MoveLent,
                Rights::EXECUTE,
            )],
        ),
        Err(UNSUPPORTED),
    );
    send(
        &mut p,
        carry,
        b"",
        &[HandleTransfer::new(
            memory,
            TransferOperation::CopyLent,
            READ,
        )],
    )
    .expect("copy lent memory");
    send(
        &mut p,
        carry,
        b"",
        &[HandleTransfer::new(
            memory,
            TransferOperation::MoveLent,
            READ,
        )],
    )
    .expect("move lent memory");
    c.check("move lent memory removes the sender handle")
        .equals(query(&mut p, memory), Err(STALE));
    for _ in 0..2 {
        let (_, handles, _) = receive(&mut p, receive_end, 0, 1).expect("receive lent memory");
        c.check("lent memory arrives with its named rights").equals(
            (handles[0].kind, handles[0].rights),
            (ObjectKind::MemoryRegion as u32, u32::from(READ.bits())),
        );
    }
}

fn transfers_and_cycles(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.console, READ | COPY)]);
    let (left, right) = pair(&mut p, 4, 2);
    for end in [left, right] {
        assert_eq!(send(&mut p, left, b"", &[moving(end, ALL)]), Err(INVALID));
    }
    let (carry, recv) = pair(&mut p, 4, 2);
    let (inner_send, inner_recv) = pair(&mut p, 4, 2);
    let writer = p
        .duplicate(recv, WRITE | COPY)
        .expect("queued endpoint alias");
    send(&mut p, carry, b"", &[moving(inner_recv, ALL)]).expect("make recv hold an endpoint");
    c.check("endpoint holding an endpoint cannot travel")
        .equals(send(&mut p, left, b"", &[moving(recv, ALL)]), Err(BLOCKED));
    for _ in 0..QUEUE_MESSAGES {
        send(&mut p, left, b"data", &[]).expect("fill queue");
    }
    c.check("full queue beats a cycle conflict")
        .equals(send(&mut p, left, b"", &[moving(recv, ALL)]), Err(BUSY));
    c.check("full queue beats nothing ahead of Busy").equals(
        send(&mut p, left, b"", &[moving(grants[0], READ)]),
        Err(BUSY),
    );
    c.check("a failed move leaves the sender's original handle")
        .equals(query(&mut p, grants[0]).is_ok(), true);

    let sentinel = [0x95; MessageInfo::SIZE];
    p.write(INFO, &sentinel);
    p.write(DATA, b"----");
    p.write(PATH_B, &sentinel);
    c.check("small byte buffer leaves the message").equals(
        receive(&mut p, right, 3, 0),
        Err(AxiomError::BufferTooSmall),
    );
    let mut info = [0; MessageInfo::SIZE];
    let mut bytes = [0; 4];
    let mut handles = [0; MessageInfo::SIZE];
    p.read(INFO, &mut info);
    p.read(DATA, &mut bytes);
    p.read(PATH_B, &mut handles);
    c.check("failed receive writes no bytes or records")
        .equals((info, bytes, handles), (sentinel, *b"----", sentinel));
    for _ in 0..QUEUE_MESSAGES {
        assert_eq!(receive(&mut p, right, 4, 0).expect("drain").0, b"data");
    }

    let (_, children, _) = receive(&mut p, recv, 0, 1).expect("remove nested endpoint");
    let inner_recv = handle(children[0].handle);
    send(&mut p, left, b"", &[moving(recv, ALL)]).expect("move now empty endpoint");
    c.check("a queued destination cannot accept endpoints")
        .equals(
            send(&mut p, carry, b"", &[moving(inner_recv, ALL)]),
            Err(BLOCKED),
        );
    c.check("a queued destination still accepts byte messages")
        .equals(send(&mut p, carry, b"data", &[]), Ok(0));
    let (_, queued, _) = receive(&mut p, right, 0, 1).expect("get endpoint out of queue");
    let recv = handle(queued[0].handle);
    c.check("once the destination leaves its queue endpoints can travel again")
        .equals(send(&mut p, carry, b"", &[moving(inner_recv, ALL)]), Ok(0));
    c.check("a bad endpoint transfer beats peer closure")
        .equals(
            {
                p.close(right).expect("close peer");
                send(&mut p, left, b"", &[moving(stale_handle(), READ)])
            },
            Err(STALE),
        );
    c.check("peer closure beats a cycle conflict")
        .equals(send(&mut p, left, b"", &[moving(recv, ALL)]), Err(CLOSED));
    c.check("a copied writer remains live while its reader is present")
        .equals(send(&mut p, writer, b"test", &[]), Ok(0));
    c.check("empty receive with no writers gives PeerClosed")
        .equals(
            {
                p.close(recv).expect("close reader with nested endpoint");
                receive(&mut p, inner_send, 0, 0)
            },
            Err(CLOSED),
        );
}

fn stale_handle() -> Handle {
    Handle::from_raw(0)
}

fn exhaustion(c: &mut Checks) {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut p, grants) = current(&[(boot.console, READ | COPY)]);
    let (left, right) = pair(&mut p, 8192, 2);
    let offered = p.duplicate(grants[0], READ | COPY).expect("second source");
    send(
        &mut p,
        left,
        b"x",
        &[copying(grants[0], READ), copying(offered, READ)],
    )
    .expect("queue two handles");
    p.close(offered).expect("close source");

    process::refuse_handle_growth(p.process(), true);
    let mut fillers = Vec::new();
    while let Ok(copy) = p.duplicate(grants[0], READ) {
        fillers.push(copy);
    }
    p.close(fillers.pop().expect("a filler")).expect("close");
    c.check("handle capacity failure follows buffer capacity")
        .equals(
            receive(&mut p, right, 4, 1),
            Err(AxiomError::BufferTooSmall),
        );
    let retry = receive(&mut p, right, 4, 2);
    let free = p.duplicate(grants[0], READ);
    c.check("receive refuses two handles and leaves one slot free")
        .equals((retry, free.is_ok()), (Err(OOM), true));
    p.close(free.expect("the free slot")).expect("close");
    c.check("channel create refuses to use one slot for two handles")
        .equals(
            p.call(syscall::CHANNEL_CREATE, [1, 0, INFO, 0, 0]),
            Err(OOM),
        );
    p.close(fillers.pop().expect("a filler")).expect("close");
    let (bytes, received, _) = receive(&mut p, right, 4, 2).expect("receive");
    c.check("failed receives leave the head message in place")
        .equals((bytes, received.len()), (b"x".to_vec(), 2));
    for copy in fillers {
        p.close(copy).expect("restore slots");
    }
    for record in received {
        p.close(handle(record.handle)).expect("close");
    }

    let objects = objects::with_objects(|arena, _| {
        let mut ids = Vec::new();
        arena.refuse_growth(true);
        while let Ok(id) = arena.insert(Object::Heap) {
            ids.push(id);
        }
        ids
    });
    c.check("channel create refuses a full object arena")
        .equals(
            p.call(syscall::CHANNEL_CREATE, [1, 0, INFO, 0, 0]),
            Err(OOM),
        );
    for id in objects {
        objects::release(&[id]);
    }

    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
    });
    let _fixed = crate::memory::FixedHeap::new();
    let mut allocations = Vec::with_capacity(512);
    p.write(DATA, &[0x53; 32]);
    let attach = moving(grants[0], READ);
    p.write(PATH_A, &attach.encode());
    for _ in 0..512 {
        let mut allocation = Vec::<u8>::new();
        if allocation.try_reserve_exact(8192).is_err() {
            break;
        }
        allocations.push(allocation);
    }
    let result = p.call(syscall::CHANNEL_SEND, [raw(left), DATA, 8192, PATH_A, 1]);
    drop(allocations);
    c.check("send fails when its payload cannot be allocated")
        .equals(result, Err(OOM));
    c.check("allocation failure refunds the payload charge")
        .equals(crate::ipc::payload_bytes(), 0);
    c.check("allocation failure retains the source handle")
        .equals(query(&mut p, grants[0]).is_ok(), true);
    c.check("allocation failure leaves the queue empty")
        .equals(receive(&mut p, right, 8192, 1), Err(BUSY));
}
