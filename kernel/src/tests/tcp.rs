//! `test-tcp`: the network service's TCP client (M22, ADR 0026), driven
//! from ring 3 through a syscall proxy: connections opened with `OPEN`,
//! each carried on its own channel (`net_protocol::stream`), against
//! `netpeer`'s scripted TCP endpoint (ADR 0023).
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
//! - **Leaks:** every count returns to its baseline once the service
//!   stops.

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use net_protocol::{Status, stream};

use crate::console::println;
use crate::process::services::{self, Service};
use crate::scheduler::clock;
use crate::tests::counts;
use crate::tests::netclient::{
    Checks, PATIENCE, PEER, connected, connections, idle, open, read_close, read_data, reply,
    send_data, wait_configured,
};
use crate::tests::proxy::Proxy;

const ECHO: u16 = 7;
const BULK: u16 = 19;
const LOSSY: u16 = 2000;
const RESET: u16 = 2001;
const SILENT: u16 = 2002;
const INVALID: u16 = 2003;
const ZERO_WINDOW: u16 = 2004;
const TIMEOUT: u32 = 500;

pub fn run() {
    let baseline = counts();
    let mut c = Checks {
        case: "tcp",
        passed: 0,
    };
    c.expect(
        "the network service starts with the device",
        services::start(Service::Network).map_err(|_| ()),
        Ok(true),
    );
    let entry = services::connect(Service::Network).expect("connect endpoint");
    {
        let (mut p, handles) = Proxy::new(&[(entry, Rights::WRITE)]);
        let ch = connected(&mut p, handles[0]).expect("connect");
        wait_configured(&mut p, ch);
        exchange(&mut c, &mut p, ch);
        loss(&mut c, &mut p, ch);
        backpressure(&mut c, &mut p, ch);
        failures(&mut c, &mut p, ch);
        limits(&mut c, &mut p, ch);
        zero_window(&mut c, &mut p, ch);
        services::stop(Service::Network).expect("stop");
        c.expect(
            "stopping the service closes its clients' channels",
            reply(&mut p, ch).map(|_| ()),
            Err(AxiomError::PeerClosed),
        );
    }
    c.expect("every count is back at its baseline", counts(), baseline);
    println!("test tcp: {} checks passed", c.passed);
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 256) as u8).collect()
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
    let (opened, conn) = open(p, ch, PEER, ECHO, TIMEOUT);
    c.expect(
        "a connection opens, with the peer's MSS",
        (opened.status, opened.mss, opened.local_port >= 49152),
        (Status::Ok, 1460, true),
    );
    let data = pattern(3000);
    send_data(p, conn, &data);
    let (echoed, _) = read_data(p, conn, data.len());
    c.expect(
        "3,000 bytes (three segments) come back exactly",
        echoed == data,
        true,
    );
    p.send(conn, &[stream::SHUTDOWN], &[]).expect("shutdown");
    c.expect(
        "after our FIN, the peer's: CLOSE Ok, and the channel closes",
        (read_close(p, conn), reply(p, conn).map(|_| ())),
        (Some(Status::Ok), Err(AxiomError::PeerClosed)),
    );
    p.close(conn).expect("close");
    wait_idle(p, ch);
    let counters = connections(p, ch).counters;
    c.expect(
        "one connection opened and established, nothing retransmitted or invalid",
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
    let (opened, conn) = open(p, ch, PEER, LOSSY, TIMEOUT);
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"lost once, sent twice");
    let (echoed, _) = read_data(p, conn, 21);
    c.expect(
        "a segment the peer drops is retransmitted, and arrives whole",
        (&echoed[..], connections(p, ch).counters.retransmissions),
        (&b"lost once, sent twice"[..], 1),
    );
    p.send(conn, &[stream::SHUTDOWN], &[]).expect("shutdown");
    assert_eq!(read_close(p, conn), Some(Status::Ok));
    p.close(conn).expect("close");
}

fn backpressure(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, PEER, BULK, TIMEOUT);
    assert_eq!(opened.status, Status::Ok);
    // Not reading: the channel fills, then the receive buffer.
    idle(100);
    let received = connections(p, ch)
        .connections
        .iter()
        .flatten()
        .find(|entry| entry.remote_port == BULK)
        .map(|entry| entry.received);
    c.expect(
        "an unread transfer stops at the channel and buffer (4 x 255 + 4,096 bytes)",
        received,
        Some(4 * stream::MAX_DATA as u32 + 4096),
    );
    let (data, close) = read_data(p, conn, 10_000);
    let expected: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
    c.expect(
        "reading lets all 10,000 bytes through, in order",
        data == expected,
        true,
    );
    c.expect(
        "then the peer closes",
        close.or_else(|| read_close(p, conn)),
        Some(Status::Ok),
    );
    p.close(conn).expect("close");
}

fn failures(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (opened, conn) = open(p, ch, PEER, 9999, TIMEOUT);
    c.expect(
        "a refused port is Refused, and its channel closed",
        (opened.status, reply_closed(p, conn)),
        (Status::Refused, true),
    );
    let start = clock::ticks();
    let (opened, conn) = open(p, ch, PEER, SILENT, 300);
    c.expect(
        "a silent port times out by the request's deadline",
        (
            opened.status,
            clock::ticks() - start >= 300,
            reply_closed(p, conn),
        ),
        (Status::TimedOut, true, true),
    );
    let (opened, conn) = open(p, ch, PEER, RESET, TIMEOUT);
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"x");
    c.expect(
        "a reset ends the connection with Reset",
        read_close(p, conn),
        Some(Status::Reset),
    );
    p.close(conn).expect("close");
    let before = connections(p, ch).counters.invalid;
    let (opened, conn) = open(p, ch, PEER, INVALID, TIMEOUT);
    assert_eq!(opened.status, Status::Ok);
    send_data(p, conn, b"go");
    let (data, close) = read_data(p, conn, 3);
    c.expect(
        "invalid segments are dropped and counted; the connection carries on",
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
    c.expect(
        "refused, timed out, and reset are counted",
        (counters.refused, counters.timed_out, counters.reset),
        (1, 1, 1),
    );
}

/// Whether the connection's channel was closed by the service.
fn reply_closed(p: &mut Proxy, conn: Handle) -> bool {
    let closed = reply(p, conn) == Err(AxiomError::PeerClosed);
    p.close(conn).expect("close");
    closed
}

fn limits(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (first, a) = open(p, ch, PEER, ECHO, TIMEOUT);
    let (second, b) = open(p, ch, PEER, ECHO, TIMEOUT);
    let (third, extra) = open(p, ch, PEER, ECHO, TIMEOUT);
    c.expect(
        "two connections at once; a third is Busy",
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
    c.expect(
        "and both carry their own data",
        (read_data(p, a, 5).0, read_data(p, b, 6).0),
        (b"first".to_vec(), b"second".to_vec()),
    );
    let aborted = connections(p, ch).counters.aborted;
    p.close(a).expect("close");
    p.close(b).expect("close");
    idle(10);
    wait_idle(p, ch);
    c.expect(
        "closing them aborts both, and frees every slot",
        connections(p, ch).counters.aborted - aborted,
        2,
    );
}

fn zero_window(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    // A peer whose window stays closed: the send buffer fills, then the
    // channel, and the client's send is Busy.
    let (opened, conn) = open(p, ch, PEER, ZERO_WINDOW, TIMEOUT);
    assert_eq!(opened.status, Status::Ok);
    let mut message = alloc::vec![stream::DATA];
    message.extend_from_slice(&[b'z'; 250]);
    let mut accepted = 0;
    let busy = loop {
        match p.send(conn, &message, &[]) {
            Ok(()) => accepted += 1,
            Err(error) => break error,
        }
        idle(2);
        assert!(accepted < 100, "never Busy");
    };
    c.expect(
        "a closed window fills the 4,096-byte buffer and the channel: sends become Busy",
        (accepted, busy),
        (4096 / 250 + 4, AxiomError::Busy),
    );
    // The service cannot see this channel close while its send buffer is
    // full: the probes of the closed window end the connection (TimedOut)
    // in about 31 s, or the service stops first.
    p.close(conn).expect("close");
}
