//! `test-route`: routing. The network service sends everything off the
//! local network to the router DHCP gave, on the hermetic network:
//! `netpeer` is the router (`10.0.2.2`), with one host behind it
//! (`192.0.2.80`), which is also the DNS server this session's lease names.
//! Driven from ring 3 through a syscall proxy.
//!
//! - **Off the network, through the router:** the far host answers a
//!   ping, a lookup (sent to it as the DNS server), and a TCP echo, while
//!   ARP only ever asks for the router. An off-link address with nothing
//!   behind the router times out (the peer logs it reached the router).
//! - **On the network, directly:** a silent on-link host is asked for
//!   with ARP and is unreachable; nothing for it goes to the router.
//! - **No route:** our own address, the network's broadcast address,
//!   loopback, and multicast; nothing is sent for them.
//! - The harness checks the peer's side: every IPv4 frame went to the
//!   router's MAC, no ARP request named an off-link address, and nothing
//!   on-link reached the router.
//! - **Leaks:** every count returns to its baseline once the service
//!   stops.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use net_protocol::{ArpState, DhcpState, Status, stream};

use crate::process::services::{self, Service};
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::netclient::{
    ADDRESS, Destination, Echo, PEER, PEER_MAC, connected, open, ping, read_close, read_data,
    reply, resolve, send_data, status, wait_configured,
};
use crate::tests::proxy::Proxy;

use super::low_byte;

/// The host behind the router (TEST-NET-1).
const FAR: [u8; 4] = [192, 0, 2, 80];
const ECHO: u16 = 7;
const TIMEOUT: u16 = 500;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("route");

    c.check("the network service starts with the device")
        .equals(services::start(Service::Network).map_err(|_| ()), Ok(true));

    let entry = services::connect(Service::Network).expect("connect endpoint");
    {
        let (mut p, handles) = Proxy::for_version(abi::version::CURRENT, &[(entry, Rights::WRITE)]);
        let ch = connected(&mut p, handles[0]).expect("connect");
        let lease = wait_configured(&mut p, ch);

        c.check("DHCP gives the router, and a DNS server off the local network")
            .equals(
                (lease.state, lease.address, lease.router, lease.dns),
                (DhcpState::Bound, ADDRESS, PEER, FAR),
            );

        off_link(&mut c, &mut p, ch);
        on_link(&mut c, &mut p, ch);
        no_route(&mut c, &mut p, ch);

        services::stop(Service::Network).expect("stop");
        c.check("stopping the service closes its clients' channels")
            .equals(reply(&mut p, ch).map(|_| ()), Err(AxiomError::PeerClosed));
    }

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

/// The ARP entries' addresses and states.
fn arp(p: &mut Proxy, ch: Handle) -> alloc::vec::Vec<([u8; 4], ArpState)> {
    status(p, ch)
        .arp
        .iter()
        .flatten()
        .map(|entry| (entry.address, entry.state))
        .collect()
}

fn off_link(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let reply = ping(
        p,
        ch,
        Echo {
            to: FAR,
            seq: 1,
            data: b"through the router",
        },
    );

    c.check("a ping to the far host is answered").equals(
        (reply.status, reply.seq, reply.matched),
        (Status::Ok, 1, true),
    );
    let after = status(p, ch);
    c.check("ARP asked once, for the router only").equals(
        (
            after.counters.arp_requests,
            arp(p, ch),
            after.arp[0].map(|entry| entry.mac),
        ),
        (1, alloc::vec![(PEER, ArpState::Reachable)], Some(PEER_MAC)),
    );

    let far = resolve(p, ch, "far.axiom.test");
    let peer = resolve(p, ch, "peer.axiom.test");
    c.check("lookups go to the DNS server behind the router")
        .equals(
            (far.status, far.address, peer.status, peer.address),
            (Status::Ok, FAR, Status::Ok, PEER),
        );

    let (opened, conn) = open(p, ch, Destination::new(FAR, ECHO, TIMEOUT));
    c.check("a TCP connection to the far host opens")
        .equals(opened.status, Status::Ok);

    let data: alloc::vec::Vec<u8> = (0..2000).map(|i| low_byte(i % 253)).collect();
    send_data(p, conn, &data);
    let (echoed, _) = read_data(p, conn, data.len());
    c.check("2,000 bytes come back from it exactly")
        .equals(echoed == data, true);

    p.send_native(conn, &stream::shutdown(), &[])
        .expect("shutdown");
    c.check("and it closes cleanly")
        .equals(read_close(p, conn), Some(Status::Ok));
    p.close(conn).expect("close");

    let requests = status(p, ch).counters.arp_requests;
    c.check("an off-link address with nothing behind the router times out")
        .equals(
            ping(
                p,
                ch,
                Echo {
                    to: [198, 51, 100, 1],
                    seq: 2,
                    data: b"",
                },
            )
            .status,
            Status::TimedOut,
        );
    c.check("after all that, still one ARP request, and only the router known")
        .equals(
            (status(p, ch).counters.arp_requests, arp(p, ch)),
            (requests, alloc::vec![(PEER, ArpState::Reachable)]),
        );
}

fn on_link(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let silent = [10, 0, 2, 3];
    let before = status(p, ch).counters.arp_requests;
    let reply = ping(
        p,
        ch,
        Echo {
            to: silent,
            seq: 3,
            data: b"x",
        },
    );

    c.check("a silent on-link host is asked for, not routed: unreachable after 3 ARP requests")
        .equals(
            (
                reply.status,
                status(p, ch).counters.arp_requests - before,
                arp(p, ch).contains(&(silent, ArpState::Failed)),
            ),
            (Status::Unreachable, 3, true),
        );
}

fn no_route(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let sent = status(p, ch).counters.sent;

    c.check("our own address, the broadcast address, loopback, and multicast have no route")
        .equals(
            [
                ping(
                    p,
                    ch,
                    Echo {
                        to: ADDRESS,
                        seq: 4,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: [10, 0, 2, 255],
                        seq: 5,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: [127, 0, 0, 1],
                        seq: 6,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: [224, 0, 0, 1],
                        seq: 7,
                        data: b"",
                    },
                )
                .status,
            ],
            [Status::NoRoute; 4],
        );

    c.check("and nothing was sent for them")
        .equals(status(p, ch).counters.sent, sent);
}
