//! `test-services`: waiting on several channels, endpoint transfer, and the
//! boot service, from ring 3 through syscall proxies.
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
//!   does not stall the others; a connect that sends a file or an
//!   endpoint without `READ` is refused and stops nothing; a connection
//!   past the limit is refused;
//!   `wc`, started as `usermode` starts programs, reaches the service with
//!   no thread left to start one of its own; stopping the service wakes its
//!   blocked clients with `PeerClosed`.
//! - **Leaks:** every count returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{FOREVER, MAX_WAIT};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::vec::Vec;
use core::num::NonZeroU16;
use word_count::{
    Count, Counts, FILE_VERSION, Hello, HelloReply, HelloStatus, RequestHeader, VERSION,
};

use crate::console;
use crate::ipc;
use crate::objects;
use crate::process::UserReturn;
use crate::process::services::Service;
use crate::process::{self, loader, services, usermode};
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::proxy::{DATA, Proxy};

const READ: u64 = Rights::READ.bits() as u64;
const DUP: u64 = Rights::DUPLICATE.bits() as u64;
const RW: Rights = Rights::READ.union(Rights::WRITE);
const RWD: Rights = RW.union(Rights::DUPLICATE);
const QUIET_TICKS: u64 = 10;
/// The service's connection limit (`wcd::MAX_CLIENTS`).
const MAX_CLIENTS: usize = MAX_WAIT - 1;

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

pub(super) fn run() {
    let boot = objects::boot_handles().expect("boot handles");
    let baseline = counts();
    let mut c = Checks::new("services");

    wait_any(&mut c, boot);
    transfers(&mut c, boot);
    c.check("the boot service starts")
        .equals(services::start(Service::Counting).map_err(|_| ()), Ok(true));
    service(&mut c, boot);

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    crate::filesystem::check().expect("consistent RAM tree");
    c.finish();
}

fn wait_any(c: &mut Checks, boot: &objects::BootHandles) {
    let (mut p, handles) = Proxy::new(&[(boot.root, RWD)]);
    let root = handles[0];
    let (a1, b1) = p.channel().expect("channel");
    let (a2, b2) = p.channel().expect("channel");
    let (a3, b3) = p.channel().expect("channel");

    p.send(a2, b"two", &[]).expect("send");
    c.check("wait_any returns the endpoint with a message")
        .equals(p.wait_any(&[b1, b2, b3], FOREVER), Ok(1));

    p.close(a3).expect("close");
    c.check("an endpoint whose peer is gone is ready too")
        .equals(p.wait_any(&[b1, b3], FOREVER), Ok(1));
    c.check("waiting takes nothing from the queue").equals(
        p.receive(b2, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"two".to_vec()),
    );
    c.check("a zero timeout polls")
        .equals(p.wait_any(&[b1, b2], 0), Err(AxiomError::TimedOut));

    let start = clock::ticks();
    c.check("a timeout passes")
        .equals(p.wait_any(&[b1, b2], 5), Err(AxiomError::TimedOut));
    c.check("after at least its ticks")
        .equals(clock::ticks() - start >= 5, true);
    c.check("an empty set is refused").equals(
        p.call(syscall::WAIT_ANY, [DATA, 0, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("so is a set over the limit").equals(
        p.call(syscall::WAIT_ANY, [DATA, MAX_WAIT as u64 + 1, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("and one outside the user window").equals(
        p.call(syscall::WAIT_ANY, [0x1000, 1, 0, 0, 0]),
        Err(AxiomError::InvalidArgument),
    );
    c.check("a directory in the set is WrongKind")
        .equals(p.wait_any(&[b1, root], FOREVER), Err(AxiomError::WrongKind));

    let write_only = p.duplicate(b1, Rights::WRITE).expect("duplicate");
    c.check("an endpoint without READ is refused").equals(
        p.wait_any(&[b1, write_only], FOREVER),
        Err(AxiomError::AccessDenied),
    );
    c.check("a stale handle is refused")
        .equals(p.wait_any(&[a3], FOREVER), Err(AxiomError::InvalidHandle));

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
    c.check("a blocked waiter stays off the CPU")
        .equals(scheduler::switch_ins(p1.slot()) - before, 0);

    p2.send(h2[2], b"third", &[]).expect("send");
    c.check("until another process sends on one of its endpoints")
        .equals(p1.finish(), Ok(2));

    p1.receive(h1[2], 64, 0).expect("drain");
    let args = p1.wait_any_args(&h1[..2], FOREVER);
    p1.post(syscall::WAIT_ANY, args);
    wait_blocked(p1.slot());
    p2.close(h2[1]).expect("close peer");
    c.check("a peer's death wakes it")
        .equals(p1.finish(), Ok(1));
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
    c.check("a received endpoint works").equals(
        p.receive(d2, 64, 0).map(|(bytes, _)| bytes),
        Ok(b"through d".to_vec()),
    );
    c.check("with only the rights sent").equals(
        p.send(a, b"", &[(d2, Rights::READ)]),
        Err(AxiomError::AccessDenied),
    );
    c.check("an endpoint cannot enter its own queue")
        .equals(p.send(a, b"", &[(b, RW)]), Err(AxiomError::InvalidArgument));

    // d sits in b's queue: b holds an endpoint, d is in transit.
    p.send(a, b"d again", &[(d, RW)]).expect("send d");
    let (e, f) = p.channel().expect("channel");
    c.check("an endpoint holding endpoints cannot travel")
        .equals(p.send(e, b"", &[(b, RW)]), Err(AxiomError::Busy));
    c.check("nothing carrying endpoints enters the queue of one in transit")
        .equals(p.send(cc, b"", &[(f, RW)]), Err(AxiomError::Busy));
    c.check("plain messages still do")
        .equals(p.send(cc, b"plain", &[]), Ok(()));

    // The cycle the rules exist for: d in b's queue, and b in d's.
    c.check("the cycle they forbid is refused")
        .equals(p.send(cc, b"", &[(b, RW)]), Err(AxiomError::Busy));

    // An allowed structure: d in b's queue, a in f's queue; then no handle
    // reaches any of them.
    p.send(e, b"a", &[(a, RW)]).expect("send a");
    for handle in [a, b, cc, d, d2, e, f] {
        p.close(handle).expect("close");
    }
    c.check("endpoints no handle reaches are destroyed")
        .equals(channels(), before);

    // The counts that the rules read come back down.
    let (g, h) = p.channel().expect("channel");
    let (i, j) = p.channel().expect("channel");
    let (k, l) = p.channel().expect("channel");

    p.send(g, b"j", &[(j, RW)]).expect("j into h");
    let (_, got) = p.receive(h, 64, 4).expect("receive j");
    p.close(got[0]).expect("close");
    c.check("once its endpoint is received, an endpoint travels again")
        .equals(p.send(k, b"h", &[(h, RW)]), Ok(()));

    let (_, got) = p.receive(l, 64, 4).expect("receive h");
    p.close(got[0]).expect("close");
    c.check("and one received out of a queue takes endpoints again")
        .equals(p.send(g, b"i", &[(i, RW)]), Ok(()));

    let (_, got) = p.receive(h, 64, 4).expect("receive i");
    p.close(got[0]).expect("close");
    let (m, n) = p.channel().expect("channel");
    p.send(m, b"i", &[(i, RW)]).expect("i into n");
    p.close(m).expect("close");
    p.close(n)
        .expect("close: n is destroyed with i in its queue");
    c.check("an endpoint drained from a destroyed queue takes endpoints again")
        .equals(p.send(j, b"k", &[(k, RW)]), Ok(()));

    for handle in [g, h, i, j, k, l] {
        p.close(handle).expect("close");
    }
    c.check("and every one of them is destroyed")
        .equals(channels(), before);

    // A release chain one level deep: a file in w's queue, w in v's queue,
    // v held only by the process.
    let files = objects::stats().live(ObjectKind::File);
    let (v_send, _) = p.channel().expect("channel");
    let (w_send, w) = p.channel().expect("channel");
    let file = p.open(root, "bin/hello", READ | DUP).expect("open");
    p.send(w_send, b"file", &[(file, Rights::READ)])
        .expect("file into w");
    p.send(v_send, b"w", &[(w, RW)]).expect("w into v");
    for handle in [file, w, w_send, v_send] {
        p.close(handle).expect("close");
    }
    c.check("a queued file stays alive two levels down")
        .equals(objects::stats().live(ObjectKind::File), files + 1);

    drop(p);
    c.check("until the process holding the outer endpoint is destroyed")
        .equals(
            (objects::stats().live(ObjectKind::File), channels()),
            (files, before),
        );
}

/// A client: a proxy holding the root and the connect endpoint.
struct Client {
    p: Proxy,
    root: Handle,
    connect: Handle,
}

impl Client {
    fn new(boot: &objects::BootHandles, connect: Handle) -> Self {
        let (p, handles) = Proxy::new(&[(boot.root, RWD), (connect, Rights::WRITE)]);
        Self {
            p,
            root: handles[0],
            connect: handles[1],
        }
    }

    fn send_hello(&mut self, hello: Hello) -> Result<Handle, AxiomError> {
        let (mine, theirs) = self.p.channel()?;
        let sent = self.p.send(self.connect, &hello.encode(), &[(theirs, RW)]);
        self.p.close(theirs)?;
        if let Err(error) = sent {
            self.p.close(mine)?;
            return Err(error);
        }
        Ok(mine)
    }

    /// Connects through the connect endpoint; returns this end of the new
    /// channel after negotiation.
    fn connected(&mut self) -> Result<Handle, AxiomError> {
        let mine = self.send_hello(Hello::new(FILE_VERSION))?;
        assert_eq!(self.hello_result(mine)?, HelloStatus::Accepted.into());
        Ok(mine)
    }

    fn hello_result(&mut self, channel: Handle) -> Result<word_count::Outcome, AxiomError> {
        let (bytes, handles) = self.p.receive(channel, 64, 0)?;
        Ok(
            HelloReply::decode(Hello::new(FILE_VERSION), &bytes, handles.len())
                .expect("hello reply")
                .status,
        )
    }

    /// A count request on the client's channel.
    fn count(&mut self, channel: Handle, path: &str) -> Result<[u64; 3], u8> {
        let file = self.p.open(self.root, path, READ | DUP).expect("open");
        let header = count_header();
        self.p
            .send(channel, &header.request_bytes(), &[(file, Rights::READ)])
            .expect("request");
        self.p.close(file).expect("close");
        let reply = self.p.receive(channel, 64, 0).expect("reply").0;
        let counts = Counts::decode(header, &reply, 0)
            .expect("decode reply")
            .map_err(|outcome| outcome.0)?;

        Ok([counts.lines, counts.words, counts.bytes])
    }
}

fn count_header() -> RequestHeader {
    Count::header(NonZeroU16::new(2).expect("nonzero")).expect("request id")
}

fn service(c: &mut Checks, boot: &objects::BootHandles) {
    let connect = services::connect(Service::Counting).expect("connect endpoint");
    let todo = [1, 3, 13];
    let mut c1 = Client::new(boot, connect);
    let mut c2 = Client::new(boot, connect);
    let x1 = c1.connected().expect("connect 1");
    let x2 = c2.connected().expect("connect 2");

    c.check("a second client is served while the first is connected")
        .equals(c2.count(x2, "disk/notes/todo.txt"), Ok(todo));
    c.check("and so is the first")
        .equals(c1.count(x1, "disk/notes/todo.txt"), Ok(todo));

    let wrong_version = Hello::new(word_count::Version {
        major: VERSION.major + 1,
        ..VERSION
    });
    let refused = c1.send_hello(wrong_version).expect("send hello");
    let (bytes, handles) = c1.p.receive(refused, 64, 0).expect("refusal");
    c.check("an incompatible counting HELLO is refused and closed")
        .equals(
            (
                HelloReply::decode(wrong_version, &bytes, handles.len()),
                c1.p.receive(refused, 64, 0).map(|_| ()),
            ),
            (
                Ok(HelloReply {
                    status: HelloStatus::Unsupported.into(),
                    version: VERSION,
                }),
                Err(AxiomError::PeerClosed),
            ),
        );
    c1.p.close(refused).expect("close");

    let misdirected = c1.connected().expect("connect");
    c1.p.send(misdirected, &count_header().reply_bytes(0), &[])
        .expect("reply in request direction");
    c.check("a wrong-direction counting message closes only its client")
        .equals(
            (
                c1.p.receive(misdirected, 64, 0).map(|_| ()),
                c2.count(x2, "disk/notes/todo.txt"),
            ),
            (Err(AxiomError::PeerClosed), Ok(todo)),
        );
    c1.p.close(misdirected).expect("close");

    // Killed mid-request: the request is queued, the client destroyed.
    let file =
        c1.p.open(c1.root, "disk/hello.txt", READ | DUP)
            .expect("open");
    c1.p.send(x1, &count_header().request_bytes(), &[(file, Rights::READ)])
        .expect("request");
    drop(c1);
    c.check("a client killed mid-request does not stall the others")
        .equals(c2.count(x2, "disk/notes/todo.txt"), Ok(todo));

    // A client that never reads its replies.
    let mut c3 = Client::new(boot, connect);
    let x3 = c3.connected().expect("connect 3");
    let mut sent = 0;
    let refused = loop {
        match c3.p.send(x3, &[3, 0, 9], &[]) {
            Ok(()) => sent += 1,
            Err(AxiomError::Busy) => scheduler::kernel_yield(),
            Err(error) => break error,
        }
        assert!(sent < 100, "never disconnected");
    };

    c.check("a client that stops reading is disconnected")
        .equals(refused, AxiomError::PeerClosed);
    c.check("the others are still served")
        .equals(c2.count(x2, "disk/notes/todo.txt"), Ok(todo));

    let mut replies = 0;
    while c3.p.receive(x3, 64, 0).is_ok() {
        replies += 1;
    }
    c.check("the disconnected client keeps the replies it was sent")
        .equals(replies, abi::channel::QUEUE_MESSAGES);
    drop(c3);

    // Connects that send something other than a readable channel.
    let mut c5 = Client::new(boot, connect);
    let file =
        c5.p.open(c5.root, "disk/hello.txt", READ | DUP)
            .expect("open");
    c5.p.send(
        c5.connect,
        &Hello::new(FILE_VERSION).encode(),
        &[(file, Rights::READ)],
    )
    .expect("send a file as the endpoint");
    c5.p.close(file).expect("close");
    let (mine, theirs) = c5.p.channel().expect("channel");
    c5.p.send(
        c5.connect,
        &Hello::new(FILE_VERSION).encode(),
        &[(theirs, Rights::WRITE)],
    )
    .expect("send an endpoint without READ");
    c5.p.close(theirs).expect("close");

    c.check("an endpoint without READ is refused (closed)")
        .equals(
            c5.p.receive(mine, 64, 0).map(|_| ()),
            Err(AxiomError::PeerClosed),
        );
    c.check("a file or an unreadable endpoint sent to connect stops nothing")
        .equals(c2.count(x2, "disk/notes/todo.txt"), Ok(todo));

    // Each answer the service sends to one end arrives at the other, which
    // is also a client. It must close both instead of answering itself. The
    // connection limit below shows that both places are free again.
    let (one, other) = c5.p.channel().expect("channel");
    for end in [one, other] {
        c5.p.send(c5.connect, &Hello::new(FILE_VERSION).encode(), &[(end, RW)])
            .expect("connect one end");
        c5.p.close(end).expect("close");
    }
    c.check("both ends of one channel as two clients stop nothing")
        .equals(c2.count(x2, "disk/notes/todo.txt"), Ok(todo));
    drop(c5);

    // Fill every connection, then one more.
    let mut c4 = Client::new(boot, connect);
    let mut held = Vec::new();
    for _ in 1..MAX_CLIENTS {
        held.push(c4.connected().expect("connect"));
    }
    let extra = c4
        .send_hello(Hello::new(FILE_VERSION))
        .expect("send the connect");

    c.check("a connection past the limit is refused (closed)")
        .equals(
            (
                c4.hello_result(extra),
                c4.p.receive(extra, 64, 0).map(|_| ()),
            ),
            (Ok(HelloStatus::Busy.into()), Err(AxiomError::PeerClosed)),
        );
    c.check("the connections it has are served")
        .equals(c4.count(held[0], "disk/notes/todo.txt"), Ok(todo));
    drop(c4);

    // `wc`, started as `usermode` starts it, with exactly one free ring-0
    // stack: it can only succeed through the running service.
    let mut fillers = Vec::new();
    let slots = u32::try_from(usermode::KERNEL_STACK_SLOTS).expect("a few stack slots");
    while usermode::kernel_stacks_in_use() < slots - 1 {
        fillers.push(Proxy::new(&[]).0);
    }

    let status = run_wc(b"disk/notes/todo.txt");
    c.check("wc reaches the running service with no thread to start its own")
        .equals(status, UserReturn::Exited(0));
    drop(fillers);

    // Stopping the service wakes its blocked client.
    c2.p.post(syscall::RECEIVE, Proxy::receive_args(x2, 64, 0));
    wait_blocked(c2.p.slot());
    services::stop(Service::Counting).expect("stop");

    c.check("stopping the service wakes its blocked client with PeerClosed")
        .equals(c2.p.finish(), Err(AxiomError::PeerClosed));
    c.check("and later connections find no service")
        .equals(c2.connected().map(|_| ()), Err(AxiomError::PeerClosed));
    drop(c2);

    let status = run_wc(b"disk/big.bin");
    c.check("wc starts a private service after the boot service stops")
        .equals(status, UserReturn::Exited(0));
}

fn run_wc(path: &[u8]) -> UserReturn {
    let wc = loader::start_program("wc", path).expect("start wc");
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

    status
}
