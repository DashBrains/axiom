//! `test-ipc`: channels (M17), from ring 3 through the syscall proxy, and
//! the first service (`/bin/wcd`).
//!
//! - **Basics:** a pair carries messages both ways, in order, up to the
//!   queue's limit (then `Busy`); empty messages count.
//! - **Refusals:** oversized payloads, too many handles, bad pointers,
//!   wrong kinds, and missing rights are refused, and nothing is queued.
//!   A message that does not fit the reader's buffers stays queued.
//! - **Transfers:** a file handle crosses with reduced rights and works;
//!   rights not held, handles without `DUPLICATE`, an endpoint sent into
//!   its own queue (M18), and invalid handles are refused; a receiver with a full handle table keeps the
//!   message queued.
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

use abi::channel::{MAX_BYTES, MAX_HANDLES, QUEUE_MESSAGES};
use abi::process::ExitStatus;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use core::fmt::Debug;

use crate::console::println;
use crate::ipc;
use crate::objects::{self, Object};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
/// Ticks a blocked receiver must stay off the CPU.
const QUIET_TICKS: u64 = 10;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("ipc: {name} ok");
    }
}

fn channels() -> usize {
    objects::stats().live(ObjectKind::Channel)
}

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks { passed: 0 };
    {
        let (mut p, handles) = Proxy::new(&[
            (boot.root, Rights::READ | Rights::WRITE | Rights::DUPLICATE),
            (boot.console, Rights::WRITE | Rights::DUPLICATE),
        ]);
        let (root, console) = (handles[0], handles[1]);
        basics(&mut c, &mut p, root);
        transfers(&mut c, &mut p, root);
        exhaustion(&mut c, &mut p, root);
        service(&mut c, &mut p, root, console);
    }
    two_processes(&mut c, boot);
    c.expect("every count is back at its baseline", counts(), baseline);
    crate::filesystem::check().expect("consistent RAM tree");
    println!("test ipc: {} checks passed", c.passed);
}

fn basics(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let before = channels();
    let (a, b) = p.channel().expect("channel");
    c.expect("channel creates two endpoints", channels() - before, 2);
    p.send(a, b"hello", &[]).expect("send");
    c.expect(
        "a message reaches the other end",
        p.receive(b, 64, 0),
        Ok((b"hello".to_vec(), Vec::new())),
    );
    p.send(b, b"world", &[]).expect("send back");
    c.expect(
        "and one comes back",
        p.receive(a, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"world".to_vec()),
    );
    for index in 0..QUEUE_MESSAGES {
        p.send(a, &[index as u8; 3], &[]).expect("fill");
    }
    c.expect(
        "a full queue is Busy",
        p.send(a, b"x", &[]),
        Err(AxiomError::Busy),
    );
    let order: Vec<u8> = (0..QUEUE_MESSAGES)
        .map(|_| p.receive(b, 64, 0).expect("receive").0[0])
        .collect();
    c.expect(
        "messages come out in the order they went in",
        order,
        (0..QUEUE_MESSAGES as u8).collect::<Vec<_>>(),
    );
    p.send(a, b"", &[]).expect("empty");
    c.expect(
        "an empty message is a message",
        p.receive(b, 0, 0),
        Ok((Vec::new(), Vec::new())),
    );

    // Refusals, none of which may queue anything.
    c.expect(
        "a payload over the limit is refused",
        p.send(a, &[0; MAX_BYTES + 1], &[]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "too many handles are refused",
        p.call(
            syscall::SEND,
            [raw(a), DATA, 1, DATA, MAX_HANDLES as u64 + 1],
        ),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "a payload outside the user window is refused",
        p.call(syscall::SEND, [raw(a), 0x1000, 8, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "a receive buffer outside the user window is refused",
        p.call(syscall::RECEIVE, [raw(b), 0xffff_8000_0000_0000, 8, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "send on a directory handle is WrongKind",
        p.send(root, b"x", &[]),
        Err(AxiomError::WrongKind),
    );
    c.expect(
        "receive on a directory handle is WrongKind",
        p.receive(root, 8, 0).map(|_| ()),
        Err(AxiomError::WrongKind),
    );
    let read_only = p.duplicate(a, Rights::READ).expect("duplicate");
    c.expect(
        "send needs WRITE",
        p.send(read_only, b"x", &[]),
        Err(AxiomError::AccessDenied),
    );
    let write_only = p.duplicate(b, Rights::WRITE).expect("duplicate");
    c.expect(
        "receive needs READ",
        p.receive(write_only, 8, 0).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );
    p.close(read_only).expect("close");
    p.close(write_only).expect("close");
    p.send(a, b"first", &[]).expect("sentinel");
    c.expect(
        "the refused sends queued nothing",
        p.receive(b, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"first".to_vec()),
    );
    p.send(a, &[7; 100], &[]).expect("send 100");
    c.expect(
        "a message larger than the buffer is refused",
        p.receive(b, 10, 0).map(|_| ()),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "and stays queued",
        p.receive(b, 100, 0).map(|(bytes, _)| bytes.len()),
        Ok(100),
    );
    p.close(a).expect("close a");
    p.close(b).expect("close b");
    c.expect("closing both ends destroys the channel", channels(), before);
}

fn transfers(c: &mut Checks, p: &mut Proxy, root: Handle) {
    let (a, b) = p.channel().expect("channel");
    let file = p.open(root, "disk/hello.txt", READ | DUP).expect("open");
    p.send(a, b"file", &[(file, Rights::READ)])
        .expect("send file");
    c.expect(
        "a message with more handles than the reader's slots stays queued",
        p.receive(b, 64, 0).map(|_| ()),
        Err(AxiomError::InvalidArgument),
    );
    let (bytes, received) = p.receive(b, 64, MAX_HANDLES).expect("receive file");
    c.expect(
        "one handle arrives",
        (bytes, received.len()),
        (b"file".to_vec(), 1),
    );
    let copy = received[0];
    c.expect(
        "the transferred file reads",
        p.read_file(copy, DATA, 64),
        Ok(b"hello from the data disk\n".to_vec()),
    );
    c.expect(
        "with only the rights it was sent with",
        p.duplicate(copy, Rights::READ).map(|_| ()),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "rights the sender does not hold are refused",
        p.send(a, b"", &[(file, Rights::READ | Rights::WRITE)]),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "a handle without DUPLICATE cannot be sent",
        p.send(a, b"", &[(copy, Rights::READ)]),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "an endpoint cannot be sent into its own queue",
        p.send(a, b"", &[(b, Rights::READ)]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "an invalid handle is refused",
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
    c.expect(
        "the refused transfers queued nothing",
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
    c.expect(
        "a receiver with a full handle table is refused",
        p.receive(b, 64, MAX_HANDLES).map(|_| ()),
        Err(AxiomError::OutOfMemory),
    );
    p.close(fillers.pop().expect("a filler")).expect("close");
    let (_, received) = p.receive(b, 64, MAX_HANDLES).expect("receive after");
    c.expect("and receives it once there is room", received.len(), 1);
    p.close(received[0]).expect("close");
    // One free slot: `channel` needs two.
    let held = fillers.pop().expect("a filler");
    let before = channels();
    c.expect(
        "channel with one free handle slot fails",
        p.channel().map(|_| ()),
        Err(AxiomError::OutOfMemory),
    );
    c.expect("and creates nothing", channels(), before);
    p.close(held).expect("close");
    for filler in fillers {
        p.close(filler).expect("close");
    }
    p.close(file).expect("close file");
    c.expect(
        "no file object is left behind",
        objects::stats().live(ObjectKind::File),
        files - 1,
    );
    p.close(a).expect("close");
    p.close(b).expect("close");
}

fn exhaustion(c: &mut Checks, p: &mut Proxy, _root: Handle) {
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
            let _ = arena.release(id);
        }
    });
    c.expect(
        "channel with one free arena slot fails",
        result,
        Err(AxiomError::OutOfMemory),
    );
    c.expect("and leaves no endpoint", channels(), before);
}

fn service(c: &mut Checks, p: &mut Proxy, root: Handle, console: Handle) {
    let start = |p: &mut Proxy| -> (Handle, Handle) {
        let (client, service) = p.channel().expect("channel");
        let program = p.open(root, "bin/wcd", READ).expect("open wcd");
        let child = p
            .spawn(program, &[(service, Rights::READ | Rights::WRITE)], b"")
            .expect("spawn wcd");
        p.close(program).expect("close");
        p.close(service).expect("close");
        (client, child)
    };
    let (client, child) = start(p);
    let file = p
        .open(root, "disk/notes/todo.txt", READ | DUP)
        .expect("open");
    p.send(client, &[1, 1], &[(file, Rights::READ)])
        .expect("request");
    let reply = p.receive(client, 64, 0).expect("reply").0;
    let mut counts = [0u64; 3];
    let (words, _) = reply[2..].as_chunks::<8>();
    for (value, &word) in counts.iter_mut().zip(words.iter()) {
        *value = u64::from_le_bytes(word);
    }
    c.expect(
        "the service counts a transferred file",
        (reply.len(), reply[0], reply[1], counts),
        (26, 1, 0, [1, 3, 13]),
    );
    p.send(client, &[1, 9], &[]).expect("bad request");
    c.expect(
        "a bad request gets an error reply",
        p.receive(client, 64, 0).map(|(reply, _)| reply[1]),
        Ok(AxiomError::InvalidArgument.code() as u8),
    );
    p.close(client).expect("close client");
    c.expect(
        "the service ends cleanly when its client closes",
        p.wait(child),
        Ok(ExitStatus::Exited(0)),
    );
    p.close(child).expect("close child");

    // The client is gone before the reply.
    let (client, child) = start(p);
    p.send(client, &[1, 1], &[(file, Rights::READ)])
        .expect("request");
    p.close(client).expect("close client");
    c.expect(
        "and when its client is gone before the reply",
        p.wait(child),
        Ok(ExitStatus::Exited(0)),
    );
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
    c.expect(
        "a client that faults is gone",
        p.wait(crasher),
        Ok(ExitStatus::Faulted(14)),
    );
    p.close(crasher).expect("close");
    c.expect(
        "and the service ends cleanly",
        p.wait(child),
        Ok(ExitStatus::Exited(0)),
    );
    p.close(child).expect("close child");

    // The service dies while its client waits: kill it from the kernel.
    let (client, child) = start(p);
    p.post(syscall::RECEIVE, Proxy::receive_args(client, 64, 0));
    wait_blocked(p.slot());
    process::close_in(p.process(), child).expect("kill the service");
    c.expect(
        "the service's death wakes its blocked client with PeerClosed",
        p.finish(),
        Err(AxiomError::PeerClosed),
    );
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
    c.expect(
        "a blocked receiver stays off the CPU",
        scheduler::switch_ins(p1.slot()) - before,
        0,
    );
    p2.send(b, b"wake", &[]).expect("send");
    let value = p1.finish().expect("receive");
    c.expect(
        "until a message arrives from another process",
        p1.received(value).0,
        b"wake".to_vec(),
    );
    p1.post(syscall::RECEIVE, Proxy::receive_args(a, 64, 0));
    wait_blocked(p1.slot());
    p2.close(b).expect("close peer");
    c.expect(
        "its peer's closing wakes it with PeerClosed",
        p1.finish(),
        Err(AxiomError::PeerClosed),
    );
    c.expect(
        "and sending to the closed peer is PeerClosed",
        p1.send(a, b"late", &[]),
        Err(AxiomError::PeerClosed),
    );
    drop((p1, p2));

    let (mut p1, h1, mut p2, b) = pair();
    let a = h1[0];
    p2.send(b, b"one", &[]).expect("send");
    p2.send(b, b"two", &[]).expect("send");
    drop(p2);
    let got: Vec<_> = (0..3)
        .map(|_| p1.receive(a, 64, 0).map(|(bytes, _)| bytes))
        .collect();
    c.expect(
        "messages sent before the peer died are still delivered, then PeerClosed",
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
    c.expect(
        "a queued handle keeps its object alive",
        objects::stats().live(ObjectKind::File),
        files + 1,
    );
    drop(p2);
    c.expect(
        "until its endpoint is destroyed undelivered",
        objects::stats().live(ObjectKind::File),
        files,
    );
    drop(p1);
}

fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}
