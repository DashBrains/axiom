//! Exercises the message ABI through the ring-3 syscall proxy.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(clippy::indexing_slicing, reason = "fixed offsets in ABI fixtures")]

use abi::channel::{
    ChannelPair, HandleInfo, HandleTransfer, MessageInfo, ReceivedHandle, TransferOperation,
    WaitCondition, WaitEntry,
};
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
    proxy
        .call(
            syscall::CHANNEL_CREATE,
            [bytes.into(), count.into(), INFO, 0, 0],
        )
        .expect("create new channel");
    let mut record = [0; ChannelPair::SIZE];
    proxy.read(INFO, &mut record);
    (handle(quad(&record, 0)), handle(quad(&record, 8)))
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

#[expect(
    clippy::too_many_arguments,
    reason = "the proxy and the syscall inputs"
)]
pub(super) fn wait_args(
    proxy: &mut Proxy,
    endpoint: Handle,
    condition: WaitCondition,
    timeout: u64,
) -> [u64; 5] {
    let entry = WaitEntry::new(endpoint, condition);
    proxy.write(PATH_A, &entry.encode());
    [PATH_A, 1, timeout, 0, 0]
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
    (
        counts(),
        crate::memory::stats().expect("heap usage").heap_used,
    )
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
    use crate::process;
    use crate::scheduler::{self, Block, ThreadState, clock};
    use crate::tests::checks::Checks;

    use super::*;

    pub(super) fn run() {
        let mut c = Checks::new("msg");
        let baseline = resources();
        round_trip(&mut c);
        c.check("round trip returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        label_after_exit(&mut c);
        c.check("label transfer returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        close_and_wake(&mut c);
        c.check("closing returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        backpressure(&mut c);
        c.check("backpressure returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        fault_wakes_send(&mut c);
        c.check("fault teardown returns frames, objects and heap")
            .equals(resources(), baseline.clone());
        transferable_kinds(&mut c);
        c.check("kind checks return frames, objects and heap")
            .equals(resources(), baseline.clone());
        drop_queues(&mut c);
        c.check("draining returns frames, objects and heap")
            .equals(resources(), baseline);
        c.finish();
    }

    /// Bootstraps a new channel across two processes. A legacy message
    /// copies a writer before the new channel moves its dedicated reader.
    fn connect(a: &mut Proxy, b: &mut Proxy) -> (Handle, Handle) {
        let (kernel_a, kernel_b) = ipc::kernel_pair().expect("bootstrap legacy pair");
        let bridge_a = process::delegate_into(a.process(), kernel_a, WRITE).expect("legacy sender");
        let bridge_b =
            process::delegate_into(b.process(), kernel_b, READ).expect("legacy receiver");
        process::close(kernel_a).expect("close legacy kernel sender");
        process::close(kernel_b).expect("close legacy kernel receiver");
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
        drop(a);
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
        let deadline = clock::ticks() + 100;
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
        let deadline = clock::ticks() + 60;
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
        let args = wait_args(&mut b, right, WaitCondition::PeerHasNoReader, FOREVER);
        b.post(syscall::CHANNEL_WAIT, args);
        park(&b);
        a.close(left).expect("close reader");
        c.check("condition three wakes at reader loss")
            .equals(finish_woken(&mut b), Ok(0));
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
        let args = wait_args(&mut b, right, WaitCondition::Receive, FOREVER);
        b.post(syscall::CHANNEL_WAIT, args);
        park(&b);
        let (transit, inbox) = pair(&mut a, 1, 1);
        send(&mut a, transit, b"", &[moving(left, READ)]).expect("move away write right");
        c.check("last writer loss on move wakes channel_wait")
            .equals(finish_woken(&mut b), Ok(0));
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

    fn backpressure(c: &mut Checks) {
        let (mut a, _) = current(&[]);
        let (mut b, _) = current(&[]);
        let (left, right) = connect(&mut a, &mut b);
        for _ in 0..QUEUE_MESSAGES {
            send(&mut b, right, b"x", &[]).expect("fill queue");
        }
        let args = wait_args(&mut b, right, WaitCondition::Send, 0);
        c.check("send readiness times out while its queue stays full")
            .equals(
                b.call(syscall::CHANNEL_WAIT, args),
                Err(AxiomError::TimedOut),
            );
        let (cancel, cancellation) = pair(&mut b, 1, 0);
        send(&mut b, cancel, b"x", &[]).expect("queue cancellation");
        let entries = [
            WaitEntry::new(right, WaitCondition::Send),
            WaitEntry::new(cancellation, WaitCondition::Receive),
        ];
        let entries: Vec<_> = entries.into_iter().flat_map(WaitEntry::encode).collect();
        b.write(PATH_A, &entries);
        c.check("second endpoint cancels a blocked send").equals(
            b.call(syscall::CHANNEL_WAIT, [PATH_A, 2, FOREVER, 0, 0]),
            Ok(1),
        );
        let args = wait_args(&mut b, right, WaitCondition::Send, FOREVER);
        b.post(syscall::CHANNEL_WAIT, args);
        park(&b);
        receive(&mut a, left, 1, 0).expect("drain one slot");
        c.check("dequeue wakes send readiness")
            .equals(finish_woken(&mut b), Ok(0));

        let args = wait_args(&mut b, right, WaitCondition::PeerHasNoReader, FOREVER);
        b.post(syscall::CHANNEL_WAIT, args);
        park(&b);
        let (transit, inbox) = pair(&mut a, 1, 1);
        send(&mut a, transit, b"", &[moving(left, WRITE)]).expect("move away read right");
        c.check("moving without READ wakes reader loss")
            .equals(finish_woken(&mut b), Ok(0));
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
        let args = wait_args(&mut b, right, WaitCondition::Send, FOREVER);
        b.post(syscall::CHANNEL_WAIT, args);
        park(&b);
        a.write_after(user::WINDOW_END);
        a.post(syscall::TICKS, [0; 5]);
        c.check("the reader process faulted")
            .equals(matches!(a.end(), process::UserReturn::Fault(_)), true);
        c.check("a faulted reader wakes a sender waiting for room")
            .equals(finish_woken(&mut b), Ok(0));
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
                .insert(objects::Object::NetDevice)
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
