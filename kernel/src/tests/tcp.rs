//! `test-tcp`: the network service's TCP client, driven from ring 3 through
//! a syscall proxy: connections opened with `OPEN`, each carried on its own
//! channel (`net_protocol::stream`), against `netpeer`'s scripted TCP
//! endpoint.
//!
//! - **Exchange:** 3,000 bytes (several segments) echoed back exactly,
//!   and a clean close both ways.
//! - **Loss:** the peer drops the first data segment once; the guest
//!   retransmits it, and the data arrives whole, also if it is more than the
//!   send buffer holds.
//! - **Backpressure:** a 10,000-byte transfer not read fills the
//!   channel and the receive buffer, the window closes, and reading lets
//!   it all through in order; a peer with a zero window fills the send
//!   buffer, and the client's sends become `Busy` (not a hang; the closed
//!   window is probed, and a connection it never opens times out).
//! - **Failures:** a refused port (`Refused`), a silent one (`TimedOut`
//!   by the request's deadline), a reset (`Reset`), and invalid segments
//!   (out of the window, a RST outside it and one inside it, an ACK of
//!   unsent data), which are dropped and counted while the connection
//!   continues.
//! - **Limits and cancellation:** a third connection is `Busy`; a client
//!   closing its channel aborts the connection (a RST).
//! - **Owner:** a connection ends with the control channel whose `OPEN`
//!   made it, however the program that is gone had wired its channels. The
//!   connections of other clients carry on.
//! - **Message memory:** while no memory is left for messages, a transfer
//!   waits, and then arrives whole.
//! - **Bad channels:** an `OPEN` carrying a directory, a channel without
//!   READ, one too small for a stream message, one that can carry a handle,
//!   or one whose other end has no reader is refused, and the service keeps
//!   running.
//! - **Leaks:** every count returns to its baseline once the service
//!   stops.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use core::num::NonZeroU16;
use net_protocol::{Hello, OpenReply, Reply, Request, RequestHeader, Status, StatusReply, stream};

use crate::ipc::{PAYLOAD_LIMIT, Payload};
use crate::objects;
use crate::objects::jobs::IpcPayer;
use crate::process::services::{self, Service};
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::msg::{copying, create_pair, moving};
use crate::tests::netclient::{
    Destination, PATIENCE, PEER, RW, connected, connections, encode, idle, open, read_close,
    read_data, reply, send_data, status, stream_channel, wait_configured,
};
use crate::tests::proxy::Proxy;
use crate::tests::service_ipc::{await_asleep, await_handle_count, handle_count, queued};

use super::low_byte;

const ECHO: u16 = 7;
const BULK: u16 = 19;
const LOSSY: u16 = 2000;
const RESET: u16 = 2001;
const SILENT: u16 = 2002;
const INVALID: u16 = 2003;
const ZERO_WINDOW: u16 = 2004;
const TIMEOUT: u16 = 500;

/// A client channel to the service, and a directory (a handle that is not
/// a channel).
#[derive(Clone, Copy)]
struct Session {
    entry: Handle,
    ch: Handle,
    directory: Handle,
}

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("tcp");

    c.check("the network service starts with the device")
        .equals(services::start(Service::Network).map_err(|_| ()), Ok(true));

    let entry = services::connect(Service::Network).expect("connect endpoint");
    let boot = objects::boot_handles().expect("boot handles");
    {
        let (mut p, handles) = Proxy::for_version(
            abi::version::CURRENT,
            &[
                (entry, Rights::WRITE),
                (
                    boot.root,
                    Rights::READ | Rights::DUPLICATE | Rights::TRANSFER,
                ),
            ],
        );
        let ch = connected(&mut p, handles[0]).expect("connect");
        wait_configured(&mut p, ch);

        exchange(&mut c, &mut p, ch);
        loss(&mut c, &mut p, ch);
        long_upload(&mut c, &mut p, ch);
        backpressure(&mut c, &mut p, ch);
        failures(&mut c, &mut p, ch);
        let session = Session {
            entry: handles[0],
            ch,
            directory: handles[1],
        };
        not_channels(&mut c, &mut p, session);
        limits(&mut c, &mut p, session);
        no_write(&mut c, &mut p, session);
        both_ends(&mut c, &mut p, session);
        two_services(&mut c, &mut p, session);
        crossed(&mut c, &mut p, session);
        control_ends(&mut c, &mut p, session);
        no_memory(&mut c, &mut p, ch);
        shutdown_order(&mut c, &mut p, ch);
        zero_window(&mut c, &mut p, ch);

        services::stop(Service::Network).expect("stop");
        c.check("stopping the service closes its clients' channels")
            .equals(reply(&mut p, ch).map(|_| ()), Err(AxiomError::PeerClosed));
    }

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| low_byte(i * 7)).collect()
}

/// Waits until no connection is left (`TIME-WAIT` included).
fn wait_idle(p: &mut Proxy, ch: Handle) {
    let deadline = clock::ticks() + PATIENCE;
    while connections(p, ch).connections.iter().any(Option::is_some) {
        assert!(clock::ticks() < deadline, "connections never ended");
        idle(10);
    }
}

fn exchange(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, ECHO, TIMEOUT));
    c.check("a connection opens, with the peer's MSS").equals(
        (opened.status, opened.mss, opened.local_port >= 49152),
        (Status::Ok, 1460, true),
    );

    let data = pattern(3000);
    send_data(p, conn, &data);
    let (echoed, _) = read_data(p, conn, data.len());
    c.check("3,000 bytes (three segments) come back exactly")
        .equals(echoed == data, true);

    p.send_native(conn, &stream::shutdown(), &[])
        .expect("shutdown");
    c.check("after our FIN, the peer's: CLOSE Ok, and the channel closes")
        .equals(
            (read_close(p, conn), reply(p, conn).map(|_| ())),
            (Some(Status::Ok), Err(AxiomError::PeerClosed)),
        );
    p.close(conn).expect("close");

    wait_idle(p, ch);
    let counters = connections(p, ch).counters;
    c.check("one connection opened and established, nothing retransmitted or invalid")
        .equals(
            (
                counters.opened,
                counters.established,
                counters.retransmissions,
                counters.invalid,
            ),
            (1, 1, 0, 0),
        );
}

fn loss(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, LOSSY, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"lost once, sent twice");
    let (echoed, _) = read_data(p, conn, 21);
    c.check("a segment the peer drops is retransmitted, and arrives whole")
        .equals(
            (&echoed[..], connections(p, ch).counters.retransmissions),
            (&b"lost once, sent twice"[..], 1),
        );

    p.send_native(conn, &stream::shutdown(), &[])
        .expect("shutdown");
    assert_eq!(read_close(p, conn), Some(Status::Ok));
    p.close(conn).expect("close");
}

/// The peer acknowledges nothing until the first segment comes again, so more data
/// than the send buffer and the channel hold has to wait for room in both.
fn long_upload(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, LOSSY, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    let sent: Vec<u8> = (0..6_000).map(|i| low_byte(i % 251)).collect();
    send_data(p, conn, &sent);
    let (echoed, _) = read_data(p, conn, sent.len());
    c.check("an upload larger than the send buffer goes on once there is room")
        .equals(echoed == sent, true);
    p.close(conn).expect("close");
}

fn backpressure(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, BULK, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);

    // Not reading: the channel fills, then the receive buffer.
    idle(100);
    let received = connections(p, ch)
        .connections
        .iter()
        .flatten()
        .find(|entry| entry.remote_port == BULK)
        .map(|entry| entry.received);
    c.check("an unread transfer stops at the channel and buffer (4 x 255 + 4,096 bytes)")
        .equals(
            received,
            Some(u32::try_from(4 * stream::MAX_DATA + 4096).expect("a small byte count")),
        );

    let (data, close) = read_data(p, conn, 10_000);
    let expected: Vec<u8> = (0..10_000).map(|i| low_byte(i % 251)).collect();
    c.check("reading lets all 10,000 bytes through, in order")
        .equals(data == expected, true);
    c.check("then the peer closes")
        .equals(close.or_else(|| read_close(p, conn)), Some(Status::Ok));
    p.close(conn).expect("close");
}

fn failures(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, 9999, TIMEOUT));
    c.check("a refused port is Refused, and its channel closed")
        .equals(
            (opened.status, reply_closed(p, conn)),
            (Status::Refused, true),
        );

    let start = clock::ticks();
    let (conn, theirs) = stream_channel(p);
    let request = encode(&Request::Open {
        to: PEER,
        port: SILENT,
        timeout: 300,
    });
    p.send_native(ch, &request, &[moving(theirs, RW)])
        .expect("open");
    p.send_native(ch, &encode(&Request::Status), &[])
        .expect("send without waiting");
    send_data(p, conn, b"early");
    await_asleep(Service::Network);
    c.check("data sent before the connection is open stays in its channel")
        .equals((queued(p, ch).there, queued(p, conn).there), (1, 1));
    let opened = reply(p, ch).map(|bytes| OpenReply::decode(&bytes, 0).map(|r| r.status));
    c.check("a silent port times out by the request's deadline")
        .equals(
            (opened, clock::ticks() - start >= 300, reply_closed(p, conn)),
            (Ok(Ok(Status::TimedOut)), true, true),
        );
    c.check("a request behind the OPEN is answered after it")
        .equals(
            reply(p, ch).map(|bytes| StatusReply::decode(&bytes, 0).is_ok()),
            Ok(true),
        );

    let (opened, conn) = open(p, ch, Destination::new(PEER, RESET, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"x");
    c.check("a reset ends the connection with Reset")
        .equals(read_close(p, conn), Some(Status::Reset));
    p.close(conn).expect("close");

    let before = connections(p, ch).counters.invalid;
    let (opened, conn) = open(p, ch, Destination::new(PEER, INVALID, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"go");
    let (data, close) = read_data(p, conn, 3);
    c.check("invalid segments are dropped and counted; the connection carries on")
        .equals(
            (
                &data[..],
                connections(p, ch).counters.invalid - before,
                close.or_else(|| read_close(p, conn)),
            ),
            (&b"ok\n"[..], 4, Some(Status::Ok)),
        );
    p.close(conn).expect("close");

    wait_idle(p, ch);
    let counters = connections(p, ch).counters;
    c.check("refused, timed out, and reset are counted").equals(
        (counters.refused, counters.timed_out, counters.reset),
        (1, 1, 1),
    );
}

/// Checks for peer closure and closes the local handle.
fn reply_closed(p: &mut Proxy, conn: Handle) -> bool {
    let closed = reply(p, conn) == Err(AxiomError::PeerClosed);
    p.close(conn).expect("close");
    closed
}

/// `OPEN`s whose handle cannot carry a connection, while the service has
/// free connections and the port would answer.
fn not_channels(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session { ch, directory, .. } = session;
    let request = encode(&Request::Open {
        to: PEER,
        port: ECHO,
        timeout: TIMEOUT,
    });
    let refused = Ok(Some(Status::BadRequest));
    let status = |bytes: Vec<u8>| OpenReply::decode(&bytes, 0).ok().map(|reply| reply.status);

    p.send_native(ch, &request, &[copying(directory, Rights::READ)])
        .expect("send a directory as the channel");
    c.check("an OPEN with a directory is refused")
        .equals(reply(p, ch).map(status), refused);

    let (mine, theirs) = stream_channel(p);
    p.send_native(ch, &request, &[moving(theirs, Rights::WRITE)])
        .expect("send a channel without READ");
    c.check("an OPEN with a channel without READ is refused, and closed")
        .equals(
            (reply(p, ch).map(status), reply_closed(p, mine)),
            (refused, true),
        );

    let largest = u32::try_from(net_protocol::MAX_MESSAGE).expect("a message size");
    let (mine, theirs) = create_pair(p, largest - 1, 0).expect("small channel");
    p.send_native(ch, &request, &[moving(theirs, RW)])
        .expect("send a small channel");
    c.check("an OPEN with a channel one byte too small for a stream is refused, and closed")
        .equals(
            (reply(p, ch).map(status), reply_closed(p, mine)),
            (refused, true),
        );

    // In the queue of such a stream a client could leave its own control end,
    // which would then never close.
    let (mine, theirs) = create_pair(p, largest, 1).expect("channel for a handle");
    p.send_native(ch, &request, &[moving(theirs, RW)])
        .expect("send a channel for handles");
    c.check("an OPEN with a channel that can carry a handle is refused, and closed")
        .equals(
            (reply(p, ch).map(status), reply_closed(p, mine)),
            (refused, true),
        );

    let (mine, theirs) = stream_channel(p);
    let writer = p.duplicate(mine, Rights::WRITE).expect("keep a writer");
    p.close(mine).expect("close the only reader");
    let opened = connections(p, ch).counters.opened;
    p.send_native(ch, &request, &[moving(theirs, RW)])
        .expect("send a stream nobody reads");
    c.check("an OPEN whose stream has no reader left is refused before it connects")
        .equals(
            (
                reply(p, ch).map(status),
                connections(p, ch).counters.opened - opened,
            ),
            (refused, 0),
        );
    p.close(writer).expect("close");
}

fn limits(c: &mut Checks, p: &mut Proxy, session: Session) {
    let ch = session.ch;
    let (first, a) = open(p, ch, Destination::new(PEER, ECHO, TIMEOUT));
    let (second, b) = open(p, ch, Destination::new(PEER, ECHO, TIMEOUT));
    let (third, extra) = open(p, ch, Destination::new(PEER, ECHO, TIMEOUT));

    c.check("two connections at once; a third is Busy").equals(
        (
            first.status,
            second.status,
            third.status,
            reply_closed(p, extra),
        ),
        (Status::Ok, Status::Ok, Status::Busy, true),
    );

    // Both still carry data independently.
    send_data(p, a, b"first");
    send_data(p, b, b"second");
    c.check("and both carry their own data").equals(
        (read_data(p, a, 5).0, read_data(p, b, 6).0),
        (b"first".to_vec(), b"second".to_vec()),
    );

    let aborted = connections(p, ch).counters.aborted;
    p.close(a).expect("close");
    let observer = connected(p, session.entry).expect("connect observer");
    let deadline = clock::ticks() + PATIENCE;
    loop {
        let snapshot = connections(p, observer);
        if snapshot.counters.aborted > aborted {
            c.check("another client sees the remaining connection after the first ends")
                .equals(
                    snapshot
                        .connections
                        .map(|entry| entry.map(|entry| entry.local_port)),
                    [Some(second.local_port), None],
                );
            break;
        }
        assert!(clock::ticks() < deadline, "first connection did not end");
        idle(1);
    }
    p.close(observer).expect("close observer");
    p.close(b).expect("close");
    idle(10);
    wait_idle(p, ch);
    c.check("closing them aborts both, and frees every slot")
        .equals(connections(p, ch).counters.aborted - aborted, 2);
}

/// Refuses a read-only endpoint before opening a TCP connection.
fn no_write(c: &mut Checks, p: &mut Proxy, session: Session) {
    let control = connected(p, session.entry).expect("connect second client");
    let request = encode(&Request::Open {
        to: PEER,
        port: ECHO,
        timeout: TIMEOUT,
    });
    let (mine, theirs) = stream_channel(p);
    p.send_native(control, &request, &[moving(theirs, Rights::READ)])
        .expect("open");
    let open = reply(p, control).expect("open reply");
    c.check("an OPEN with a channel without WRITE is refused and closed")
        .equals(
            (
                OpenReply::decode(&open, 0).expect("decode open").status,
                reply_closed(p, mine),
            ),
            (Status::BadRequest, true),
        );
    c.check("another client is still served after the stream refusal")
        .equals(status(p, session.ch).device_ok, true);
    p.close(control).expect("close control");
}

/// Another program with a control channel, to end while `p` watches.
struct Visitor {
    p: Proxy,
    control: Handle,
    /// The connect endpoint of the network service, and that of the
    /// counting service if it runs.
    entries: Vec<Handle>,
}

impl Visitor {
    fn new() -> Self {
        let grants: Vec<_> = [Service::Network, Service::Counting]
            .into_iter()
            .filter_map(services::connect)
            .map(|connect| (connect, Rights::WRITE))
            .collect();
        let (mut p, entries) = Proxy::for_version(abi::version::CURRENT, &grants);
        let control = connected(&mut p, entries[0]).expect("connect the visitor");

        Self {
            p,
            control,
            entries,
        }
    }
}

/// The id of the requests of [`send_open`]. Its low byte is the first byte
/// of the reply, which a stream reads as the kind `DATA`.
const STREAM_LIKE_ID: NonZeroU16 = NonZeroU16::new(0x0101).expect("a request id");

/// Sends an `OPEN` that moves `end` into the service, as the stream.
fn send_open(p: &mut Proxy, control: Handle, stream: (Handle, u16)) {
    try_open(p, control, stream).expect("send an OPEN");
}

fn try_open(p: &mut Proxy, control: Handle, (end, port): (Handle, u16)) -> Result<(), AxiomError> {
    let request = Request::Open {
        to: PEER,
        port,
        timeout: TIMEOUT,
    };
    let mut bytes = [0; net_protocol::MAX_MESSAGE];
    let length = request
        .encode_for(STREAM_LIKE_ID, &mut bytes)
        .expect("encode");
    p.send_native(control, &bytes[..length], &[moving(end, RW)])
}

fn open_status(p: &mut Proxy, control: Handle) -> Status {
    let bytes = reply(p, control).expect("an OPEN reply");
    let header = RequestHeader::new(STREAM_LIKE_ID, OpenReply::OPERATION).expect("header");
    OpenReply::decode_for(header, &bytes, 0)
        .expect("decode")
        .status
}

/// Waits until the service holds only its connect endpoint, the device, its
/// wait set, and the channel of the case's own client.
fn await_visitor_gone() {
    await_handle_count(services::process(Service::Network).expect("netd"), 4);
}

/// A program opens two streams with the two ends of one channel, to a
/// server that stays quiet, and ends.
fn both_ends(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Visitor {
        p: mut gone,
        control,
        ..
    } = Visitor::new();
    let (one, other) = stream_channel(&mut gone);
    let opened = [one, other].map(|end| {
        send_open(&mut gone, control, (end, ECHO));
        open_status(&mut gone, control)
    });
    drop(gone);

    wait_idle(p, session.ch);
    await_visitor_gone();
    let (again, conn) = open(p, session.ch, Destination::new(PEER, ECHO, TIMEOUT));
    c.check("both ends of one channel as streams do not outlive their client")
        .equals((opened, again.status), ([Status::Ok; 2], Status::Ok));
    p.close(conn).expect("close");
    wait_idle(p, session.ch);
}

/// A program gives one end to the network service as a stream and the
/// other to the counting service as a client's channel, and ends. The
/// peer takes no data, so the counting service's answer to HELLO, which
/// the stream reads as data, gets no answer that would end the pair.
fn two_services(c: &mut Checks, p: &mut Proxy, session: Session) {
    assert!(matches!(services::start(Service::Counting), Ok(true)));
    let counting = services::process(Service::Counting).expect("wcd");
    // The service holds its connect endpoint, its address space, and its wait
    // set.
    let idle_handles = 3;
    await_handle_count(counting, idle_handles);

    let Visitor {
        p: mut gone,
        control,
        entries,
    } = Visitor::new();
    let (one, other) = stream_channel(&mut gone);
    send_open(&mut gone, control, (one, ZERO_WINDOW));
    let opened = open_status(&mut gone, control);
    let hello = Hello::new(net_protocol::Version {
        protocol: 2,
        major: 2,
        minor: 0,
    });
    gone.send_native(entries[1], &hello.encode(), &[moving(other, RW)])
        .expect("HELLO");
    await_handle_count(counting, idle_handles + 1);
    // The reply is on its way to a server that takes nothing.
    idle(10);
    let held = handle_count(counting) - idle_handles;
    drop(gone);

    wait_idle(p, session.ch);
    await_visitor_gone();
    await_handle_count(counting, idle_handles);
    c.check("one channel between two services does not outlive its client")
        .equals((opened, held), (Status::Ok, 1));
    services::stop(Service::Counting).expect("stop wcd");
}

/// A program with two clients tries to make the control end of each one a
/// stream of the other, and ends. Neither client would end before the other.
fn crossed(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Visitor {
        p: mut gone,
        control: first,
        entries,
    } = Visitor::new();
    let second = connected(&mut gone, entries[0]).expect("connect a second client");
    let writer = gone
        .duplicate(second, Rights::WRITE)
        .expect("keep a writer");
    send_open(&mut gone, first, (second, ZERO_WINDOW));
    let refused = open_status(&mut gone, first);
    // The refusal closes the second client's end, so its channel may already
    // be gone.
    let sent = try_open(&mut gone, writer, (first, ZERO_WINDOW));
    assert!(matches!(sent, Ok(()) | Err(AxiomError::PeerClosed)));
    drop(gone);

    wait_idle(p, session.ch);
    await_visitor_gone();
    c.check("a client's control end is no stream, so two clients cannot keep each other")
        .equals(refused, Status::BadRequest);
}

/// A client's connection ends with its control channel, and with nobody
/// else's, also when the place of an ended client is taken again.
fn control_ends(c: &mut Checks, p: &mut Proxy, session: Session) {
    let echo = |p: &mut Proxy, conn| {
        send_data(p, conn, b"still here");
        read_data(p, conn, 10).0 == b"still here"
    };
    let target = || Destination::new(PEER, ECHO, TIMEOUT);
    let (kept, other) = open(p, session.ch, target());

    let first = connected(p, session.entry).expect("connect");
    let (opened, conn) = open(p, first, target());
    p.close(first).expect("close the control channel");
    c.check("a stream ends when its client closes only the control channel")
        .equals(
            (kept.status, opened.status, reply_closed(p, conn)),
            (Status::Ok, Status::Ok, true),
        );

    // This client gets the place of the one that ended.
    let second = connected(p, session.entry).expect("connect");
    let (opened, conn) = open(p, second, target());
    c.check("the next client's stream and another client's carry on")
        .equals(
            (opened.status, echo(p, conn), echo(p, other)),
            (Status::Ok, true, true),
        );

    p.send_native(second, &[2, 0, 130, 0], &[])
        .expect("send a reply as a request");
    c.check("a client that breaks the protocol loses its stream, and no one else's")
        .equals((reply_closed(p, conn), echo(p, other)), (true, true));
    p.close(second).expect("close");
    p.close(other).expect("close");
    wait_idle(p, session.ch);
}

/// Takes the whole shared allowance for messages.
fn take_message_memory() -> Vec<Payload> {
    let mut taken = Vec::new();
    let mut size = PAYLOAD_LIMIT / 4;
    while size > 0 {
        match Payload::allocate(IpcPayer::ROOT, size) {
            Ok(payload) => taken.push(payload),
            Err(_) => size /= 2,
        }
    }
    taken
}

/// Reads a transfer one message at a time. After each one there is room
/// in the client's queue but, for a few ticks, no memory for a message.
fn no_memory(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, Destination::new(PEER, BULK, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    crate::tests::service_ipc::await_full_queue(p, conn);

    let mut data = Vec::new();
    let close = loop {
        let Ok(message) = reply(p, conn) else {
            break None;
        };
        let taken = take_message_memory();
        idle(3);
        drop(taken);
        match stream::Message::from_service(&message, 0, stream::InputState::Open) {
            Ok(stream::Message::Data { bytes }) => data.extend_from_slice(bytes),
            Ok(stream::Message::Close { status }) => break Some(status),
            _ => panic!("a bad stream message"),
        }
    };
    let expected: Vec<u8> = (0..10_000).map(|i| low_byte(i % 251)).collect();
    c.check("a transfer waits while message memory is used up, and then arrives whole")
        .equals((data == expected, close), (true, Some(Status::Ok)));
    p.close(conn).expect("close");
}

fn shutdown_order(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    // With the peer's window closed, the service processes SHUTDOWN
    // while the stream is still open.
    let target = || Destination::new(PEER, ZERO_WINDOW, TIMEOUT);
    let (opened, channel) = open(p, ch, target());
    assert_eq!(opened.status, Status::Ok);
    send_data(p, channel, b"x");
    p.send_native(channel, &stream::shutdown(), &[])
        .expect("shutdown");
    p.send_native(channel, &stream::shutdown(), &[])
        .expect("late shutdown");
    c.check("a message after shutdown ends the stream as BadRequest")
        .equals(read_close(p, channel), Some(Status::BadRequest));
    p.close(channel).expect("close");

    let (opened, channel) = open(p, ch, target());
    assert_eq!(opened.status, Status::Ok);
    let aborted = connections(p, ch).counters.aborted;
    send_data(p, channel, b"x");
    p.send_native(channel, &stream::shutdown(), &[])
        .expect("shutdown");
    p.close(channel).expect("close after shutdown");
    idle(10);
    c.check("closing after shutdown aborts the connection")
        .equals(connections(p, ch).counters.aborted - aborted, 1);
}

fn zero_window(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    // A peer whose window stays closed: the send buffer fills, then the
    // channel, and the client's send is Busy.
    let (opened, conn) = open(p, ch, Destination::new(PEER, ZERO_WINDOW, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);

    let mut bytes = [0; net_protocol::MAX_MESSAGE];
    let length = (stream::Message::Data {
        bytes: &[b'z'; 250],
    })
    .encode(&mut bytes)
    .expect("encode");
    let message = &bytes[..length];

    let mut accepted = 0;
    let busy = loop {
        match p.send_native(conn, message, &[]) {
            Ok(()) => accepted += 1,
            Err(error) => break error,
        }
        idle(2);
        assert!(accepted < 100, "never Busy");
    };

    c.check("a closed window fills the 4,096-byte buffer and the channel: sends become Busy")
        .equals((accepted, busy), (4096 / 250 + 4, AxiomError::Busy));
    // The messages stay in the channel, and they do not keep the service awake.
    await_asleep(Service::Network);

    // The service cannot see this channel close while its send buffer is
    // full: the probes of the closed window end the connection (TimedOut)
    // in about 31 s, or the service stops first.
    p.close(conn).expect("close");
}
