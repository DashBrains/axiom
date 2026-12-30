//! Shared memory counted by the boot service through its channels, object
//! lifetimes and readiness on the old channels.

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

pub(super) fn wait_args(p: &mut Proxy, entries: &[WaitEntry], deadline: u64) -> [u64; 5] {
    let records: alloc::vec::Vec<_> = entries.iter().flat_map(|entry| entry.encode()).collect();
    p.write(PATH_A, &records);
    [PATH_A, entries.len() as u64, deadline, 0, 0]
}

pub(super) fn wait(p: &mut Proxy, entries: &[WaitEntry], deadline: u64) -> Result<u64, AxiomError> {
    let args = wait_args(p, entries, deadline);
    p.call(syscall::CHANNEL_WAIT, args)
}

#[cfg(feature = "test-shm")]
mod positive {
    use core::num::NonZeroU16;

    use abi::channel::{FOREVER, MAX_BYTES, MAX_WAIT, QUEUE_MESSAGES, WaitCondition as Ready};
    use word_count::{
        Count, CountMemory, Counts as WordCounts, FILE_VERSION, Hello, HelloReply, Outcome,
        RequestHeader, VERSION, Version,
    };

    use abi::ObjectKind;
    use abi::clock::tick_of_deadline;

    use crate::ipc;
    use crate::objects;
    use crate::process::{
        self,
        services::{self, Service},
    };
    use crate::scheduler::{self, Block, ThreadState, clock};
    use crate::tests::{checks::Checks, counts, deadlines::deadline_in, hooks};

    use super::*;

    pub(super) fn run() {
        let baseline = counts();
        let mut checks = Checks::new("shm");

        count_shared(&mut checks);
        fair_counting(&mut checks);
        mapping_lifetime(&mut checks);
        waits_for_room(&mut checks);
        eighth_entry(&mut checks);
        reused_waiter_slot(&mut checks);
        closes_before_park(&mut checks);
        checks
            .check("all resource counts are back at their start")
            .equals(counts(), baseline);
        checks.finish();
    }

    fn connect_to(p: &mut Proxy, connect: Handle, version: Version) -> (Handle, Version) {
        let (channel, service) = p.service_channel().expect("client channel");
        let hello = Hello::new(version);
        p.send_native(
            connect,
            &hello.encode(),
            &[super::super::msg::moving(service, RW)],
        )
        .expect("send HELLO");
        let reply = p.wait_native(channel, 600).expect("HELLO reply");
        let reply = HelloReply::decode(hello, &reply, 0).expect("decode HELLO");
        assert!(reply.accepted());
        (channel, reply.version)
    }

    fn memory_request(length: u64) -> (RequestHeader, [u8; CountMemory::SIZE]) {
        let id = NonZeroU16::new(2).expect("nonzero id");
        let header = CountMemory::header(id).expect("count header");
        (
            header,
            CountMemory { length }.encode(header).expect("encode"),
        )
    }

    fn shared_count(
        p: &mut Proxy,
        channel: Handle,
        (object, rights, length): (Handle, Rights, u64),
    ) -> Result<WordCounts, Outcome> {
        let (header, request) = memory_request(length);
        p.send_native(
            channel,
            &request,
            &[super::super::msg::copying(object, rights)],
        )
        .expect("send descriptor");
        let reply = p.wait_native(channel, 600).expect("counts");
        WordCounts::decode(header, &reply, 0).expect("decode counts")
    }

    fn count_shared(c: &mut Checks) {
        services::start(Service::Counting).expect("start wcd");
        let connect = services::connect(Service::Counting).expect("connect endpoint");
        let root = objects::boot_handles().expect("boot handles").root;
        let (mut p, handles) = client(&[(connect, Rights::WRITE), (root, Rights::READ | COPY)]);
        let [connect, root] = handles.as_slice() else {
            panic!("connect endpoint and root")
        };
        let (channel, advertised) = connect_to(&mut p, *connect, CountMemory::VERSION);
        c.check("a shared-count client negotiates counting protocol 2.1")
            .equals(
                advertised,
                Version {
                    minor: 1,
                    ..FILE_VERSION
                },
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

        let expected = WordCounts {
            lines: length / 8,
            words: 3 * length / 8,
            bytes: length,
        };
        c.check("wcd counts 1 MiB through a read-only memory grant")
            .equals(
                shared_count(&mut p, channel, (memory, Rights::READ, length)),
                Ok(expected),
            );

        // The first mapping may have allocated page tables the service keeps.
        let service = services::process(Service::Counting).expect("counting process");
        let slot = process::thread_slot(service).expect("counting thread slot");
        blocked_slot(slot);
        let before = counts();
        c.check("wcd counts the same object again").equals(
            shared_count(&mut p, channel, (memory, Rights::READ, length)),
            Ok(expected),
        );
        blocked_slot(slot);
        c.check("the running service releases each grant and mapping before the next request")
            .equals(counts(), before);
        let service = process::object_id(service).expect("counting process id");
        let local_spaces = objects::with_objects(|arena, _| {
            let process = arena
                .get(service)
                .expect("service exists")
                .as_process()
                .expect("process");
            process.handles.stats().count(ObjectKind::AddressSpace)
        });
        c.check("wcd keeps one address space handle between shared requests")
            .equals(local_spaces, 1);
        p.close(memory).expect("close the source handle");

        refused_counts(c, (&mut p, channel), *root);
        file_version(c, (&mut p, *connect), *root);
        drop(p);
        services::stop(Service::Counting).expect("stop wcd");
    }

    fn refused_counts(c: &mut Checks, (p, channel): (&mut Proxy, Handle), root: Handle) {
        let short = create(p, PAGE, ALL);
        let unreadable = create(p, PAGE, Rights::WRITE | COPY);
        let file = open_count_file(p, root);
        for (name, input) in [
            (
                "wcd rejects a count past the end of the object",
                (short, Rights::READ, CountMemory::MAX_LENGTH),
            ),
            (
                "wcd rejects a memory grant without READ",
                (unreadable, Rights::WRITE, 1),
            ),
            (
                "wcd rejects a file in a shared count request",
                (file, Rights::READ, 1),
            ),
        ] {
            c.check(name).equals(
                shared_count(p, channel, input),
                Err(Outcome(word_count::BAD_REQUEST)),
            );
        }
        for handle in [short, unreadable, file] {
            p.close(handle).expect("close invalid grant");
        }
    }

    fn open_count_file(p: &mut Proxy, root: Handle) -> Handle {
        p.open(root, "bin/hello", u64::from((Rights::READ | COPY).bits()))
            .expect("open count file")
    }

    fn file_version(c: &mut Checks, (p, connect): (&mut Proxy, Handle), root: Handle) {
        let (channel, advertised) = connect_to(p, connect, FILE_VERSION);
        c.check("a 2.0 file client still sees the service advertise 2.1")
            .equals(advertised, VERSION);

        let object = create(p, PAGE, ALL);
        c.check("a 2.0 connection rejects operation 3").equals(
            shared_count(p, channel, (object, Rights::READ, 1)),
            Err(Outcome(word_count::UNSUPPORTED)),
        );
        p.close(object).expect("close the memory object");

        let file = open_count_file(p, root);
        let size = p.stat(file).expect("file size").size;
        let header = Count::header(NonZeroU16::new(3).expect("request id")).expect("count header");
        p.send_native(
            channel,
            &header.request_bytes(),
            &[super::super::msg::copying(file, Rights::READ)],
        )
        .expect("send file count");
        let reply = p.wait_native(channel, 600).expect("file count reply");
        c.check("operation 1 still counts a file on the same 2.0 connection")
            .equals(
                WordCounts::decode(header, &reply, 0)
                    .expect("decode")
                    .map(|counts| counts.bytes),
                Ok(size),
            );
        p.close(file).expect("close file");
        p.close(channel).expect("close the 2.0 connection");
    }

    fn fair_counting(c: &mut Checks) {
        services::start(Service::Counting).expect("start wcd");
        let connect = services::connect(Service::Counting).expect("connect endpoint");
        let (mut busy, grants) = client(&[(connect, Rights::WRITE)]);
        let [busy_connect] = grants.as_slice() else {
            panic!("busy connect endpoint")
        };
        let (busy_channel, _) = connect_to(&mut busy, *busy_connect, CountMemory::VERSION);
        let large = create(&mut busy, CountMemory::MAX_LENGTH, ALL);

        let (mut other, grants) = client(&[(connect, Rights::WRITE)]);
        let [other_connect] = grants.as_slice() else {
            panic!("other connect endpoint")
        };
        let (other_channel, _) = connect_to(&mut other, *other_connect, CountMemory::VERSION);
        let small = create(&mut other, PAGE, ALL);

        let (_, request) = memory_request(CountMemory::MAX_LENGTH);
        busy.flood(
            busy_channel,
            (&request, &[super::super::msg::copying(large, Rights::READ)]),
        );
        let limit = clock::ticks() + 100;
        while busy.busy_sends() == 0 {
            assert!(
                clock::ticks() < limit,
                "the busy client's queue never filled"
            );
            scheduler::kernel_yield();
        }
        let (header, request) = memory_request(1);
        other
            .send_native(
                other_channel,
                &request,
                &[super::super::msg::copying(small, Rights::READ)],
            )
            .expect("send small count");
        c.check("the second client is answered while the first keeps its queue full")
            .equals(
                wait(
                    &mut other,
                    &[entry(other_channel, Ready::Receive)],
                    deadline_in(100),
                ),
                Ok(0),
            );
        let (reply, handles) = other
            .receive_native(other_channel, MAX_BYTES, 0)
            .expect("small count");
        let counted =
            WordCounts::decode(header, &reply, handles.len()).expect("decode small count");
        let busy_alive = process::try_wait(busy.process())
            .expect("busy client state")
            .is_none();
        assert!(busy_alive, "busy client stopped");
        assert_eq!(
            counted,
            Ok(WordCounts {
                lines: 0,
                words: 1,
                bytes: 1
            })
        );

        drop(busy);
        drop(other);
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
        blocked_slot(p.slot());
    }

    fn blocked_slot(slot: usize) {
        let deadline = clock::ticks() + 500;
        while !matches!(
            scheduler::state(slot),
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
        let args = wait_args(&mut first, &[send_ready], 0);
        let switches = scheduler::switch_ins(first.slot());
        first.post(syscall::CHANNEL_WAIT, args);
        let result = completed(&mut first, "passed deadline waiter");
        c.check("a full-queue poll returns TimedOut without parking")
            .equals(
                (result, scheduler::switch_ins(first.slot()) - switches),
                (Err(AxiomError::TimedOut), 1),
            );
        c.check("a channel with a message is ready to receive")
            .equals(wait(&mut reader, &[entry(*read, Ready::Receive)], 0), Ok(0));

        while clock::ticks() < 2 {
            scheduler::kernel_yield();
        }
        let args = wait_args(&mut first, &[send_ready], FOREVER - 1);
        first.post(syscall::CHANNEL_WAIT, args);
        blocked(&first);
        c.check("the last finite deadline stays finite and does not pass")
            .equals(
                scheduler::state(first.slot()),
                ThreadState::Blocked(Block::Message {
                    deadline: tick_of_deadline(FOREVER - 1),
                }),
            );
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
        let args = wait_args(&mut first, &[send_ready], deadline_in(3));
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

    fn eighth_entry(c: &mut Checks) {
        let (receive, send) = ipc::kernel_pair().expect("eighth channel");
        let (mut reader, grants) = client(&[(receive, Rights::READ)]);
        let [last] = grants.as_slice() else {
            panic!("one receiver")
        };
        let (mut sender, grants) = client(&[(send, Rights::WRITE)]);
        let [write] = grants.as_slice() else {
            panic!("one sender")
        };
        objects::close_kernel_handle(receive).expect("close kernel receiver");
        objects::close_kernel_handle(send).expect("close kernel sender");

        let mut entries = [entry(*last, Ready::Receive); MAX_WAIT];
        for slot in entries.iter_mut().take(MAX_WAIT - 1) {
            let (read, _) = reader.channel().expect("idle channel");
            *slot = entry(read, Ready::Receive);
        }
        let args = wait_args(&mut reader, &entries, FOREVER);
        reader.post(syscall::CHANNEL_WAIT, args);
        blocked(&reader);
        sender
            .send(*write, b"", &[])
            .expect("signal the eighth entry");
        c.check("a parked wait wakes for the eighth entry")
            .equals(completed(&mut reader, "eighth entry waiter"), Ok(7));
    }

    fn reused_waiter_slot(c: &mut Checks) {
        let (send, receive) = ipc::kernel_pair().expect("queue to fill");
        let (listen, signal) = ipc::kernel_pair().expect("unrelated queue");
        let (mut reader, grants) = client(&[(receive, Rights::READ), (signal, Rights::WRITE)]);
        let [read, signal_handle] = grants.as_slice() else {
            panic!("reader and signal handle")
        };
        let (mut doomed, grants) = client(&[(send, Rights::WRITE)]);
        let [write] = grants.as_slice() else {
            panic!("one writer")
        };
        for _ in 0..QUEUE_MESSAGES {
            doomed.send(*write, b"", &[]).expect("fill the queue");
        }
        let args = wait_args(&mut doomed, &[entry(*write, Ready::Send)], FOREVER);
        doomed.post(syscall::CHANNEL_WAIT, args);
        blocked(&doomed);

        let slot = doomed.slot();
        drop(doomed);
        let (mut fresh, grants) = client(&[(listen, Rights::READ)]);
        let [listen_handle] = grants.as_slice() else {
            panic!("one listener")
        };
        assert_eq!(fresh.slot(), slot, "replacement must reuse the parked slot");
        let args = wait_args(
            &mut fresh,
            &[entry(*listen_handle, Ready::Receive)],
            FOREVER,
        );
        fresh.post(syscall::CHANNEL_WAIT, args);
        blocked(&fresh);

        reader.receive(*read, 0, 0).expect("drain the old queue");
        scheduler::kernel_yield();
        c.check("draining the old queue cannot complete a reused slot's wait")
            .equals(
                (
                    fresh.is_done(),
                    matches!(
                        scheduler::state(slot),
                        ThreadState::Blocked(Block::Message { .. })
                    ),
                ),
                (false, true),
            );
        reader
            .send(*signal_handle, b"", &[])
            .expect("signal the new wait");
        c.check("the replacement still wakes for its own queue")
            .equals(completed(&mut fresh, "replacement waiter"), Ok(0));

        for endpoint in [send, receive, listen, signal] {
            objects::close_kernel_handle(endpoint).expect("close the kernel endpoint");
        }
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
