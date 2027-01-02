//! Exercises the message ABI through the ring-3 syscall proxy.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(clippy::indexing_slicing, reason = "fixed offsets in ABI fixtures")]

use abi::channel::{
    ChannelPair, HandleInfo, HandleTransfer, MessageInfo, ReceivedHandle, TransferOperation,
};
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, Rights, syscall, version};
use alloc::vec::Vec;

use super::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use super::{Counts, counts};

pub(super) const READ: Rights = Rights::READ;
pub(super) const WRITE: Rights = Rights::WRITE;
pub(super) const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
pub(super) const ALL: Rights = READ.union(WRITE).union(COPY);
pub(super) const INFO: u64 = PATH_B + 256;

pub(super) fn current(grants: &[(Handle, Rights)]) -> (Proxy, Vec<Handle>) {
    Proxy::for_version(version::CURRENT, grants)
}

pub(super) fn pair(proxy: &mut Proxy, bytes: u32, count: u32) -> (Handle, Handle) {
    create_pair(proxy, bytes, count).expect("create new channel")
}

pub(super) fn create_pair(
    proxy: &mut Proxy,
    bytes: u32,
    count: u32,
) -> Result<(Handle, Handle), AxiomError> {
    proxy.call(
        syscall::CHANNEL_CREATE,
        [bytes.into(), count.into(), INFO, 0, 0],
    )?;
    let mut record = [0; ChannelPair::SIZE];
    proxy.read(INFO, &mut record);
    Ok((handle(quad(&record, 0)), handle(quad(&record, 8))))
}

pub(super) fn query(proxy: &mut Proxy, handle: Handle) -> Result<HandleInfo, AxiomError> {
    proxy.call(syscall::HANDLE_INFO, [raw(handle), INFO, 0, 0, 0])?;
    let mut bytes = [0; HandleInfo::SIZE];
    proxy.read(INFO, &mut bytes);
    Ok(HandleInfo {
        kind: word(&bytes, 0),
        rights: word(&bytes, 4),
        label: quad(&bytes, 8),
        max_bytes: word(&bytes, 16),
        max_handles: word(&bytes, 20),
        flags: word(&bytes, 24),
        reserved: word(&bytes, 28),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the proxy and the syscall inputs"
)]
pub(super) fn send(
    proxy: &mut Proxy,
    endpoint: Handle,
    bytes: &[u8],
    transfers: &[HandleTransfer],
) -> Result<u64, AxiomError> {
    proxy.write(DATA, bytes);
    let records: Vec<_> = transfers
        .iter()
        .flat_map(|transfer| transfer.encode())
        .collect();
    proxy.write(PATH_A, &records);
    proxy.call(
        syscall::CHANNEL_SEND,
        [
            raw(endpoint),
            DATA,
            bytes.len() as u64,
            PATH_A,
            transfers.len() as u64,
        ],
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the proxy and the syscall inputs"
)]
pub(super) fn receive(
    proxy: &mut Proxy,
    endpoint: Handle,
    bytes: u32,
    count: u32,
) -> Result<(Vec<u8>, Vec<ReceivedHandle>, u64), AxiomError> {
    proxy.call_six(
        syscall::CHANNEL_RECEIVE,
        [
            raw(endpoint),
            DATA,
            bytes.into(),
            PATH_B,
            count.into(),
            INFO,
        ],
    )?;
    let mut info = [0; MessageInfo::SIZE];
    proxy.read(INFO, &mut info);
    assert_eq!(&info[16..], &[0; 16]);
    let mut bytes = alloc::vec![0; word(&info, 0) as usize];
    proxy.read(DATA, &mut bytes);
    let mut handles = Vec::new();
    for index in 0..u64::from(word(&info, 4)) {
        let mut record = [0; ReceivedHandle::SIZE];
        proxy.read(PATH_B + index * ReceivedHandle::SIZE as u64, &mut record);
        handles.push(ReceivedHandle {
            handle: quad(&record, 0),
            kind: word(&record, 8),
            rights: word(&record, 12),
        });
    }
    Ok((bytes, handles, quad(&info, 8)))
}

/// The arguments of `object_wait`.
pub(super) fn wait_args(object: Handle, conditions: Conditions, deadline: u64) -> [u64; 5] {
    [raw(object), conditions.bits().into(), deadline, 0, 0]
}

/// The result of `object_wait` when these conditions hold.
pub(super) fn holds(conditions: Conditions) -> Result<u64, AxiomError> {
    Ok(conditions.bits().into())
}

/// Asks which of the conditions hold. The deadline has passed, so it never waits.
pub(super) fn poll(
    proxy: &mut Proxy,
    object: Handle,
    conditions: Conditions,
) -> Result<u64, AxiomError> {
    proxy.call(syscall::OBJECT_WAIT, wait_args(object, conditions, 0))
}

pub(super) fn handle(raw: u64) -> Handle {
    Handle::from_raw(u32::try_from(raw).expect("32-bit handle"))
}

pub(super) fn moving(handle: Handle, rights: Rights) -> HandleTransfer {
    HandleTransfer::new(handle, TransferOperation::Move, rights)
}

pub(super) fn copying(handle: Handle, rights: Rights) -> HandleTransfer {
    HandleTransfer::new(handle, TransferOperation::Copy, rights)
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("ABI word"))
}

fn quad(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("ABI long word"))
}

pub(super) fn resources() -> (Counts, usize) {
    let heap = crate::memory::stats().expect("heap usage").heap_used;
    // The recount's own registry grows with the queues and is kept.
    #[cfg(feature = "job-recount")]
    let heap = heap - crate::objects::with_objects(|arena, _| arena.queue_recount.registry_bytes());
    (counts(), heap)
}

#[cfg(any(
    feature = "test-jobs-root",
    feature = "test-limits",
    feature = "test-msg",
    feature = "test-msg-call",
    feature = "test-smp-ipc",
    feature = "test-services"
))]
/// Bootstraps a new channel across two processes. A legacy message
/// copies a writer before the new channel moves its dedicated reader.
pub(super) fn connect(a: &mut Proxy, b: &mut Proxy) -> (Handle, Handle) {
    let (kernel_a, kernel_b) = crate::ipc::kernel_pair().expect("bootstrap legacy pair");
    let bridge_a =
        crate::process::delegate_into(a.process(), kernel_a, WRITE).expect("legacy sender");
    let bridge_b =
        crate::process::delegate_into(b.process(), kernel_b, READ).expect("legacy receiver");
    crate::process::close(kernel_a).expect("close legacy kernel sender");
    crate::process::close(kernel_b).expect("close legacy kernel receiver");
    let (bootstrap, recv) = pair(a, 128, 1);
    a.send(bridge_a, b"", &[(bootstrap, WRITE)])
        .expect("copy new writer by old send");
    let (_, writers) = b
        .receive(bridge_b, 0, 1)
        .expect("get writer through legacy channel");
    let writer = writers[0];

    let (left, right) = pair(b, 8192, 8);
    send(b, writer, b"", &[moving(left, ALL)]).expect("move reader through new writer");
    let (_, received, _) = receive(a, recv, 0, 1).expect("get new endpoint");
    a.close(bridge_a).expect("close bootstrap");
    a.close(bootstrap).expect("close bootstrap");
    a.close(recv).expect("close bootstrap");
    b.close(bridge_b).expect("close bootstrap");
    b.close(writer).expect("close bootstrap");
    (handle(received[0].handle), right)
}

#[cfg(feature = "test-msg")]
mod positive {
    use abi::channel::{
        FOREVER, MESSAGE_BYTES, MESSAGE_HANDLES, PEER_HAS_NO_READER, QUEUE_MESSAGES,
    };
    use abi::{ObjectKind, user};
    use handle_table::Access;

    use crate::ipc;
    use crate::objects;
    use crate::objects::jobs::{PrivateBacking, assert_recount};
    use crate::process;
    use crate::scheduler::{self, Block, ThreadState, clock};
    use crate::tests::checks::Checks;
    use crate::tests::deadlines::{FAR, TimedCall, deadline_in};

    use super::*;

    pub(super) fn run() {
        let mut c = Checks::new("msg");
        let baseline = resources();
        round_trip(&mut c);
        quota_empty_and_legacy_prepaid(&mut c);
        quota_receive_leaves_front(&mut c);
        c.check("round trip returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        label_after_exit(&mut c);
        c.check("label transfer returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        close_and_wake(&mut c);
        c.check("closing returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        conditions(&mut c);
        c.check("object waits return frames, objects and heap")
            .equals(resources(), baseline.clone());
        backpressure(&mut c);
        c.check("backpressure returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        deadlines(&mut c);
        c.check("deadlines return frames, objects and heap")
            .equals(resources(), baseline.clone());
        fault_wakes_send(&mut c);
        c.check("fault teardown returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        transferable_kinds(&mut c);
        c.check("kind checks return frames, objects and heap")
            .equals(resources(), baseline.clone());
        fault_before_next_call(&mut c);
        waking_call_keeps_its_stack(&mut c);
        killed_reader(&mut c);
        legacy_queue_writer(&mut c);
        detached_queue_indexes(&mut c);
        c.check("process and channel teardown return frames, objects and heap")
            .equals(resources(), baseline.clone());
        payload_budget(&mut c);
        c.check("the payload budget test returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        runtime_wrappers(&mut c);
        c.check("the runtime fixture returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        drop_queues(&mut c);
        c.check("draining returns frames, objects and heap")
            .equals(resources(), baseline);
        c.finish();
    }

    fn process_label(a: &mut Proxy, b: &Proxy) -> u64 {
        let reference = process::grant_in(
            a.process(),
            Access::new(ObjectKind::Process, READ),
            b.process(),
        )
        .expect("process reference");
        let info = query(a, reference).expect("process info");
        a.close(reference).expect("close process reference");
        assert_eq!(info.kind, ObjectKind::Process as u32);
        info.label
    }

    fn quota_empty_and_legacy_prepaid(c: &mut Checks) {
        let (mut p, _) = current(&[]);
        let (legacy, _) = p.channel().expect("legacy pair");
        let (left, _) = pair(&mut p, 32, 0);
        let before = assert_recount(PrivateBacking::default());
        p.send(legacy, b"prepaid", &[]).expect("legacy queue");
        send(&mut p, left, b"", &[]).expect("empty native message");
        c.check("quota_empty_and_legacy_prepaid")
            .equals(assert_recount(PrivateBacking::default()), before);
    }

    fn quota_receive_leaves_front(c: &mut Checks) {
        let (mut p, _) = current(&[]);
        let (left, right) = pair(&mut p, 32, 0);
        let before = assert_recount(PrivateBacking::default());
        send(&mut p, left, &[3; 32], &[]).expect("native message");
        let queued = assert_recount(PrivateBacking::default());
        c.check("quota_receive_leaves_front").equals(
            (
                receive(&mut p, right, 31, 0),
                assert_recount(PrivateBacking::default()),
            ),
            (Err(AxiomError::BufferTooSmall), queued),
        );
        let (bytes, _, _) = receive(&mut p, right, 32, 0).expect("original front");
        c.check("receiving the original front frees its payload")
            .equals(
                (bytes.as_slice(), assert_recount(PrivateBacking::default())),
                (&[3; 32][..], before),
            );
    }

    fn round_trip(c: &mut Checks) {
        let console = objects::boot_handles().expect("boot handles").console;
        let (mut a, grants) = current(&[(console, READ | COPY)]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let a_label = process_label(&mut b, &a);
        let b_label = process_label(&mut a, &b);
        c.check("process labels are nonzero and distinct")
            .equals(a_label != 0 && b_label != 0 && a_label != b_label, true);
        c.check("endpoint reports its limits and rights").equals(
            query(&mut a, left),
            Ok(HandleInfo {
                kind: ObjectKind::Channel as u32,
                rights: ALL.bits().into(),
                max_bytes: 8192,
                max_handles: 8,
                ..HandleInfo::default()
            }),
        );
        let source: Vec<_> = (0..MESSAGE_HANDLES)
            .map(|_| a.duplicate(grants[0], READ | COPY).expect("console copy"))
            .collect();
        let transfers: Vec<_> = source
            .iter()
            .map(|&handle| moving(handle, READ | COPY))
            .collect();
        let bytes: Vec<_> = (0..MESSAGE_BYTES).map(crate::tests::low_byte).collect();
        let before = objects::references(console).expect("console references");
        send(&mut a, left, &bytes, &transfers).expect("full message");
        c.check("moving keeps every reference")
            .equals(objects::references(console), Ok(before));
        c.check("the sender loses every moved handle").equals(
            source
                .iter()
                .all(|&handle| query(&mut a, handle) == Err(AxiomError::InvalidHandle)),
            true,
        );
        let (got, grants, label) =
            receive(&mut b, right, 12_288, 15).expect("receive at both limits");
        c.check("large payload and eight handles arrive whole")
            .equals(
                (got.as_slice(), grants.len()),
                (bytes.as_slice(), MESSAGE_HANDLES),
            );
        c.check("receiver gets exact kinds and rights").equals(
            grants.iter().all(|record| {
                record.kind == ObjectKind::Console as u32
                    && record.rights == u32::from((READ | COPY).bits())
            }),
            true,
        );
        c.check("receiver sees direct sender label")
            .equals(label, a_label);
        let transfers: Vec<_> = grants
            .iter()
            .map(|record| moving(handle(record.handle), READ))
            .collect();
        send(&mut b, right, &bytes, &transfers).expect("full reply");
        let (got, grants, label) = receive(&mut a, left, 8192, 8).expect("receive full reply");
        c.check("full message round-trips with narrowed rights")
            .equals(
                (
                    got,
                    grants.len(),
                    grants
                        .iter()
                        .all(|record| record.rights == u32::from(READ.bits())),
                ),
                (bytes, MESSAGE_HANDLES, true),
            );
        c.check("reply carries its own sender label")
            .equals(label, b_label);
    }

    fn label_after_exit(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let expected = process_label(&mut b, &a);
        let (send_end, receive_end) = pair(&mut a, 32, 0);
        send(&mut a, send_end, b"payload", &[]).expect("queue before moving");
        send(&mut a, left, b"", &[moving(receive_end, ALL)]).expect("give away reader");
        a.post(syscall::EXIT, [9, 0, 0, 0, 0]);
        c.check("the sender has ended")
            .equals(a.end(), process::UserReturn::Exited(9));
        let (_, grants, _) = receive(&mut b, right, 0, 1).expect("receive endpoint");
        let moved = handle(grants[0].handle);
        c.check("the queued label survives process exit and endpoint move")
            .equals(
                receive(&mut b, moved, 32, 0),
                Ok((b"payload".to_vec(), Vec::new(), expected)),
            );
        c.check("queued data drains before writer closure")
            .equals(receive(&mut b, moved, 32, 0), Err(AxiomError::PeerClosed));
    }

    fn park(proxy: &Proxy) {
        let deadline = clock::ticks() + 500;
        while !matches!(
            scheduler::state(proxy.slot()),
            ThreadState::Blocked(Block::Message { .. })
        ) {
            assert!(
                clock::ticks() < deadline,
                "proxy did not park in a message wait"
            );
            scheduler::kernel_yield();
        }
    }

    fn finish_woken(proxy: &mut Proxy) -> Result<u64, AxiomError> {
        let deadline = clock::ticks() + 500;
        while !proxy.is_done() {
            assert!(clock::ticks() < deadline, "message wait did not wake");
            scheduler::kernel_yield();
        }
        proxy.finish()
    }

    fn close_and_wake(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let writer = a.duplicate(left, WRITE).expect("keep writer");
        for _ in 0..QUEUE_MESSAGES {
            send(&mut b, right, b"x", &[]).expect("fill queue");
        }
        let args = wait_args(right, Conditions::CLOSED, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        a.close(left).expect("close reader");
        c.check("closed wakes at reader loss")
            .equals(finish_woken(&mut b), holds(Conditions::CLOSED));
        c.check("reader loss closes the send direction")
            .equals(send(&mut b, right, b"x", &[]), Err(AxiomError::PeerClosed));
        c.check("handle info reports loss even with a writer")
            .equals(
                query(&mut b, right).expect("live endpoint").flags,
                PEER_HAS_NO_READER,
            );
        c.check("a writer can remain after the reader is gone")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::Busy));
        b.write(PATH_A, &right.to_raw().to_le_bytes());
        let args = [PATH_A, 1, FOREVER, 0, 0];
        b.post(syscall::WAIT_ANY, args);
        park(&b);
        a.close(writer).expect("lose last writer");
        c.check("last writer loss wakes wait_any")
            .equals(finish_woken(&mut b), Ok(0));
        c.check("neither reader nor writer remains")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::PeerClosed));

        let (left, right) = connect(&mut a, &mut b);
        let args = wait_args(right, Conditions::READABLE, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        let (transit, inbox) = pair(&mut a, 1, 1);
        send(&mut a, transit, b"", &[moving(left, READ)]).expect("move away write right");
        c.check("last writer loss on move wakes object_wait")
            .equals(finish_woken(&mut b), holds(Conditions::READABLE));
        c.check("a reader without a writer still accepts sends")
            .equals(send(&mut b, right, b"x", &[]), Ok(0));
        let (_, received, _) = receive(&mut a, inbox, 0, 1).expect("receive reader");
        c.check("a queued reader counts as live").equals(
            receive(&mut a, handle(received[0].handle), 1, 0)
                .expect("get data")
                .0,
            b"x".to_vec(),
        );
    }

    const EVERY: Conditions = Conditions::READABLE
        .union(Conditions::WRITABLE)
        .union(Conditions::CLOSED);
    const LATE: Result<u64, AxiomError> = Err(AxiomError::TimedOut);

    /// Parks `p` until one of the conditions holds, and lets `change` make it so.
    fn woken_by(
        p: &mut Proxy,
        (end, conditions): (Handle, Conditions),
        change: impl FnOnce(),
    ) -> Result<u64, AxiomError> {
        p.post(syscall::OBJECT_WAIT, wait_args(end, conditions, FOREVER));
        park(p);
        change();
        finish_woken(p)
    }

    /// The conditions of a channel, each when it holds already and when it
    /// comes true, alone and with others.
    fn conditions(c: &mut Checks) {
        const READABLE: Conditions = Conditions::READABLE;
        const WRITABLE: Conditions = Conditions::WRITABLE;
        const CLOSED: Conditions = Conditions::CLOSED;

        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let writer = a.duplicate(left, WRITE).expect("keep writer");

        c.check("a new channel has room, and nothing else holds")
            .equals(
                [EVERY, WRITABLE, READABLE | CLOSED].map(|asked| poll(&mut b, right, asked)),
                [holds(WRITABLE), holds(WRITABLE), LATE],
            );
        send(&mut a, left, b"x", &[]).expect("a message");
        c.check("all that hold come back together")
            .equals(poll(&mut b, right, EVERY), holds(READABLE | WRITABLE));
        c.check("one that nobody asked for does not come back")
            .equals(
                [READABLE, WRITABLE, CLOSED, READABLE | CLOSED]
                    .map(|asked| poll(&mut b, right, asked)),
                [holds(READABLE), holds(WRITABLE), LATE, holds(READABLE)],
            );
        for _ in 0..QUEUE_MESSAGES {
            send(&mut b, right, b"x", &[]).expect("fill the queue");
        }
        c.check("a full queue leaves only the message")
            .equals(poll(&mut b, right, EVERY), holds(READABLE));
        receive(&mut b, right, 1, 0).expect("take the message");
        c.check("nothing holds with a full queue and no message")
            .equals(poll(&mut b, right, EVERY), LATE);

        let ended = woken_by(&mut b, (right, EVERY), || {
            send(&mut a, left, b"x", &[]).expect("a message");
        });
        c.check("a message ends a wait for any of the three")
            .equals(ended, holds(READABLE));
        receive(&mut b, right, 1, 0).expect("take the message");
        let ended = woken_by(&mut b, (right, EVERY), || {
            receive(&mut a, left, 1, 0).expect("make room");
        });
        c.check("so does room").equals(ended, holds(WRITABLE));
        send(&mut b, right, b"x", &[]).expect("fill the queue again");
        let ended = woken_by(&mut b, (right, EVERY), || {
            a.close(left).expect("close the reader");
        });
        c.check("so does the loss of the reader, whose queue is gone")
            .equals(ended, holds(WRITABLE | CLOSED));
        let ended = woken_by(&mut b, (right, READABLE), || {
            a.close(writer).expect("close the writer");
        });
        c.check("the loss of the last writer makes an end readable")
            .equals(ended, holds(READABLE));
        c.check("everything holds once the peer is gone")
            .equals(poll(&mut b, right, EVERY), holds(EVERY));
        b.close(right).expect("close");

        let (left, right) = connect(&mut a, &mut b);
        let writer = a.duplicate(left, WRITE).expect("keep writer");
        let (transit, inbox) = pair(&mut a, 1, 1);
        send(&mut a, transit, b"", &[moving(left, READ)]).expect("queue the reader");
        let ended = woken_by(&mut b, (right, CLOSED), || {
            a.close(inbox).expect("discard the queue");
        });
        c.check("a queue that is discarded with the reader in it ends a wait")
            .equals(ended, holds(CLOSED));
        for end in [writer, transit] {
            a.close(end).expect("close");
        }
        b.close(right).expect("close");

        for (asked, found) in [
            (WRITABLE, WRITABLE),
            (CLOSED, CLOSED),
            (READABLE | CLOSED, CLOSED),
        ] {
            let (left, right) = connect(&mut a, &mut b);
            let writer = a.duplicate(left, WRITE).expect("keep writer");
            for _ in 0..QUEUE_MESSAGES {
                send(&mut b, right, b"x", &[]).expect("fill the queue");
            }
            let ended = woken_by(&mut b, (right, asked), || {
                a.close(left).expect("close the reader");
            });
            c.check("the loss of the reader alone ends a wait for one of its conditions")
                .equals(ended, holds(found));
            a.close(writer).expect("close the writer");
            b.close(right).expect("close");
        }

        for asked in [READABLE, WRITABLE, CLOSED, EVERY] {
            let (mut a, _) = current(&[]);
            let (_, right) = connect(&mut a, &mut b);
            for _ in 0..QUEUE_MESSAGES {
                send(&mut b, right, b"x", &[]).expect("fill the queue");
            }
            let ended = woken_by(&mut b, (right, asked), || {
                a.post(syscall::EXIT, [0; 5]);
                a.end();
            });
            c.check("the end of the peer's process makes all of them true at once")
                .equals(
                    (ended, poll(&mut b, right, EVERY)),
                    (holds(asked), holds(EVERY)),
                );
            b.close(right).expect("close");
        }
    }

    fn backpressure(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        for _ in 0..QUEUE_MESSAGES {
            send(&mut b, right, b"x", &[]).expect("fill queue");
        }
        let args = wait_args(right, Conditions::WRITABLE, 0);
        c.check("send readiness times out while its queue stays full")
            .equals(
                b.call(syscall::OBJECT_WAIT, args),
                Err(AxiomError::TimedOut),
            );
        let args = wait_args(right, Conditions::WRITABLE, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        receive(&mut a, left, 1, 0).expect("drain one slot");
        c.check("dequeue wakes send readiness")
            .equals(finish_woken(&mut b), holds(Conditions::WRITABLE));

        let args = wait_args(right, Conditions::CLOSED, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        let (transit, inbox) = pair(&mut a, 1, 1);
        send(&mut a, transit, b"", &[moving(left, WRITE)]).expect("move away read right");
        c.check("moving without READ wakes reader loss")
            .equals(finish_woken(&mut b), holds(Conditions::CLOSED));
        c.check("moving without READ closes the destination")
            .equals(send(&mut b, right, b"x", &[]), Err(AxiomError::PeerClosed));
        c.check("a writer counts while it is still queued")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::Busy));
        let (_, writers, _) = receive(&mut a, inbox, 0, 1).expect("get moved writer");
        send(&mut a, handle(writers[0].handle), b"y", &[]).expect("moved writer sends");
        c.check("the moved writer remains usable").equals(
            receive(&mut b, right, 1, 0).expect("receive").0,
            b"y".to_vec(),
        );
    }

    /// Every kind of deadline of a wait for a message, and a wait that is repeated
    /// because somebody else took the message.
    fn deadlines(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let args = wait_args(right, Conditions::READABLE, 0);

        TimedCall {
            caller: &mut b,
            number: syscall::OBJECT_WAIT,
            args,
            deadline: 2,
            late: AxiomError::TimedOut,
            undo: &mut || {},
        }
        .check(c);
        send(&mut a, left, b"x", &[]).expect("a message");
        c.check("a message still ends the wait")
            .equals(finish_woken(&mut b), holds(Conditions::READABLE));
        receive(&mut b, right, 1, 0).expect("take the message");

        let deadline = deadline_in(FAR);
        let args = wait_args(right, Conditions::READABLE, deadline);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        let first = scheduler::state(b.slot());
        send(&mut a, left, b"x", &[]).expect("a message");
        finish_woken(&mut b).expect("the message ends the wait");
        receive(&mut b, right, 1, 0).expect("somebody takes the message");
        clock::advance_to(clock::ticks() + FAR / 2);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        c.check("a repeated wait ends when the first one would have")
            .equals(scheduler::state(b.slot()), first);
        clock::advance_to(clock::ticks() + FAR);
        c.check("and is over then")
            .equals(finish_woken(&mut b), Err(AxiomError::TimedOut));

        let args = wait_args(right, Conditions::READABLE, deadline_in(FAR));
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        // The deadline passes after the message has come and before the thread
        // looks again.
        crate::tests::hooks::arm(1, || clock::advance_to(clock::ticks() + FAR));
        send(&mut a, left, b"x", &[]).expect("a message");
        c.check("a message that comes with the deadline wins over it")
            .equals(finish_woken(&mut b), holds(Conditions::READABLE));
    }

    fn fault_wakes_send(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let writer = a
            .duplicate(left, WRITE)
            .expect("keep a writer in the process");
        for _ in 0..QUEUE_MESSAGES {
            send(&mut b, right, b"x", &[]).expect("fill faulting reader queue");
        }
        let args = wait_args(right, Conditions::WRITABLE, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        a.write_after(user::WINDOW_END);
        a.post(syscall::TICKS, [0; 5]);
        let deadline = clock::ticks() + 500;
        let mut executor = scheduler::task::Executor::<0>::new();
        executor.run_until(|| b.is_done() || clock::ticks() >= deadline);
        assert!(
            b.is_done(),
            "the idle loop did not clean up the faulted reader"
        );
        c.check("the reader process faulted")
            .equals(matches!(a.end(), process::UserReturn::Fault(_)), true);
        c.check("a faulted reader wakes a sender waiting for room")
            .equals(finish_woken(&mut b), holds(Conditions::WRITABLE));
        c.check("faulted process drops the writer before its object is released")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::PeerClosed));
        c.check("the faulted process no longer holds its writer")
            .equals(
                process::close_in(a.process(), writer),
                Err(AxiomError::InvalidHandle),
            );
    }

    fn transferable_kinds(c: &mut Checks) {
        let boot = objects::boot_handles().expect("boot handles");
        let net = objects::with_objects(|arena, handles| {
            let id = arena
                .insert(objects::Object::NetDevice(wait_set::Watchers::EMPTY))
                .expect("fixture object");
            handles
                .insert(Access::new(ObjectKind::NetDevice, READ | COPY), id)
                .expect("fixture handle")
        });
        let (mut p, grants) = current(&[(boot.root, READ | COPY), (net, READ | COPY)]);
        process::close(net).expect("close kernel's fixture handle");
        let file = p
            .open(grants[0], "bin/hello", u64::from((READ | COPY).bits()))
            .expect("open transferable file");
        let (left, right) = pair(&mut p, 1, 3);
        send(
            &mut p,
            left,
            b"",
            &[
                moving(file, READ),
                moving(grants[0], READ),
                moving(grants[1], READ),
            ],
        )
        .expect("send file, directory and device");
        let (_, handles, _) = receive(&mut p, right, 0, 3).expect("receive each kind");
        for (received, kind) in handles.iter().zip([
            ObjectKind::File,
            ObjectKind::Directory,
            ObjectKind::NetDevice,
        ]) {
            c.check("received kind and rights agree with handle_info")
                .equals(
                    query(&mut p, handle(received.handle)),
                    Ok(HandleInfo {
                        kind: kind as u32,
                        rights: READ.bits().into(),
                        ..HandleInfo::default()
                    }),
                );
            assert_eq!(received.kind, kind as u32);
            assert_eq!(received.rights, u32::from(READ.bits()));
        }
    }

    fn fault_before_next_call(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (_, right) = connect(&mut a, &mut b);
        a.write_after(user::WINDOW_END);
        a.post(syscall::TICKS, [0; 5]);

        // Wait for the faulting thread to release its claim, without running the reaper.
        let end = clock::ticks() + 500;
        while !scheduler::has_stopped_thread() {
            assert!(clock::ticks() < end, "the reader did not fault");
            scheduler::yield_now();
        }
        // The live kernel handle keeps the process around through this one reaper turn.
        clock::with_ticks_paused(scheduler::kernel_yield);

        b.post(syscall::HANDLE_INFO, [raw(right), INFO, 0, 0, 0]);
        b.finish().expect("handle info after fault");
        let mut info = [0; HandleInfo::SIZE];
        b.read(INFO, &mut info);
        c.check("the next turn of the kernel thread after a fault withdraws the reader")
            .equals(word(&info, 24), PEER_HAS_NO_READER);
    }

    fn waking_call_keeps_its_stack(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        send(&mut a, left, b"x", &[]).expect("wake fixture");
        let page = b.space();
        page.change(DATA, crate::arch::paging::PageChange::Leave);
        b.post_six(
            syscall::CHANNEL_RECEIVE,
            [raw(right), DATA, 1, PATH_B, 0, INFO],
        );
        let deadline = clock::ticks() + 500;
        while scheduler::state(b.slot()) != ThreadState::Blocked(Block::Page) {
            assert!(clock::ticks() < deadline, "receiver did not park on a page");
            scheduler::kernel_yield();
        }

        let ended = process::object_id(a.process()).expect("faulting process id");
        crate::tests::hooks::arm_for(b.slot(), 1, move || {
            objects::with_objects(|arena, _| {
                let process = arena
                    .get(ended)
                    .expect("retained process")
                    .as_process()
                    .expect("a process");
                assert!(
                    process.lock_handles().handles.resolve(left).is_ok(),
                    "fault cleanup ran on a resumed syscall stack"
                );
            });
        });
        a.write_after(user::WINDOW_END);
        a.post(syscall::TICKS, [0; 5]);
        page.change(DATA, crate::arch::paging::PageChange::Arrive);
        // Wait without running the reaper so fault cleanup does not race the hook.
        let deadline = clock::ticks() + 500;
        while !b.is_done() {
            assert!(clock::ticks() < deadline, "resumed receive did not finish");
            scheduler::yield_now();
        }
        c.check("resumed receive completes without running fault cleanup")
            .equals(b.finish(), Ok(0));
    }

    fn killed_reader(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        let (transit, inbox) = connect(&mut a, &mut b);
        send(&mut a, transit, b"", &[copying(left, WRITE)]).expect("share writer");
        let (_, writers, _) = receive(&mut b, inbox, 0, 1).expect("writer received");
        let writer = handle(writers[0].handle);

        let args = wait_args(right, Conditions::CLOSED, FOREVER);
        b.post(syscall::OBJECT_WAIT, args);
        park(&b);
        drop(a);
        c.check("killing the reader process wakes its peer")
            .equals(finish_woken(&mut b), holds(Conditions::CLOSED));
        c.check("the killed reader's endpoint stays live through its copied writer")
            .equals(
                query(&mut b, writer).expect("writer info").rights,
                u32::from(WRITE.bits()),
            );
        c.check("a writer copied by channel_send still counts after the reader is killed")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::Busy));
        b.close(writer).expect("close copied writer");
        c.check("closing the copied writer ends the receive direction")
            .equals(receive(&mut b, right, 1, 0), Err(AxiomError::PeerClosed));
    }

    fn legacy_queue_writer(c: &mut Checks) {
        let (mut p, _) = current(&[]);
        let (left, right) = pair(&mut p, 1, 1);
        let (legacy_send, legacy_inbox) = p.channel().expect("old pair");
        let (transit, _inbox) = pair(&mut p, 1, 1);

        p.send(legacy_send, b"", &[(left, WRITE)])
            .expect("copy writer into old queue");
        send(&mut p, transit, b"", &[moving(left, READ)]).expect("leave writer in old queue");
        c.check("writer queued on old channel counts")
            .equals(receive(&mut p, right, 1, 0), Err(AxiomError::Busy));
        p.close(legacy_inbox).expect("destroy old queue");
        c.check("destroying the old queue closes its new writer")
            .equals(receive(&mut p, right, 1, 0), Err(AxiomError::PeerClosed));
    }

    fn detached_queue_indexes(c: &mut Checks) {
        let (mut p, _) = current(&[]);
        let (left, right) = pair(&mut p, 1, 1);
        let (inner_send, inner_read) = pair(&mut p, 1, 1);
        let (transit, inbox) = pair(&mut p, 1, 1);
        let alias = p
            .duplicate(right, WRITE | COPY)
            .expect("keep endpoint live");
        send(&mut p, left, b"", &[copying(inner_read, WRITE)]).expect("hold nested writer");
        p.close(right).expect("lose reader");

        c.check("discarding the queue clears its held-end count")
            .equals(
                send(&mut p, transit, b"", &[moving(alias, WRITE | COPY)]),
                Ok(0),
            );
        let (_, received, _) = receive(&mut p, inbox, 0, 1).expect("receive alias");
        c.check("discarding the queue clears its held ends' incoming count")
            .equals(
                send(
                    &mut p,
                    inner_send,
                    b"",
                    &[moving(handle(received[0].handle), WRITE)],
                ),
                Ok(0),
            );
    }

    fn payload_budget(c: &mut Checks) {
        let (mut p, _) = current(&[]);
        let (send_end, inbox) = pair(&mut p, 1, 8);
        let (overflow, overflow_inbox) = pair(&mut p, 8192, 1);
        let (spare, _spare_inbox) = pair(&mut p, 1, 0);
        let bytes = alloc::vec![42; MESSAGE_BYTES];

        send(&mut p, overflow, b"x", &[]).expect("short payload");
        c.check("short payload charge includes heap alignment")
            .equals(
                ipc::payload_bytes(),
                crate::memory::heap::byte_allocation_size(1).expect("heap layout"),
            );
        receive(&mut p, overflow_inbox, 1, 0).expect("free short payload");
        c.check("receive returns the rounded charge exactly once")
            .equals(ipc::payload_bytes(), 0);
        for _ in 0..QUEUE_MESSAGES {
            let mut transfers = Vec::new();
            for _ in 0..MESSAGE_HANDLES {
                let (writer, reader) = pair(&mut p, 8192, 0);
                for _ in 0..QUEUE_MESSAGES {
                    send(&mut p, writer, &bytes, &[]).expect("fill nested queue");
                }
                p.close(writer).expect("share only its reader");
                transfers.push(moving(reader, READ));
            }
            send(&mut p, send_end, b"", &transfers).expect("queue readers at zero payload charge");
        }
        c.check("nested queues reach the shared 1 MiB payload cap")
            .equals(ipc::payload_bytes(), ipc::PAYLOAD_LIMIT);
        c.check("a send above the shared cap returns OutOfMemory")
            .equals(
                send(&mut p, overflow, &bytes, &[moving(spare, ALL)]),
                Err(AxiomError::OutOfMemory),
            );
        c.check("payload cap refusal preserves source handles and charge")
            .equals(
                (query(&mut p, spare).is_ok(), ipc::payload_bytes()),
                (true, ipc::PAYLOAD_LIMIT),
            );
        c.check("payload cap refusal leaves its destination empty")
            .equals(
                receive(&mut p, overflow_inbox, 8192, 1),
                Err(AxiomError::Busy),
            );

        let (mut other, _) = current(&[]);
        let (_, second) = pair(&mut other, 1, 0);
        c.check("another process can start with the shared cap exhausted")
            .equals(query(&mut other, second).is_ok(), true);
        let (_, received, _) = receive(&mut p, inbox, 0, 8).expect("extract nested readers");
        let reader = handle(received[0].handle);
        c.check("receive releases a full payload charge").equals(
            receive(&mut p, reader, 8192, 0).map(|(data, _, _)| data.len()),
            Ok(MESSAGE_BYTES),
        );
        c.check("sending works again after a payload is received")
            .equals(send(&mut p, overflow, &bytes, &[]), Ok(0));
        drop(p);
        c.check("all queued payload charges return to zero")
            .equals(ipc::payload_bytes(), 0);
    }

    fn runtime_wrappers(c: &mut Checks) {
        let program = process::loader::start_program("memtest", b"messages")
            .expect("start runtime message fixture");
        let outcome = process::wait(program);
        process::close(program).expect("close runtime fixture");
        c.check("ring-three runtime wrappers create move receive and inspect")
            .equals(outcome, Ok(process::UserReturn::Exited(0)));
    }

    fn drop_queues(c: &mut Checks) {
        let console = objects::boot_handles().expect("boot handles").console;
        let (mut p, grants) = current(&[(console, READ | COPY)]);
        let (left, right) = pair(&mut p, 1, 8);
        let (child_send, child_recv) = pair(&mut p, 1, 8);
        let remaining = p.duplicate(right, WRITE).expect("keep endpoint live");
        let copies: Vec<_> = (0..8)
            .map(|_| p.duplicate(grants[0], READ | COPY).expect("console copy"))
            .collect();
        let handles: Vec<_> = copies.iter().map(|&copy| copying(copy, READ)).collect();
        let baseline = objects::references(console).expect("base count");
        for _ in 0..QUEUE_MESSAGES {
            send(&mut p, child_send, b"x", &handles).expect("full child queue");
        }
        for _ in 1..QUEUE_MESSAGES {
            send(&mut p, left, b"x", &handles).expect("fill parent queue");
        }
        let mut last = handles;
        last[7] = moving(child_recv, ALL);
        send(&mut p, left, b"x", &last).expect("queue child reader");
        c.check("full queues own all 63 console references")
            .equals(objects::references(console), Ok(baseline + 63));
        p.close(right).expect("drop reader of still-live endpoint");
        c.check("reader loss refunds payloads while its endpoint survives")
            .equals(ipc::payload_bytes(), 0);
        c.check("reader loss releases both full queues")
            .equals(objects::references(console), Ok(baseline));
        c.check("the endpoint itself survives queue release")
            .equals(
                query(&mut p, remaining).expect("remaining writer").rights,
                u32::from(WRITE.bits()),
            );
        c.check("a nested reader is closed when discarded").equals(
            send(&mut p, child_send, b"", &[]),
            Err(AxiomError::PeerClosed),
        );
        // No output or input is touched at zero capacity.
        c.check("send ignores empty buffer pointers").equals(
            p.call(
                syscall::CHANNEL_SEND,
                [raw(remaining), user::WINDOW_END, 0, u64::MAX, 0],
            ),
            Ok(0),
        );
    }
}

#[cfg(feature = "test-msg")]
pub(super) fn run() {
    positive::run();
}
