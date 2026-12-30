//! `test-tcp`: the network service's TCP client, driven from ring 3 through
//! a syscall proxy: connections opened with `OPEN`, each carried on its own
//! channel (`net_protocol::stream`), against `netpeer`'s scripted TCP
//! endpoint.
//!
//! - **Exchange:** 3,000 bytes (several segments) echoed back exactly,
//!   and a clean close both ways.
//! - **Loss:** the peer drops the first data segment once; the guest
//!   retransmits it, and the data arrives whole.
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
//! - **Bad channels:** an `OPEN` carrying a directory, or a channel
//!   without READ, is refused, and the service keeps running.
//! - **Leaks:** every count returns to its baseline once the service
//!   stops.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use net_protocol::{OpenReply, Reply, Request, Status, stream};

use crate::objects;
use crate::process::services::{self, Service};
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::msg::{copying, moving};
use crate::tests::netclient::{
    Destination, PATIENCE, PEER, connected, connections, encode, idle, open, read_close, read_data,
    reply, send_data, wait_configured,
};
use crate::tests::proxy::Proxy;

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
    let (opened, conn) = open(p, ch, Destination::new(PEER, SILENT, 300));
    c.check("a silent port times out by the request's deadline")
        .equals(
            (
                opened.status,
                clock::ticks() - start >= 300,
                reply_closed(p, conn),
            ),
            (Status::TimedOut, true, true),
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

    let (mine, theirs) = p.service_channel().expect("channel");
    p.send_native(ch, &request, &[moving(theirs, Rights::WRITE)])
        .expect("send a channel without READ");
    c.check("an OPEN with a channel without READ is refused, and closed")
        .equals(
            (reply(p, ch).map(status), reply_closed(p, mine)),
            (refused, true),
        );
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
    let (mine, theirs) = p.service_channel().expect("channel");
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
        .equals(
            crate::tests::netclient::status(p, session.ch).device_ok,
            true,
        );
    p.close(control).expect("close control");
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

    // The service cannot see this channel close while its send buffer is
    // full: the probes of the closed window end the connection (TimedOut)
    // in about 31 s, or the service stops first.
    p.close(conn).expect("close");
}
