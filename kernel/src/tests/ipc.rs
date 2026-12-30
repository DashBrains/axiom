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
//!   closes (even before reading the reply) or dies, and its death wakes a
//!   blocked client with `PeerClosed`.
//! - **Leaks:** every count, channels included, returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use core::num::NonZeroU16;
use word_count::{Count, Counts, FILE_VERSION, Hello, HelloReply, HelloStatus, UNSUPPORTED};

use crate::ipc;
use crate::objects::{self, Object};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
/// Ticks a blocked receiver must stay off the CPU.
const QUIET_TICKS: u64 = 10;

/// The handles the proxy holds for the service case.
#[derive(Clone, Copy)]
struct Handles {
    root: Handle,
    console: Handle,
}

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
        let handles = Handles {
            root: handles[0],
            console: handles[1],
        };

        basics(&mut c, &mut p, handles.root);
        transfers(&mut c, &mut p, handles.root);
        exhaustion(&mut c, &mut p);
        service(&mut c, &mut p, handles);
    }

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

    // A full table: the message stays queued until there is room.
    p.send(a, b"full", &[(file, Rights::READ)]).expect("send");
    let mut fillers = Vec::new();
    while let Ok(handle) = p.duplicate(root, Rights::READ) {
        fillers.push(handle);
    }

    c.check("a receiver with a full handle table is refused")
        .equals(
            p.receive(b, 64, MAX_HANDLES).map(|_| ()),
            Err(AxiomError::OutOfMemory),
        );
    p.close(fillers.pop().expect("a filler")).expect("close");
    let (_, received) = p.receive(b, 64, MAX_HANDLES).expect("receive after");
    c.check("and receives it once there is room")
        .equals(received.len(), 1);
    p.close(received[0]).expect("close");

    // One free slot: `channel` needs two.
    let held = fillers.pop().expect("a filler");
    let before = channels();
    c.check("channel with one free handle slot fails")
        .equals(p.channel().map(|_| ()), Err(AxiomError::OutOfMemory));
    c.check("and creates nothing").equals(channels(), before);

    p.close(held).expect("close");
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
        while arena.live() < objects::OBJECT_CAPACITY - 1 {
            ids.push(arena.insert(Object::Heap).expect("filler"));
        }
        ids
    });

    let before = channels();
    let result = p.channel().map(|_| ());
    objects::with_objects(|arena, _| {
        for id in fillers {
            arena.release(id).expect("release a filler");
        }
    });

    c.check("channel with one free arena slot fails")
        .equals(result, Err(AxiomError::OutOfMemory));
    c.check("and leaves no endpoint").equals(channels(), before);
}

fn service(c: &mut Checks, p: &mut Proxy, handles: Handles) {
    let Handles { root, console } = handles;

    let start = |p: &mut Proxy| -> (Handle, Handle) {
        let (client, service) = p.channel().expect("channel");
        let program = p.open(root, "bin/wcd", READ).expect("open wcd");
        let child = p
            .spawn(program, &[(service, Rights::READ | Rights::WRITE)], b"")
            .expect("spawn wcd");
        p.close(program).expect("close");
        p.close(service).expect("close");
        let (mine, theirs) = p.channel().expect("client channel");
        let hello = Hello::new(FILE_VERSION);
        p.send(
            client,
            &hello.encode(),
            &[(theirs, Rights::READ | Rights::WRITE)],
        )
        .expect("send hello");
        p.close(theirs).expect("close");
        p.close(client).expect("close");
        let (reply, handles) = p.receive(mine, 64, 0).expect("hello reply");
        assert_eq!(
            HelloReply::decode(hello, &reply, handles.len())
                .expect("decode hello")
                .status,
            HelloStatus::Accepted.into(),
        );
        (mine, child)
    };

    let count = Count::header(NonZeroU16::new(2).expect("nonzero")).expect("request");
    let request = count.request_bytes();
    let (client, child) = start(p);
    let file = p
        .open(root, "disk/notes/todo.txt", READ | DUP)
        .expect("open");
    p.send(client, &request, &[(file, Rights::READ)])
        .expect("request");
    let reply = p.receive(client, 64, 0).expect("reply").0;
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

    p.send(client, &[3, 0, 9], &[]).expect("unknown operation");
    c.check("an unknown operation gets a correlated refusal")
        .equals(
            p.receive(client, 64, 0).map(|(reply, _)| reply),
            Ok([3, 0, 137, UNSUPPORTED].to_vec()),
        );

    p.close(client).expect("close client");
    c.check("the service ends cleanly when its client closes")
        .equals(p.wait(child), Ok(ExitStatus::Exited(0)));
    p.close(child).expect("close child");

    // The client is gone before the reply.
    let (client, child) = start(p);
    p.send(client, &request, &[(file, Rights::READ)])
        .expect("request");
    p.close(client).expect("close client");
    c.check("and when its client is gone before the reply")
        .equals(p.wait(child), Ok(ExitStatus::Exited(0)));
    p.close(child).expect("close child");

    // The client process dies (a crash holding the only client endpoint).
    let (client, child) = start(p);

    let crash = p.open(root, "bin/crash", READ).expect("open crash");
    let crasher = p
        .spawn(
            crash,
            &[
                (console, Rights::WRITE),
                (client, Rights::READ | Rights::WRITE),
            ],
            b"",
        )
        .expect("spawn crash");
    p.close(crash).expect("close");
    p.close(client).expect("close client");
    c.check("a client that faults is gone")
        .equals(p.wait(crasher), Ok(ExitStatus::Faulted(14)));
    p.close(crasher).expect("close");
    c.check("and the service ends cleanly")
        .equals(p.wait(child), Ok(ExitStatus::Exited(0)));
    p.close(child).expect("close child");

    // The service dies while its client waits: kill it from the kernel.
    let (client, child) = start(p);
    p.post(syscall::RECEIVE, Proxy::receive_args(client, 64, 0));
    wait_blocked(p.slot());
    process::close_in(p.process(), child).expect("kill the service");

    c.check("the service's death wakes its blocked client with PeerClosed")
        .equals(p.finish(), Err(AxiomError::PeerClosed));

    p.close(client).expect("close client");
    p.close(file).expect("close file");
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
