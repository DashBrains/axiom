//! Shared memory through the old channels, and readiness on those channels.

#![expect(clippy::expect_used, reason = "a QEMU case fails by panicking")]

use abi::channel::{WaitCondition, WaitEntry};
use abi::memory::{MapRequest, Permissions};
use abi::{AxiomError, Handle, Rights, syscall, user, version};

use super::proxy::{PATH_A, Proxy, raw};

pub(super) const PAGE: u64 = user::PAGE_SIZE;
pub(super) const RW: Rights = Rights::READ.union(Rights::WRITE);
pub(super) const COPY: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
pub(super) const ALL: Rights = RW.union(COPY);

pub(super) fn client(grants: &[(Handle, Rights)]) -> (Proxy, alloc::vec::Vec<Handle>) {
    Proxy::for_version(version::CURRENT, grants)
}

pub(super) fn create(p: &mut Proxy, length: u64, rights: Rights) -> Handle {
    handle(
        p.call(
            syscall::MEMORY_CREATE,
            [length, rights.bits().into(), 0, 0, 0],
        )
        .expect("memory object"),
    )
}

pub(super) fn handle(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("a 32-bit handle"))
}

pub(super) fn map(p: &mut Proxy, object: Handle, request: MapRequest) -> Result<u64, AxiomError> {
    let space = handle(p.call(syscall::ADDRESS_SPACE_SELF, [0; 5])?);
    p.write(
        PATH_A,
        &MapRequest {
            object: raw(object),
            ..request
        }
        .encode(),
    );
    let mapped = p.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]);
    p.close(space).expect("close address space handle");
    mapped
}

pub(super) fn mapping(length: u64, permissions: Permissions) -> MapRequest {
    MapRequest {
        length,
        permissions: permissions.bits(),
        maximum: permissions.bits(),
        ..MapRequest::default()
    }
}

pub(super) fn entry(endpoint: Handle, condition: WaitCondition) -> WaitEntry {
    WaitEntry::new(endpoint, condition)
}

pub(super) fn wait_args(p: &mut Proxy, entries: &[WaitEntry], timeout: u64) -> [u64; 5] {
    let records: alloc::vec::Vec<_> = entries.iter().flat_map(|entry| entry.encode()).collect();
    p.write(PATH_A, &records);
    [PATH_A, entries.len() as u64, timeout, 0, 0]
}

pub(super) fn wait(p: &mut Proxy, entries: &[WaitEntry], timeout: u64) -> Result<u64, AxiomError> {
    let args = wait_args(p, entries, timeout);
    p.call(syscall::CHANNEL_WAIT, args)
}

#[cfg(feature = "test-shm")]
mod positive {
    use core::num::NonZeroU16;

    use abi::channel::{FOREVER, MAX_BYTES, QUEUE_MESSAGES, WaitCondition as Ready};
    use word_count::{
        CountMemory, Counts as WordCounts, Hello, HelloReply, RequestHeader, VERSION,
    };

    use crate::ipc;
    use crate::objects;
    use crate::process::services::{self, Service};
    use crate::scheduler::{self, Block, ThreadState, clock};
    use crate::tests::{checks::Checks, counts, hooks};

    use super::*;

    pub(super) fn run() {
        let baseline = counts();
        let mut checks = Checks::new("shm");

        count_shared(&mut checks);
        mapping_lifetime(&mut checks);
        waits_for_room(&mut checks);
        closes_before_park(&mut checks);
        checks
            .check("all resource counts are back at their start")
            .equals(counts(), baseline);
        checks.finish();
    }

    fn count_shared(c: &mut Checks) {
        services::start(Service::Counting).expect("start wcd");
        let connect = services::connect(Service::Counting).expect("connect endpoint");
        let (mut p, handles) = client(&[(connect, Rights::WRITE)]);
        let [connect] = handles.as_slice() else {
            panic!("one connect endpoint")
        };
        let (channel, service) = p.channel().expect("client channel");
        let hello = Hello::new(VERSION);
        p.send(*connect, &hello.encode(), &[(service, RW)])
            .expect("send HELLO");
        p.close(service).expect("close the service end");
        let (reply, _) = p.receive(channel, MAX_BYTES, 0).expect("HELLO reply");
        assert!(
            HelloReply::decode(hello, &reply, 0)
                .expect("decode HELLO")
                .accepted()
        );

        let length = CountMemory::MAX_LENGTH;
        let memory = create(&mut p, length, ALL);
        let start = map(&mut p, memory, mapping(length, Permissions::READ_WRITE))
            .expect("map shared memory");
        let mut page = alloc::vec![0u8; crate::tests::to_usize(PAGE)];
        for word in page.as_chunks_mut::<8>().0 {
            word.copy_from_slice(b"ab cd\ne ");
        }
        for offset in (0..length).step_by(page.len()) {
            p.write(start + offset, &page);
        }

        let id = NonZeroU16::new(2).expect("nonzero id");
        let header = CountMemory::header(id).expect("count header");
        let request = CountMemory { length }.encode(header).expect("encode");
        p.send(channel, &request, &[(memory, Rights::READ)])
            .expect("send only the descriptor");
        p.close(memory).expect("close the source handle");
        let (reply, handles) = p.receive(channel, MAX_BYTES, 0).expect("counts");
        c.check("wcd counts 1 MiB through a read-only memory grant")
            .equals(
                WordCounts::decode(header, &reply, handles.len()),
                Ok(Ok(WordCounts {
                    lines: length / 8,
                    words: 3 * length / 8,
                    bytes: length,
                })),
            );

        let wrong = create(&mut p, PAGE, ALL);
        let header = CountMemory::header(NonZeroU16::new(3).expect("nonzero id")).expect("header");
        let request = CountMemory { length }.encode(header).expect("encode");
        p.send(channel, &request, &[(wrong, Rights::READ)])
            .expect("short object");
        let (reply, _) = p.receive(channel, MAX_BYTES, 0).expect("refusal");
        c.check("wcd rejects a count past the end of the object")
            .equals(
                RequestHeader::reply(header, &reply).map(|(outcome, _)| outcome.0),
                Ok(word_count::BAD_REQUEST),
            );

        drop(p);
        services::stop(Service::Counting).expect("stop wcd");
    }

    fn mapping_lifetime(c: &mut Checks) {
        let baseline = counts();
        for sender_first in [true, false] {
            let (server, receiver) = ipc::kernel_pair().expect("channel");
            let (mut p, sends) = client(&[(server, RW)]);
            let (mut q, receives) = client(&[(receiver, RW)]);
            let [send] = sends.as_slice() else {
                panic!("one sender")
            };
            let [receive] = receives.as_slice() else {
                panic!("one receiver")
            };
            objects::close_kernel_handle(server).expect("close the kernel sender");
            objects::close_kernel_handle(receiver).expect("close the kernel receiver");

            let object = create(&mut p, PAGE, ALL);
            let start = map(&mut p, object, mapping(PAGE, Permissions::READ_WRITE)).expect("map");
            p.write(start, b"one object");
            p.send(*send, b"", &[(object, Rights::READ)])
                .expect("send object");
            p.close(object).expect("close the source handle");
            let (_, entries) = q
                .receive(*receive, 0, 1)
                .expect("receive the object without allocating an arena slot");
            let [object] = entries.as_slice() else {
                panic!("one object")
            };
            let dest =
                map(&mut q, *object, mapping(PAGE, Permissions::READ)).expect("read-only map");
            q.close(*object).expect("close the receiver handle");
            let mut bytes = [0; 10];
            q.read(dest, &mut bytes);
            c.check("two address spaces see the same frames after both handles close")
                .equals(&bytes, b"one object");

            if sender_first {
                drop(p);
                q.read(dest, &mut bytes);
                c.check("the receiver mapping survives the end of the sender")
                    .equals(&bytes, b"one object");
                // The receiver still owns the mapping when the kernel ends it.
                drop(q);
            } else {
                drop(q);
                p.read(start, &mut bytes);
                c.check("the sender mapping survives the end of the receiver")
                    .equals(&bytes, b"one object");
                drop(p);
            }
            c.check("ending both processes releases the shared frames")
                .equals(counts(), baseline.clone());
        }
    }

    fn blocked(p: &Proxy) {
        let deadline = clock::ticks() + 500;
        while !matches!(
            scheduler::state(p.slot()),
            ThreadState::Blocked(Block::Message { .. })
        ) {
            assert!(clock::ticks() < deadline, "channel wait never parked");
            scheduler::kernel_yield();
        }
    }

    fn completed(p: &mut Proxy, operation: &str) -> Result<u64, AxiomError> {
        let limit = clock::ticks() + 100;
        while !p.is_done() {
            assert!(clock::ticks() < limit, "{operation} did not wake");
            scheduler::kernel_yield();
        }
        p.finish()
    }

    fn waits_for_room(c: &mut Checks) {
        let (send, receive) = ipc::kernel_pair().expect("channel");
        let (cancel, signal) = ipc::kernel_pair().expect("cancel channel");
        let (mut reader, receivers) = client(&[(receive, RW), (signal, RW)]);
        let [read, signal_handle] = receivers.as_slice() else {
            panic!("receive and signal")
        };
        let (mut first, endpoints) = client(&[(send, RW), (cancel, RW)]);
        let [write, cancel_handle] = endpoints.as_slice() else {
            panic!("write and cancel")
        };
        let (mut second, endpoints) = client(&[(send, RW)]);
        let [other] = endpoints.as_slice() else {
            panic!("one other sender")
        };
        for end in [send, receive, cancel, signal] {
            objects::close_kernel_handle(end).expect("close the kernel endpoint");
        }
        let send_ready = entry(*write, Ready::Send);
        let other_ready = entry(*other, Ready::Send);
        c.check("space is ready on an empty channel")
            .equals(wait(&mut first, &[send_ready], 0), Ok(0));

        for _ in 0..QUEUE_MESSAGES {
            first.send(*write, b"x", &[]).expect("fill the queue");
        }
        c.check("a full queue is not ready to send").equals(
            wait(&mut first, &[send_ready], 0),
            Err(AxiomError::TimedOut),
        );
        c.check("a channel with a message is ready to receive")
            .equals(wait(&mut reader, &[entry(*read, Ready::Receive)], 0), Ok(0));

        let args = wait_args(&mut first, &[send_ready], FOREVER);
        first.post(syscall::CHANNEL_WAIT, args);
        blocked(&first);
        let args = wait_args(&mut second, &[other_ready], FOREVER);
        second.post(syscall::CHANNEL_WAIT, args);
        blocked(&second);
        reader.receive(*read, 1, 0).expect("drain exactly one slot");
        c.check("the first sender wakes for room")
            .equals(completed(&mut first, "first writer"), Ok(0));
        c.check("the second sender also wakes for that room")
            .equals(completed(&mut second, "second writer"), Ok(0));
        first.send(*write, b"x", &[]).expect("fill the queue again");

        let cancel_ready = entry(*cancel_handle, Ready::Receive);
        let args = wait_args(&mut first, &[send_ready, cancel_ready], FOREVER);
        first.post(syscall::CHANNEL_WAIT, args);
        blocked(&first);
        reader
            .send(*signal_handle, b"", &[])
            .expect("cancel the wait");
        c.check("a message on the second endpoint cancels the send wait")
            .equals(completed(&mut first, "cancelled writer"), Ok(1));
        first
            .receive(*cancel_handle, 0, 0)
            .expect("cancel message is still queued");

        let ticks = clock::ticks();
        let args = wait_args(&mut first, &[send_ready], 3);
        first.post(syscall::CHANNEL_WAIT, args);
        c.check("a full queue wait reaches its deadline").equals(
            completed(&mut first, "deadline waiter"),
            Err(AxiomError::TimedOut),
        );
        assert!(clock::ticks() >= ticks + 3);

        let args = wait_args(&mut first, &[send_ready], FOREVER);
        first.post(syscall::CHANNEL_WAIT, args);
        blocked(&first);
        reader.close(*read).expect("close the receiving end");
        c.check("peer closure wakes a sender even when the queue was full")
            .equals(completed(&mut first, "closed writer"), Ok(0));
        c.check("the send reports the peer is closed")
            .equals(first.send(*write, b"x", &[]), Err(AxiomError::PeerClosed));
        c.check("receive readiness also sees a closed peer")
            .equals(wait(&mut first, &[entry(*write, Ready::Receive)], 0), Ok(0));
    }

    fn closes_before_park(c: &mut Checks) {
        let (receive, peer) = ipc::kernel_pair().expect("channel");
        let (mut p, grants) = client(&[(receive, Rights::READ)]);
        let [receive_handle] = grants.as_slice() else {
            panic!("one receiver")
        };
        objects::close_kernel_handle(receive).expect("drop kernel receiver");
        hooks::arm(2, move || {
            objects::close_kernel_handle(peer).expect("close peer before park")
        });
        let args = wait_args(&mut p, &[entry(*receive_handle, Ready::Receive)], FOREVER);
        p.post(syscall::CHANNEL_WAIT, args);
        c.check("a peer close between the readiness check and park is remembered")
            .equals(completed(&mut p, "last-reference waiter"), Ok(0));
    }
}

#[cfg(feature = "test-shm")]
pub(super) fn run() {
    positive::run();
}
