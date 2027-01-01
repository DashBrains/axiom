//! `test-ipc`: channels, from ring 3 through the syscall proxy, and
//! the first service (`/bin/wcd`).
//!
//! - **Basics:** a pair carries messages both ways, in order, up to the
//!   queue's limit (then `Busy`); empty messages count.
//! - **Refusals:** oversized payloads, too many handles, bad pointers,
//!   wrong kinds, and missing rights are refused, and nothing is queued.
//!   A message that does not fit the reader's buffers stays queued.
//! - **Transfers:** a file handle crosses with reduced rights and works;
//!   rights not held, handles without `DUPLICATE`, an endpoint sent into
//!   its own queue, and invalid handles are refused; a receiver with a full
//!   handle table keeps the message queued.
//! - **Exhaustion:** `channel` with one free handle slot, or one free arena
//!   slot, fails with nothing created.
//! - **Two processes:** a blocked receiver is not switched in until a
//!   message arrives; its peer's closing wakes it with `PeerClosed`;
//!   messages sent before the close are delivered first; an endpoint
//!   destroyed with queued handles releases them.
//! - **The service:** `wcd` answers a count request on a transferred file,
//!   answers a bad request with an error, ends cleanly when its client
//!   closes (even before reading the reply) or dies, and its death leaves
//!   the outcome of a committed call unknown.
//! - **Leaks:** every count, channels included, returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use core::num::NonZeroU16;
use word_count::{Count, Counts, FILE_VERSION, Hello, HelloReply, HelloStatus, UNSUPPORTED};

use super::msg::{current, moving};
use crate::ipc;
use crate::objects::{self, Object};
use crate::process::services::{self, Service};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
/// Ticks a blocked receiver must stay off the CPU.
const QUIET_TICKS: u64 = 10;
/// Handles of the service without a client: its connect endpoint, its address space,
/// and its wait set.
const IDLE_HANDLES: usize = 3;

fn channels() -> usize {
    objects::stats().live(ObjectKind::Channel)
}

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks::new("ipc");

    {
        let (mut p, handles) = Proxy::new(&[
            (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
            (boot.console, Rights::WRITE | Rights::DUPLICATE),
        ]);
        let root = handles[0];

        basics(&mut c, &mut p, root);
        transfers(&mut c, &mut p, root);
        exhaustion(&mut c, &mut p);
    }
    service(&mut c, boot);

    two_processes(&mut c, boot);

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    crate::filesystem::check().expect("consistent RAM tree");
    c.finish();
}

fn basics(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let before = channels();
    let (a, b) = p.channel().expect("channel");

    c.check("channel creates two endpoints")
        .equals(channels() - before, 2);

    p.send(a, b"hello", &[]).expect("send");
    c.check("a message reaches the other end")
        .equals(p.receive(b, 64, 0), Ok((b"hello".to_vec(), Vec::new())));

    p.send(b, b"world", &[]).expect("send back");
    c.check("and one comes back").equals(
        p.receive(a, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"world".to_vec()),
    );

    let messages = u8::try_from(QUEUE_MESSAGES).expect("a queue of fewer than 256 messages");
    for index in 0..messages {
        p.send(a, &[index; 3], &[]).expect("fill");
    }
    c.check("a full queue is Busy")
        .equals(p.send(a, b"x", &[]), Err(AxiomError::Busy));

    let order: Vec<u8> = (0..QUEUE_MESSAGES)
        .map(|_| p.receive(b, 64, 0).expect("receive").0[0])
        .collect();
    c.check("messages come out in the order they went in")
        .equals(order, (0..messages).collect::<Vec<_>>());

    p.send(a, b"", &[]).expect("empty");
    c.check("an empty message is a message")
        .equals(p.receive(b, 0, 0), Ok((Vec::new(), Vec::new())));

    // Refusals, none of which may queue anything.
    c.check("a payload over the limit is refused").equals(
        p.send(a, &[0; MAX_BYTES + 1], &[]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("too many handles are refused").equals(
        p.call(
            syscall::SEND,
            [raw(a), DATA, 1, DATA, MAX_HANDLES as u64 + 1],
        ),
        Err(AxiomError::InvalidArgument),
    );
    c.check("a payload outside the user window is refused")
        .equals(
            p.call(syscall::SEND, [raw(a), 0x1000, 8, 0, 0]),
            Err(AxiomError::InvalidArgument),
        );
    c.check("a receive buffer outside the user window is refused")
        .equals(
            p.call(
                syscall::RECEIVE,
                [raw(b), crate::arch::testing::KERNEL_TEST_ADDRESS, 8, 0, 0],
            ),
            Err(AxiomError::InvalidArgument),
        );
    c.check("send on a directory handle is WrongKind")
        .equals(p.send(root, b"x", &[]), Err(AxiomError::WrongKind));
    c.check("receive on a directory handle is WrongKind")
        .equals(
            p.receive(root, 8, 0).map(|_| ()),
            Err(AxiomError::WrongKind),
        );

    let read_only = p.duplicate(a, Rights::READ).expect("duplicate");
    c.check("send needs WRITE")
        .equals(p.send(read_only, b"x", &[]), Err(AxiomError::AccessDenied));

    let write_only = p.duplicate(b, Rights::WRITE).expect("duplicate");
    c.check("receive needs READ").equals(
        p.receive(write_only, 8, 0).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );

    p.close(read_only).expect("close");
    p.close(write_only).expect("close");
    p.send(a, b"first", &[]).expect("sentinel");
    c.check("the refused sends queued nothing").equals(
        p.receive(b, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"first".to_vec()),
    );

    p.send(a, &[7; 100], &[]).expect("send 100");
    c.check("a message larger than the buffer is refused")
        .equals(
            p.receive(b, 10, 0).map(|_| ()),
            Err(AxiomError::InvalidArgument),
        );
    c.check("and stays queued")
        .equals(p.receive(b, 100, 0).map(|(bytes, _)| bytes.len()), Ok(100));

    p.close(a).expect("close a");
    p.close(b).expect("close b");
    c.check("closing both ends destroys the channel")
        .equals(channels(), before);
}

fn transfers(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let (a, b) = p.channel().expect("channel");
    let file = p.open(root, "disk/hello.txt", READ | DUP).expect("open");
    p.send(a, b"file", &[(file, Rights::READ)])
        .expect("send file");

    c.check("a message with more handles than the reader's slots stays queued")
        .equals(
            p.receive(b, 64, 0).map(|_| ()),
            Err(AxiomError::InvalidArgument),
        );

    let (bytes, received) = p.receive(b, 64, MAX_HANDLES).expect("receive file");
    c.check("one handle arrives")
        .equals((bytes, received.len()), (b"file".to_vec(), 1));

    let copy = received[0];
    c.check("the transferred file reads").equals(
        p.read_file(copy, DATA, 64),
        Ok(b"hello from the data disk\n".to_vec()),
    );
    c.check("with only the rights it was sent with").equals(
        p.duplicate(copy, Rights::READ).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );
    c.check("rights the sender does not hold are refused")
        .equals(
            p.send(a, b"", &[(file, Rights::READ | Rights::WRITE)]),
            Err(AxiomError::AccessDenied),
        );
    c.check("a handle without DUPLICATE cannot be sent").equals(
        p.send(a, b"", &[(copy, Rights::READ)]),
        Err(AxiomError::AccessDenied),
    );
    c.check("an endpoint cannot be sent into its own queue")
        .equals(
            p.send(a, b"", &[(b, Rights::READ)]),
            Err(AxiomError::InvalidArgument),
        );
    c.check("an invalid handle is refused").equals(
        p.send(
            a,
            b"",
            &[
                (file, Rights::READ),
                (Handle::from_raw(0xdead_0007), Rights::READ),
            ],
        ),
        Err(AxiomError::InvalidHandle),
    );

    let files = objects::stats().live(ObjectKind::File);
    p.send(a, b"after", &[]).expect("sentinel");
    c.check("the refused transfers queued nothing").equals(
        p.receive(b, 64, MAX_HANDLES),
        Ok((b"after".to_vec(), Vec::new())),
    );
    p.close(copy).expect("close copy");

    // A two-handle message must stay queued if only one slot is available.
    let offered = p
        .duplicate(file, Rights::READ | Rights::DUPLICATE)
        .expect("second source");
    p.send(a, b"full", &[(file, Rights::READ), (offered, Rights::READ)])
        .expect("send");
    p.close(offered).expect("close source");
    crate::process::refuse_handle_growth(p.process(), true);
    let mut fillers = Vec::new();
    while let Ok(handle) = p.duplicate(root, Rights::READ) {
        fillers.push(handle);
    }

    p.close(fillers.pop().expect("a filler")).expect("close");
    let occupied = super::service_ipc::handle_count(p.process());
    let refused = p.receive(b, 64, MAX_HANDLES);
    c.check("two incoming handles are refused with one slot free")
        .equals(
            (refused, super::service_ipc::handle_count(p.process())),
            (Err(AxiomError::OutOfMemory), occupied),
        );

    let before = channels();
    c.check("channel with one free handle slot fails")
        .equals(p.channel().map(|_| ()), Err(AxiomError::OutOfMemory));
    c.check("and creates nothing").equals(channels(), before);

    p.close(fillers.pop().expect("a filler")).expect("close");
    let (bytes, received) = p.receive(b, 64, MAX_HANDLES).expect("receive after");
    c.check("and receives it once there is room")
        .equals((bytes, received.len()), (b"full".to_vec(), 2));
    for incoming in received {
        p.close(incoming).expect("close");
    }
    for filler in fillers {
        p.close(filler).expect("close");
    }
    p.close(file).expect("close file");
    c.check("no file object is left behind")
        .equals(objects::stats().live(ObjectKind::File), files - 1);

    p.close(a).expect("close");
    p.close(b).expect("close");
}

fn exhaustion(c: &mut Checks, p: &mut Proxy) {
    // Fill the arena but one slot.
    let fillers: Vec<_> = objects::with_objects(|arena, _| {
        let mut ids = Vec::new();
        arena.refuse_growth(true);
        while arena.has_free_slots(2) {
            ids.push(arena.insert(Object::Heap).expect("filler"));
        }
        ids
    });

    let before = channels();
    let result = p.channel().map(|_| ());
    objects::with_objects(|arena, _| {
        arena.refuse_growth(false);
        for id in fillers {
            arena.release(id).expect("release a filler");
        }
    });

    c.check("channel with one free arena slot fails")
        .equals(result, Err(AxiomError::OutOfMemory));
    c.check("and leaves no endpoint").equals(channels(), before);
}

fn service(c: &mut Checks, boot: &objects::BootHandles) {
    services::start(Service::Counting).expect("start wcd");
    let entry = services::connect(Service::Counting).expect("connect endpoint");
    let rights = Rights::READ | Rights::TRANSFER;
    let (mut p, grants) = current(&[(entry, Rights::WRITE), (boot.root, rights)]);
    let (entry, root) = (grants[0], grants[1]);
    let hello = Hello::new(FILE_VERSION);
    let connect = |p: &mut Proxy, entry: Handle| {
        let (mine, far) = p.service_channel().expect("client channel");
        p.send_native(
            entry,
            &hello.encode(),
            &[moving(far, Rights::READ | Rights::WRITE)],
        )
        .expect("move the service end");
        let reply = p.wait_native(mine, 500).expect("HELLO reply");
        assert_eq!(
            HelloReply::decode(hello, &reply, 0)
                .expect("decode hello")
                .status,
            HelloStatus::Accepted.into(),
        );
        mine
    };

    let count = Count::header(NonZeroU16::new(2).expect("nonzero")).expect("request");
    let request = count.request_bytes();
    let client = connect(&mut p, entry);
    let file = p
        .open(root, "disk/notes/todo.txt", u64::from(rights.bits()))
        .expect("open");
    p.start_service_call(client, (&request, &[moving(file, Rights::READ)], 500));
    let reply = p.finish_service_call().expect("reply");
    c.check("the service counts a transferred file").equals(
        (reply.len(), Counts::decode(count, &reply, 0)),
        (
            Counts::SIZE,
            Ok(Ok(Counts {
                lines: 1,
                words: 3,
                bytes: 13,
            })),
        ),
    );
    p.start_service_call(client, (&[3, 0, 9], &[], 500));
    c.check("an unknown operation gets a correlated refusal")
        .equals(
            p.finish_service_call(),
            Ok([3, 0, 137, UNSUPPORTED].to_vec()),
        );

    let owner = services::process(Service::Counting).expect("service process");
    p.close(client).expect("close client");
    super::service_ipc::await_handle_count(owner, IDLE_HANDLES);
    c.check("the service releases its connection when the client closes")
        .equals(super::service_ipc::handle_count(owner), IDLE_HANDLES);

    let leaving = connect(&mut p, entry);
    let file = p
        .open(root, "disk/notes/todo.txt", u64::from(rights.bits()))
        .expect("open");
    p.send_native(leaving, &request, &[moving(file, Rights::READ)])
        .expect("request");
    p.close(leaving).expect("close before taking reply");
    super::service_ipc::await_handle_count(owner, IDLE_HANDLES);
    c.check("the service releases the request when the client leaves early")
        .equals(super::service_ipc::handle_count(owner), IDLE_HANDLES);

    let (mut faulting, handles) = current(&[(
        services::connect(Service::Counting).expect("entry"),
        Rights::WRITE,
    )]);
    let _client = connect(&mut faulting, handles[0]);
    faulting.write_after(1);
    faulting.post(syscall::YIELD, [0; 5]);
    c.check("a client that faults is gone").equals(
        faulting.end().status(),
        abi::process::ExitStatus::Faulted(14),
    );
    drop(faulting);
    super::service_ipc::await_handle_count(owner, IDLE_HANDLES);
    c.check("the service releases a faulted client's connection")
        .equals(super::service_ipc::handle_count(owner), IDLE_HANDLES);

    let client = connect(&mut p, entry);
    c.check("service death ends a committed request with OutcomeUnknown")
        .equals(
            super::service_ipc::stop::call(&mut p, Service::Counting, (client, &request)),
            Err(AxiomError::OutcomeUnknown),
        );
    p.close(client).expect("close client");
}

/// Waits until the thread in `slot` blocks on a channel.
fn wait_blocked(slot: usize) {
    let deadline = clock::ticks() + 500;
    while !matches!(
        scheduler::state(slot),
        ThreadState::Blocked(Block::Message { .. })
    ) {
        assert!(clock::ticks() < deadline, "the receiver never blocked");
        scheduler::kernel_yield();
    }
}

fn two_processes(c: &mut Checks, boot: &objects::BootHandles) {
    let pair = || {
        let (a, b) = ipc::kernel_pair().expect("kernel pair");
        let rights = Rights::READ | Rights::WRITE;
        let (p1, h1) = Proxy::new(&[(a, rights), (boot.root, Rights::READ | Rights::DUPLICATE)]);
        let (p2, h2) = Proxy::new(&[(b, rights)]);
        objects::close_kernel_handle(a).expect("close");
        objects::close_kernel_handle(b).expect("close");
        (p1, h1, p2, h2[0])
    };

    let (mut p1, h1, mut p2, b) = pair();
    let a = h1[0];
    p1.post(syscall::RECEIVE, Proxy::receive_args(a, 64, 0));
    wait_blocked(p1.slot());

    let before = scheduler::switch_ins(p1.slot());
    let end = clock::ticks() + QUIET_TICKS;
    while clock::ticks() < end {
        scheduler::kernel_yield();
    }
    c.check("a blocked receiver stays off the CPU")
        .equals(scheduler::switch_ins(p1.slot()) - before, 0);

    p2.send(b, b"wake", &[]).expect("send");
    let value = p1.finish().expect("receive");
    c.check("until a message arrives from another process")
        .equals(p1.received(value).0, b"wake".to_vec());

    p1.post(syscall::RECEIVE, Proxy::receive_args(a, 64, 0));
    wait_blocked(p1.slot());
    p2.close(b).expect("close peer");
    c.check("its peer's closing wakes it with PeerClosed")
        .equals(p1.finish(), Err(AxiomError::PeerClosed));
    c.check("and sending to the closed peer is PeerClosed")
        .equals(p1.send(a, b"late", &[]), Err(AxiomError::PeerClosed));
    drop((p1, p2));

    let (mut p1, h1, mut p2, b) = pair();
    let a = h1[0];
    p2.send(b, b"one", &[]).expect("send");
    p2.send(b, b"two", &[]).expect("send");
    drop(p2);

    let got: Vec<_> = (0..3)
        .map(|_| p1.receive(a, 64, 0).map(|(bytes, _)| bytes))
        .collect();
    c.check("messages sent before the peer died are still delivered, then PeerClosed")
        .equals(
            got,
            alloc::vec![
                Ok(b"one".to_vec()),
                Ok(b"two".to_vec()),
                Err(AxiomError::PeerClosed)
            ],
        );
    drop(p1);

    let (mut p1, h1, p2, _) = pair();
    let (a, root) = (h1[0], h1[1]);
    let files = objects::stats().live(ObjectKind::File);
    let file = p1.open(root, "bin/hello", READ | DUP).expect("open");
    p1.send(a, b"carry", &[(file, Rights::READ)]).expect("send");
    p1.close(file).expect("close");
    c.check("a queued handle keeps its object alive")
        .equals(objects::stats().live(ObjectKind::File), files + 1);

    drop(p2);
    c.check("until its endpoint is destroyed undelivered")
        .equals(objects::stats().live(ObjectKind::File), files);
    drop(p1);
}

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}
