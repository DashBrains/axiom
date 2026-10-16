//! `test-netd`: the network service (M20, ADR 0024), started as a boot
//! service holding the kernel's `NetDevice` handle, and driven from ring 3
//! through syscall proxies speaking its protocol, against `netpeer` (ADR
//! 0023). Since M21 the address comes from `netpeer`'s DHCP server, and
//! the case waits for it first.
//!
//! - **ARP and ICMP:** a ping to the peer resolves its address once
//!   (cached afterwards); a silent host is unreachable after three ARP
//!   requests; addresses that are not hosts have no route (since M26,
//!   those off the network go through the router: the `route` case); an
//!   echo the peer ignores times out.
//! - **Malformed frames:** on command, the peer sends 14 frames, each
//!   with one defect (bad checksums, fragments, oversized lengths, bad
//!   headers, other addresses and protocols). Each is dropped and counted
//!   by reason, and none is answered.
//! - **The peer's requests:** its ARP request and echo request are
//!   answered.
//! - **The protocol:** malformed requests are refused and the client is
//!   still served; clients are served at once; the 5th connection is
//!   refused; a client that goes away or does not read is dropped.
//! - **The device:** an injected failure is reported (`DeviceFailed`)
//!   without the service spinning, and it recovers once the kernel
//!   re-initializes the device.
//! - **Leaks:** stopping the service closes its clients' channels, and
//!   every count returns to its baseline.

use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use net_protocol::{
    ArpEntry, ArpState, DropReason, MAX_MESSAGE, PING, PingReply, Request, STATUS, Status, VERSION,
};

use crate::console::println;
use crate::devices::net;
use crate::process::services::{self, Service};
use crate::scheduler;
use crate::tests::counts;
use crate::tests::netclient::{
    ADDRESS, Checks, MAC, PEER, PEER_MAC, RW, TIMEOUT, ask, connected, encode, idle, ping, reply,
    status, wait_configured,
};
use crate::tests::proxy::Proxy;

/// What a successful ping is checked on (its time varies).
fn answered(reply: PingReply) -> (Status, u16, u8, u16, bool) {
    (
        reply.status,
        reply.seq,
        reply.ttl,
        reply.length,
        reply.matched,
    )
}

pub fn run() {
    let baseline = counts();
    let mut c = Checks {
        case: "netd",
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
        let entry = handles[0];
        let ch = connected(&mut p, entry).expect("connect");
        arp_and_icmp(&mut c, &mut p, ch);
        malformed(&mut c, &mut p, ch);
        protocol(&mut c, &mut p, ch);
        clients(&mut c, &mut p, entry, ch);
        device(&mut c, &mut p, ch);
        c.expect(
            "the peer is told to quit",
            ping(&mut p, ch, PEER, 99, b"axiom:quit").status,
            Status::Ok,
        );
        services::stop(Service::Network).expect("stop");
        c.expect(
            "stopping the service closes its clients' channels",
            reply(&mut p, ch).map(|_| ()),
            Err(AxiomError::PeerClosed),
        );
    }
    c.expect("every count is back at its baseline", counts(), baseline);
    println!("test netd: {} checks passed", c.passed);
}

fn arp_and_icmp(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    wait_configured(p, ch);
    let first = status(p, ch);
    c.expect(
        "status: the device's MAC, 10.0.2.15/24 from DHCP (two broadcasts), nothing resolved",
        (
            first.mac,
            first.address,
            first.prefix,
            first.device_ok,
            first.arp[0],
            first.counters.sent,
        ),
        (MAC, ADDRESS, 24, true, None, 2),
    );
    c.expect(
        "a ping to the peer is answered",
        answered(ping(p, ch, PEER, 1, b"0123456789abcdefghijklmnopqrstuv")),
        (Status::Ok, 1, 64, 32, true),
    );
    let after = status(p, ch);
    c.expect(
        "ARP resolved the peer with one request",
        (after.counters.arp_requests, after.arp[0]),
        (
            1,
            Some(ArpEntry {
                address: PEER,
                mac: PEER_MAC,
                state: ArpState::Reachable,
            }),
        ),
    );
    c.expect(
        "a second ping uses the cache",
        (
            answered(ping(p, ch, PEER, 2, b"x")),
            status(p, ch).counters.arp_requests,
        ),
        ((Status::Ok, 2, 64, 1, true), 1),
    );
    let silent = [10, 0, 2, 3];
    let reply = ping(p, ch, silent, 3, b"x");
    let after = status(p, ch);
    c.expect(
        "a silent host is unreachable after 3 ARP requests",
        (
            reply.status,
            after.counters.arp_requests,
            after
                .arp
                .iter()
                .flatten()
                .any(|entry| entry.address == silent && entry.state == ArpState::Failed),
        ),
        (Status::Unreachable, 4, true),
    );
    let sent = after.counters.sent;
    c.expect(
        "addresses that are not hosts, and our own, have no route",
        [
            ping(p, ch, [0, 0, 0, 0], 4, b"").status,
            ping(p, ch, [127, 0, 0, 1], 5, b"").status,
            ping(p, ch, ADDRESS, 6, b"").status,
            ping(p, ch, [10, 0, 2, 255], 7, b"").status,
        ],
        [Status::NoRoute; 4],
    );
    c.expect(
        "and nothing was sent for them",
        status(p, ch).counters.sent,
        sent,
    );
    c.expect(
        "an echo the peer does not answer times out",
        ping(p, ch, PEER, 8, b"axiom:silent").status,
        Status::TimedOut,
    );
}

fn malformed(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let before = status(p, ch).counters;
    c.expect(
        "the ping that brings the malformed frames is answered",
        ping(p, ch, PEER, 10, b"axiom:malformed").status,
        Status::Ok,
    );
    let after = status(p, ch).counters;
    let mut dropped = [0u32; DropReason::ALL.len()];
    for (slot, (a, b)) in dropped
        .iter_mut()
        .zip(after.dropped.iter().zip(before.dropped.iter()))
    {
        *slot = a - b;
    }
    let mut expected = [0u32; DropReason::ALL.len()];
    for (reason, count) in [
        (DropReason::NotForUs, 2),
        (DropReason::Unsupported, 2),
        (DropReason::Truncated, 2),
        (DropReason::Malformed, 3),
        (DropReason::Checksum, 2),
        (DropReason::Length, 1),
        (DropReason::Fragment, 2),
    ] {
        expected[reason.index()] = count;
    }
    c.expect(
        "each of the 14 malformed frames is dropped, by reason",
        dropped,
        expected,
    );
    c.expect(
        "and none was answered",
        (
            after.echo_answered - before.echo_answered,
            after.arp_replies - before.arp_replies,
            after.received - before.received,
        ),
        (0, 0, 15),
    );
    c.expect(
        "the peer's ARP request and echo request are answered",
        ping(p, ch, PEER, 11, b"axiom:ping-me").status,
        Status::Ok,
    );
    let answered = status(p, ch).counters;
    c.expect(
        "and counted",
        (
            answered.arp_replies - after.arp_replies,
            answered.echo_answered - after.echo_answered,
        ),
        (1, 1),
    );
}

fn protocol(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let mut long = encode(&Request::Ping {
        to: PEER,
        seq: 1,
        timeout: 10,
        data: &[],
    });
    long.resize(long.len() + net_protocol::MAX_PING_DATA + 1, 0);
    c.expect(
        "requests of another version, short, or too long are refused",
        [
            ask(p, ch, &[2, STATUS]),
            ask(p, ch, &[VERSION, PING, 10, 0]),
            ask(p, ch, &long),
            ask(p, ch, &[VERSION, 42]),
            ask(p, ch, &[]),
        ],
        [
            Ok(net_protocol::refusal(STATUS, Status::Unsupported).to_vec()),
            Ok(net_protocol::refusal(PING, Status::BadRequest).to_vec()),
            Ok(net_protocol::refusal(PING, Status::BadRequest).to_vec()),
            Ok(net_protocol::refusal(42, Status::BadRequest).to_vec()),
            Ok(net_protocol::refusal(0, Status::BadRequest).to_vec()),
        ],
    );
    let (a, b) = p.channel().expect("channel");
    p.send(ch, &encode(&Request::Status), &[(b, RW)])
        .expect("send");
    // Transfer copies: the service holds the only other reference now.
    p.close(b).expect("close");
    c.expect(
        "a request carrying a handle is refused, and the handle closed",
        (reply(p, ch), reply(p, a).map(|_| ())),
        (
            Ok(net_protocol::refusal(STATUS, Status::BadRequest).to_vec()),
            Err(AxiomError::PeerClosed),
        ),
    );
    p.close(a).expect("close");
    c.expect("the client is still served", status(p, ch).device_ok, true);
}

fn clients(c: &mut Checks, p: &mut Proxy, entry: Handle, ch: Handle) {
    // A second process's client is answered while the first waits for ARP.
    let (mut p2, handles) = Proxy::new(&[(
        services::connect(Service::Network).expect("entry"),
        Rights::WRITE,
    )]);
    let ch2 = connected(&mut p2, handles[0]).expect("connect");
    let slow = Request::Ping {
        to: [10, 0, 2, 4],
        seq: 20,
        timeout: TIMEOUT,
        data: b"",
    };
    p.send(ch, &encode(&slow), &[]).expect("send");
    c.expect(
        "two clients are served at once",
        (
            ping(&mut p2, ch2, PEER, 21, b"x").status,
            p.wait_any(&[ch], 0),
        ),
        (Status::Ok, Err(AxiomError::TimedOut)),
    );
    c.expect(
        "and the first gets its answer later",
        reply(p, ch)
            .ok()
            .and_then(|bytes| PingReply::decode(&bytes))
            .map(|r| r.status),
        Some(Status::Unreachable),
    );

    // Four clients at once (ch, ch2, and two more; the wait set also holds
    // two TCP connections since M22); the 5th is refused.
    let mut more: Vec<Handle> = (0..2)
        .map(|_| connected(p, entry).expect("connect"))
        .collect();
    for &channel in &more {
        assert!(status(p, channel).device_ok);
    }
    let seventh = connected(p, entry).expect("connect");
    c.expect(
        "a 5th connection is refused",
        reply(p, seventh).map(|_| ()),
        Err(AxiomError::PeerClosed),
    );
    p.close(seventh).expect("close");

    // A client that leaves with a ping in progress cancels it.
    let leaving = more.pop().expect("a client");
    let request = Request::Ping {
        to: [10, 0, 2, 5],
        seq: 22,
        timeout: TIMEOUT,
        data: b"",
    };
    p.send(leaving, &encode(&request), &[]).expect("send");
    p.close(leaving).expect("close");
    idle(200);
    c.expect(
        "a client that left with a ping in progress is dropped",
        connected(p, entry).map(|channel| {
            let served = status(p, channel).device_ok;
            more.push(channel);
            served
        }),
        Ok(true),
    );

    // A client that does not read its replies is disconnected.
    let deaf = more.pop().expect("a client");
    for _ in 0..4 {
        p.send(deaf, &encode(&Request::Status), &[]).expect("send");
    }
    // Its queue now holds 4 replies; the 5th request's reply has no room.
    idle(20);
    p.send(deaf, &encode(&Request::Status), &[]).expect("send");
    idle(20);
    let mut replies = 0;
    let end = loop {
        match p.receive(deaf, MAX_MESSAGE, 0) {
            Ok(_) => replies += 1,
            Err(error) => break error,
        }
    };
    c.expect(
        "a client that does not read is disconnected after 4 replies",
        (replies, end),
        (4, AxiomError::PeerClosed),
    );
    p.close(deaf).expect("close");
    for channel in more {
        p.close(channel).expect("close");
    }
    p2.close(ch2).expect("close");
    drop(p2);
    c.expect(
        "the first client is still served",
        ping(p, ch, PEER, 23, b"x").status,
        Status::Ok,
    );
}

fn device(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let netd = crate::process::thread_slot(services::process(Service::Network).expect("netd"))
        .expect("netd's thread");
    let quiet = |ticks: u64| {
        let before = scheduler::switch_ins(netd);
        idle(ticks);
        scheduler::switch_ins(netd) - before
    };
    // Waiting on a working device, the service is woken to poll it.
    let polling = quiet(20);
    net::inject(virtio_net::Fault::BogusReceive);
    idle(5);
    c.expect(
        "a device failure is reported to pings, and in the status",
        (ping(p, ch, PEER, 30, b"x").status, status(p, ch).device_ok),
        (Status::DeviceFailed, false),
    );
    let failed = quiet(20);
    c.expect(
        "a failed device does not keep the service busy",
        (polling >= 10, failed <= 2),
        (true, true),
    );
    net::reinitialize().expect("reinitialize");
    idle(PROBE_WAIT);
    c.expect(
        "once the kernel re-initializes the device, the service recovers",
        (ping(p, ch, PEER, 31, b"x").status, status(p, ch).device_ok),
        (Status::Ok, true),
    );
}

/// Ticks for the service to probe a failed device again (its probe
/// interval, and some).
const PROBE_WAIT: u64 = 120;
