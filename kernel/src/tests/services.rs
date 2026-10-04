//! `test-services`: waiting on several channels, endpoint transfer, and the
//! boot service (M18), from ring 3 through syscall proxies.
//!
//! - **`wait_any`:** returns the first endpoint with a message or without a
//!   peer, takes nothing, polls with a zero timeout, times out, refuses bad
//!   sets before blocking, keeps a blocked waiter off the CPU until another
//!   process sends, and wakes on a peer's death.
//! - **Endpoints in messages:** an endpoint crosses with the rights sent and
//!   works; it cannot enter its own queue, an endpoint holding endpoints
//!   cannot travel, and nothing that carries endpoints enters the queue of
//!   an endpoint in transit. The cycle those rules forbid is refused, the
//!   allowed structures are destroyed once no handle reaches them, and a
//!   release chain one level deep frees everything.
//! - **The boot service:** two clients connected at once are served; a
//!   client killed mid-request, or one that stops reading (disconnected),
//!   does not stall the others; a connection past the limit is refused;
//!   `wc`, started as `usermode` starts programs, reaches the service with
//!   no thread left to start one of its own; stopping the service wakes its
//!   blocked clients with `PeerClosed`.
//! - **Leaks:** every count returns to its baseline.

use abi::channel::{FOREVER, MAX_WAIT};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use core::fmt::Debug;

use crate::arch::ring3::UserReturn;
use crate::console::{self, println};
use crate::ipc;
use crate::objects;
use crate::process::services::Service;
use crate::process::{self, loader, services, usermode};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
const RW: Rights = Rights::READ.union(Rights::WRITE);
const RWD: Rights = RW.union(Rights::DUPLICATE);
const QUIET_TICKS: u64 = 10;
/// The service's connection limit (`wcd::MAX_CLIENTS`).
const MAX_CLIENTS: usize = MAX_WAIT - 1;

struct Checks {
    passed: u32,
}

impl Checks {
    fn expect<T: Debug + PartialEq>(&mut self, name: &str, got: T, want: T) {
        assert_eq!(got, want, "{name}");
        self.passed += 1;
        println!("services: {name} ok");
    }
}

fn channels() -> usize {
    objects::stats().live(ObjectKind::Channel)
}

fn wait_blocked(slot: usize) {
    let deadline = clock::ticks() + 500;
    while !matches!(
        scheduler::state(slot),
        ThreadState::Blocked(Block::Message { .. })
    ) {
        assert!(clock::ticks() < deadline, "never blocked");
        scheduler::kernel_yield();
    }
}

pub fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks { passed: 0 };
    wait_any(&mut c, boot);
    transfers(&mut c, boot);
    c.expect(
        "the boot service starts",
        services::start(Service::Counting).map_err(|_| ()),
        Ok(true),
    );
    service(&mut c, boot);
    c.expect("every count is back at its baseline", counts(), baseline);
    crate::filesystem::check().expect("consistent RAM tree");
    println!("test services: {} checks passed", c.passed);
}

fn wait_any(c: &mut Checks, boot: &objects::BootHandles) {
    let (mut p, handles) = Proxy::new(&[(boot.root, RWD)]);
    let root = handles[0];
    let (a1, b1) = p.channel().expect("channel");
    let (a2, b2) = p.channel().expect("channel");
    let (a3, b3) = p.channel().expect("channel");
    p.send(a2, b"two", &[]).expect("send");
    c.expect(
        "wait_any returns the endpoint with a message",
        p.wait_any(&[b1, b2, b3], FOREVER),
        Ok(1),
    );
    p.close(a3).expect("close");
    c.expect(
        "an endpoint whose peer is gone is ready too",
        p.wait_any(&[b1, b3], FOREVER),
        Ok(1),
    );
    c.expect(
        "waiting takes nothing from the queue",
        p.receive(b2, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"two".to_vec()),
    );
    c.expect(
        "a zero timeout polls",
        p.wait_any(&[b1, b2], 0),
        Err(AxiomError::TimedOut),
    );
    let start = clock::ticks();
    c.expect(
        "a timeout passes",
        p.wait_any(&[b1, b2], 5),
        Err(AxiomError::TimedOut),
    );
    c.expect(
        "after at least its ticks",
        clock::ticks() - start >= 5,
        true,
    );
    c.expect(
        "an empty set is refused",
        p.call(syscall::WAIT_ANY, [DATA, 0, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "so is a set over the limit",
        p.call(syscall::WAIT_ANY, [DATA, MAX_WAIT as u64 + 1, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "and one outside the user window",
        p.call(syscall::WAIT_ANY, [0x1000, 1, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.expect(
        "a directory in the set is WrongKind",
        p.wait_any(&[b1, root], FOREVER),
        Err(AxiomError::WrongKind),
    );
    let write_only = p.duplicate(b1, Rights::WRITE).expect("duplicate");
    c.expect(
        "an endpoint without READ is refused",
        p.wait_any(&[b1, write_only], FOREVER),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "a stale handle is refused",
        p.wait_any(&[a3], FOREVER),
        Err(AxiomError::InvalidHandle),
    );
    for handle in [write_only, a1, b1, a2, b2, b3] {
        p.close(handle).expect("close");
    }
    drop(p);

    // Two processes: the waiter's endpoints' peers are in another process.
    let mut ends = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..3 {
        let (a, b) = ipc::kernel_pair().expect("pair");
        ends.push(a);
        peers.push(b);
    }
    let grants: Vec<_> = ends.iter().map(|&end| (end, RW)).collect();
    let (mut p1, h1) = Proxy::new(&grants);
    let grants: Vec<_> = peers.iter().map(|&end| (end, RW)).collect();
    let (mut p2, h2) = Proxy::new(&grants);
    for handle in ends.into_iter().chain(peers) {
        objects::close_kernel_handle(handle).expect("close");
    }
    let args = p1.wait_any_args(&h1, FOREVER);
    p1.post(syscall::WAIT_ANY, args);
    wait_blocked(p1.slot());
    let before = scheduler::switch_ins(p1.slot());
    let end = clock::ticks() + QUIET_TICKS;
    while clock::ticks() < end {
        scheduler::kernel_yield();
    }
    c.expect(
        "a blocked waiter stays off the CPU",
        scheduler::switch_ins(p1.slot()) - before,
        0,
    );
    p2.send(h2[2], b"third", &[]).expect("send");
    c.expect(
        "until another process sends on one of its endpoints",
        p1.finish(),
        Ok(2),
    );
    p1.receive(h1[2], 64, 0).expect("drain");
    let args = p1.wait_any_args(&h1[..2], FOREVER);
    p1.post(syscall::WAIT_ANY, args);
    wait_blocked(p1.slot());
    p2.close(h2[1]).expect("close peer");
    c.expect("a peer's death wakes it", p1.finish(), Ok(1));
    drop((p1, p2));
}

fn transfers(c: &mut Checks, boot: &objects::BootHandles) {
    let before = channels();
    let (mut p, handles) = Proxy::new(&[(boot.root, RWD)]);
    let root = handles[0];
    let (a, b) = p.channel().expect("channel");
    let (cc, d) = p.channel().expect("channel");
    p.send(a, b"take d", &[(d, RW)]).expect("send an endpoint");
    let (_, received) = p.receive(b, 64, 4).expect("receive it");
    let d2 = received[0];
    p.send(cc, b"through d", &[]).expect("send on c");
    c.expect(
        "a received endpoint works",
        p.receive(d2, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"through d".to_vec()),
    );
    c.expect(
        "with only the rights sent",
        p.send(a, b"", &[(d2, Rights::READ)]),
        Err(AxiomError::AccessDenied),
    );
    c.expect(
        "an endpoint cannot enter its own queue",
        p.send(a, b"", &[(b, RW)]),
        Err(AxiomError::InvalidArgument),
    );
    // d sits in b's queue: b holds an endpoint, d is in transit.
    p.send(a, b"d again", &[(d, RW)]).expect("send d");
    let (e, f) = p.channel().expect("channel");
    c.expect(
        "an endpoint holding endpoints cannot travel",
        p.send(e, b"", &[(b, RW)]),
        Err(AxiomError::Busy),
    );
    c.expect(
        "nothing carrying endpoints enters the queue of one in transit",
        p.send(cc, b"", &[(f, RW)]),
        Err(AxiomError::Busy),
    );
    c.expect("plain messages still do", p.send(cc, b"plain", &[]), Ok(()));
    // The cycle the rules exist for: d in b's queue, and b in d's.
    c.expect(
        "the cycle they forbid is refused",
        p.send(cc, b"", &[(b, RW)]),
        Err(AxiomError::Busy),
    );
    // An allowed structure: d in b's queue, a in f's queue; then no handle
    // reaches any of them.
    p.send(e, b"a", &[(a, RW)]).expect("send a");
    for handle in [a, b, cc, d, d2, e, f] {
        p.close(handle).expect("close");
    }
    c.expect(
        "endpoints no handle reaches are destroyed",
        channels(),
        before,
    );

    // The counts that the rules read come back down.
    let (g, h) = p.channel().expect("channel");
    let (i, j) = p.channel().expect("channel");
    let (k, l) = p.channel().expect("channel");
    p.send(g, b"j", &[(j, RW)]).expect("j into h");
    let (_, got) = p.receive(h, 64, 4).expect("receive j");
    p.close(got[0]).expect("close");
    c.expect(
        "once its endpoint is received, an endpoint travels again",
        p.send(k, b"h", &[(h, RW)]),
        Ok(()),
    );
    let (_, got) = p.receive(l, 64, 4).expect("receive h");
    p.close(got[0]).expect("close");
    c.expect(
        "and one received out of a queue takes endpoints again",
        p.send(g, b"i", &[(i, RW)]),
        Ok(()),
    );
    let (_, got) = p.receive(h, 64, 4).expect("receive i");
    p.close(got[0]).expect("close");
    let (m, n) = p.channel().expect("channel");
    p.send(m, b"i", &[(i, RW)]).expect("i into n");
    p.close(m).expect("close");
    p.close(n)
        .expect("close: n is destroyed with i in its queue");
    c.expect(
        "an endpoint drained from a destroyed queue takes endpoints again",
        p.send(j, b"k", &[(k, RW)]),
        Ok(()),
    );
    for handle in [g, h, i, j, k, l] {
        p.close(handle).expect("close");
    }
    c.expect("and every one of them is destroyed", channels(), before);

    // A release chain one level deep: a file in w's queue, w in v's queue,
    // v held only by the process.
    let files = objects::stats().live(ObjectKind::File);
    let (v_send, v) = p.channel().expect("channel");
    let (w_send, w) = p.channel().expect("channel");
    let file = p.open(root, "bin/hello", READ | DUP).expect("open");
    p.send(w_send, b"file", &[(file, Rights::READ)])
        .expect("file into w");
    p.send(v_send, b"w", &[(w, RW)]).expect("w into v");
    for handle in [file, w, w_send, v_send] {
        p.close(handle).expect("close");
    }
    c.expect(
        "a queued file stays alive two levels down",
        objects::stats().live(ObjectKind::File),
        files + 1,
    );
    let _ = v;
    drop(p);
    c.expect(
        "until the process holding the outer endpoint is destroyed",
        (objects::stats().live(ObjectKind::File), channels()),
        (files, before),
    );
}

/// A client: a proxy holding the root and the connect endpoint.
fn client(boot: &objects::BootHandles, connect: Handle) -> (Proxy, Handle, Handle) {
    let (p, handles) = Proxy::new(&[(boot.root, RWD), (connect, Rights::WRITE)]);
    (p, handles[0], handles[1])
}

/// Connects `p` through `connect`; returns its end of the new channel.
fn connected(p: &mut Proxy, connect: Handle) -> Result<Handle, AxiomError> {
    let (mine, theirs) = p.channel()?;
    let sent = p.send(connect, &[1, 2], &[(theirs, RW)]);
    p.close(theirs)?;
    sent.map(|()| mine)
}

/// A count request for `path`; the reply's counts, or its error status.
fn count(p: &mut Proxy, root: Handle, channel: Handle, path: &str) -> Result<[u64; 3], u8> {
    let file = p.open(root, path, READ | DUP).expect("open");
    p.send(channel, &[1, 1], &[(file, Rights::READ)])
        .expect("request");
    p.close(file).expect("close");
    let reply = p.receive(channel, 64, 0).expect("reply").0;
    if reply[1] != 0 {
        return Err(reply[1]);
    }
    let mut counts = [0u64; 3];
    let (words, _) = reply[2..].as_chunks::<8>();
    for (value, &word) in counts.iter_mut().zip(words.iter()) {
        *value = u64::from_le_bytes(word);
    }
    Ok(counts)
}

fn service(c: &mut Checks, boot: &objects::BootHandles) {
    let connect = services::connect(Service::Counting).expect("connect endpoint");
    let todo = [1, 3, 13];
    let (mut c1, root1, connect1) = client(boot, connect);
    let (mut c2, root2, connect2) = client(boot, connect);
    let x1 = connected(&mut c1, connect1).expect("connect 1");
    let x2 = connected(&mut c2, connect2).expect("connect 2");
    c.expect(
        "a second client is served while the first is connected",
        count(&mut c2, root2, x2, "disk/notes/todo.txt"),
        Ok(todo),
    );
    c.expect(
        "and so is the first",
        count(&mut c1, root1, x1, "disk/notes/todo.txt"),
        Ok(todo),
    );
    // Killed mid-request: the request is queued, the client destroyed.
    let file = c1.open(root1, "disk/hello.txt", READ | DUP).expect("open");
    c1.send(x1, &[1, 1], &[(file, Rights::READ)])
        .expect("request");
    drop(c1);
    c.expect(
        "a client killed mid-request does not stall the others",
        count(&mut c2, root2, x2, "disk/notes/todo.txt"),
        Ok(todo),
    );

    // A client that never reads its replies.
    let (mut c3, _, connect3) = client(boot, connect);
    let x3 = connected(&mut c3, connect3).expect("connect 3");
    let mut sent = 0;
    let refused = loop {
        match c3.send(x3, &[1, 9], &[]) {
            Ok(()) => sent += 1,
            Err(AxiomError::Busy) => scheduler::kernel_yield(),
            Err(error) => break error,
        }
        assert!(sent < 100, "never disconnected");
    };
    c.expect(
        "a client that stops reading is disconnected",
        refused,
        AxiomError::PeerClosed,
    );
    c.expect(
        "the others are still served",
        count(&mut c2, root2, x2, "disk/notes/todo.txt"),
        Ok(todo),
    );
    let mut replies = 0;
    while c3.receive(x3, 64, 0).is_ok() {
        replies += 1;
    }
    c.expect(
        "the disconnected client keeps the replies it was sent",
        replies,
        abi::channel::QUEUE_MESSAGES,
    );
    drop(c3);

    // Fill every connection, then one more.
    let (mut c4, root4, connect4) = client(boot, connect);
    let mut held = Vec::new();
    for _ in 1..MAX_CLIENTS {
        held.push(connected(&mut c4, connect4).expect("connect"));
    }
    let extra = connected(&mut c4, connect4).expect("send the connect");
    c.expect(
        "a connection past the limit is refused (closed)",
        c4.receive(extra, 64, 0).map(|_| ()),
        Err(AxiomError::PeerClosed),
    );
    c.expect(
        "the connections it has are served",
        count(&mut c4, root4, held[0], "disk/notes/todo.txt"),
        Ok(todo),
    );
    drop(c4);

    // `wc`, started as `usermode` starts it, with exactly one free ring-0
    // stack: it can only succeed through the running service.
    let mut fillers = Vec::new();
    while usermode::kernel_stacks_in_use() < usermode::KERNEL_STACK_SLOTS as u32 - 1 {
        fillers.push(Proxy::new(&[]).0);
    }
    let wc = loader::start_program("wc", b"disk/notes/todo.txt").expect("start wc");
    let deadline = clock::ticks() + 1000;
    let status = loop {
        if let Some(status) = process::try_wait(wc).expect("try_wait") {
            break status;
        }
        assert!(clock::ticks() < deadline, "wc did not finish");
        scheduler::kernel_yield();
    };
    process::close(wc).expect("close wc");
    console::write_str("\n");
    c.expect(
        "wc reaches the running service with no thread to start its own",
        status,
        UserReturn::Exited(0),
    );
    drop(fillers);

    // Stopping the service wakes its blocked client.
    c2.post(syscall::RECEIVE, Proxy::receive_args(x2, 64, 0));
    wait_blocked(c2.slot());
    services::stop(Service::Counting).expect("stop");
    c.expect(
        "stopping the service wakes its blocked client with PeerClosed",
        c2.finish(),
        Err(AxiomError::PeerClosed),
    );
    c.expect(
        "and later connections find no service",
        connected(&mut c2, connect2).map(|_| ()),
        Err(AxiomError::PeerClosed),
    );
    drop(c2);
}
