//! `test-dns`: DHCP and DNS in the network service, driven from ring 3
//! through a syscall proxy speaking its protocol, against `netpeer`'s DHCP
//! server (a 20 s lease for this case) and DNS server for `axiom.test`.
//!
//! - **DHCP:** the interface gets `10.0.2.15/24`, the router, DNS, and
//!   DHCP servers, and the lease, in one exchange; pings work at that
//!   address; the lease is renewed at T1 (10 s), by unicast.
//! - **DNS:** answers, CNAMEs, the cache (and names compared without
//!   case), TTL expiry, `NXDOMAIN`, no address, server failure, and the
//!   refusals: truncated, oversized, and compression-loop responses, a
//!   response with another ID (ignored; the right one is taken), and a
//!   server that never answers (three sends, then `TimedOut`). Invalid
//!   names are refused without a query.
//! - **Clients:** a lookup waiting on a silent server does not hold up
//!   another client's, and a request behind it waits.
//! - **Counters:** every DHCP and DNS counter has its exact value.
//! - **Leaks:** stopping the service closes its clients' channels, and
//!   every count returns to its baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::{AxiomError, Handle, Rights};
use net_protocol::{
    DhcpCounters, DhcpState, DnsCounters, Problem, Reply, Request, ResolveReply, Status,
    StatusReply,
};

use crate::process::services::{self, Service};
use crate::scheduler::clock;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::netclient::{
    ADDRESS, Echo, PATIENCE, PEER, config, connected, encode, idle, ping, reply, resolve,
    wait_configured,
};
use crate::tests::proxy::Proxy;

/// The lease the harness gives `netpeer` for this case (`--lease 20`).
const LEASE: u32 = 20;

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("dns");

    c.check("the network service starts with the device")
        .equals(services::start(Service::Network).map_err(|_| ()), Ok(true));

    let entry = services::connect(Service::Network).expect("connect endpoint");
    {
        let (mut p, handles) = Proxy::for_version(abi::version::CURRENT, &[(entry, Rights::WRITE)]);
        let entry = handles[0];
        let ch = connected(&mut p, entry).expect("connect");

        dhcp(&mut c, &mut p, ch);
        lookups(&mut c, &mut p, ch);
        refusals(&mut c, &mut p, ch);
        clients(&mut c, &mut p, ch);
        counters(&mut c, &mut p, ch);
        renewal(&mut c, &mut p, ch);

        services::stop(Service::Network).expect("stop");
        c.check("stopping the service closes its clients' channels")
            .equals(reply(&mut p, ch).map(|_| ()), Err(AxiomError::PeerClosed));
    }

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

fn dhcp(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let reply = wait_configured(p, ch);

    c.check("DHCP gives the address, prefix, router, DNS and DHCP servers, and lease")
        .equals(
            (
                reply.state,
                reply.address,
                reply.prefix,
                reply.router,
                reply.dns,
                reply.server,
                reply.lease,
            ),
            (DhcpState::Bound, ADDRESS, 24, PEER, PEER, PEER, LEASE),
        );
    c.check("in one exchange").equals(
        reply.dhcp,
        DhcpCounters {
            discovers: 1,
            offers: 1,
            requests: 1,
            acks: 1,
            ..DhcpCounters::default()
        },
    );
    c.check("and the address works: the peer answers a ping")
        .equals(
            ping(
                p,
                ch,
                Echo {
                    to: PEER,
                    seq: 1,
                    data: b"x",
                },
            )
            .status,
            Status::Ok,
        );
}

/// What a lookup is checked on.
fn found(reply: ResolveReply) -> (Status, [u8; 4], bool) {
    (reply.status, reply.address, reply.cached)
}

fn lookups(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let first = resolve(p, ch, "peer.axiom.test");

    c.check("a name resolves, with its TTL")
        .equals((found(first), first.ttl), ((Status::Ok, PEER, false), 60));
    c.check("a second lookup, in another case, comes from the cache")
        .equals(
            found(resolve(p, ch, "Peer.AXIOM.test")),
            (Status::Ok, PEER, true),
        );
    c.check("a CNAME is followed to its address").equals(
        found(resolve(p, ch, "alias.axiom.test")),
        (Status::Ok, PEER, false),
    );
    c.check("a response with another ID is ignored, and the right one taken")
        .equals(
            found(resolve(p, ch, "mismatch.axiom.test")),
            (Status::Ok, [10, 0, 2, 40], false),
        );
    let short = resolve(p, ch, "short.axiom.test");

    c.check("a 1-second answer").equals(
        (found(short), short.ttl),
        ((Status::Ok, [10, 0, 2, 30], false), 1),
    );
    c.check("is cached for its TTL").equals(
        found(resolve(p, ch, "short.axiom.test")),
        (Status::Ok, [10, 0, 2, 30], true),
    );

    idle(150);
    c.check("and asked for again once it expires").equals(
        found(resolve(p, ch, "short.axiom.test")),
        (Status::Ok, [10, 0, 2, 30], false),
    );
}

fn refusals(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let failure = |reply: ResolveReply| (reply.status, reply.problem);

    c.check("a name that does not exist, one without an address, and a failing server")
        .equals(
            [
                failure(resolve(p, ch, "nope.axiom.test")),
                failure(resolve(p, ch, "empty.axiom.test")),
                failure(resolve(p, ch, "servfail.axiom.test")),
            ],
            [
                (Status::NotFound, Problem::None),
                (Status::NoAddress, Problem::None),
                (Status::ServerFailure, Problem::None),
            ],
        );
    c.check("truncated, oversized, and compression-loop responses are refused")
        .equals(
            [
                failure(resolve(p, ch, "truncated.axiom.test")),
                failure(resolve(p, ch, "oversized.axiom.test")),
                failure(resolve(p, ch, "cyclic.axiom.test")),
            ],
            [
                (Status::BadResponse, Problem::Truncated),
                (Status::BadResponse, Problem::Oversized),
                (Status::BadResponse, Problem::Malformed),
            ],
        );

    let start = clock::ticks();
    let silent = resolve(p, ch, "silent.axiom.test");
    c.check("a server that never answers times out (after three sends)")
        .equals(
            (silent.status, clock::ticks() - start >= 300),
            (Status::TimedOut, true),
        );

    c.check("invalid names are refused without a query").equals(
        [
            resolve(p, ch, "a..b").status,
            resolve(p, ch, "under_score.test").status,
            resolve(p, ch, "-dash.test").status,
            invalid_empty_name(p, ch),
        ],
        [Status::BadRequest; 4],
    );
}

fn invalid_empty_name(p: &mut Proxy, ch: Handle) -> Status {
    // The encoder refuses an empty name, so write the malformed frame directly.
    let request = [2, 0, net_protocol::RESOLVE, 200, 0];
    let bytes = crate::tests::netclient::ask(p, ch, &request).expect("empty name reply");

    ResolveReply::decode(&bytes, 0)
        .expect("decode refusal")
        .status
}

fn clients(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let (mut p2, handles) = Proxy::for_version(
        abi::version::CURRENT,
        &[(
            services::connect(Service::Network).expect("entry"),
            Rights::WRITE,
        )],
    );
    let ch2 = connected(&mut p2, handles[0]).expect("connect");
    let slow = Request::Resolve {
        timeout: 200,
        name: b"silent.axiom.test",
    };

    p.send_native(ch, &encode(&slow), &[]).expect("send");
    p.send_native(ch, &encode(&Request::Status), &[])
        .expect("send without waiting");

    c.check("a lookup waiting on a silent server does not hold up another client's")
        .equals(
            (
                found(resolve(&mut p2, ch2, "alias.axiom.test")),
                p.wait_any(&[ch], 0),
            ),
            ((Status::Ok, PEER, true), Err(AxiomError::TimedOut)),
        );

    c.check("and it times out on its own").equals(
        reply(p, ch)
            .ok()
            .and_then(|bytes| ResolveReply::decode(&bytes, 0).ok())
            .map(|reply| reply.status),
        Some(Status::TimedOut),
    );
    c.check("the request behind it is answered after it")
        .equals(
            reply(p, ch).map(|bytes| StatusReply::decode(&bytes, 0).is_ok()),
            Ok(true),
        );

    p2.close(ch2).expect("close");
    drop(p2);
}

fn counters(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    c.check("every DNS counter is exact").equals(
        config(p, ch).dns_counters,
        DnsCounters {
            // peer, alias, mismatch, short twice, the six failures, and
            // silent: three sends in 400 ticks, two in 200.
            queries: 5 + 6 + 3 + 2,
            answers: 5,
            // Peer in another case, short, and alias for the other client.
            cache_hits: 3,
            mismatched: 1,
            truncated: 1,
            oversized: 1,
            malformed: 1,
            not_found: 1,
            server_failure: 1,
            no_address: 1,
        },
    );
}

fn renewal(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    // T1 is half the lease after it was granted.
    let deadline = clock::ticks() + u64::from(LEASE) * 100 + PATIENCE;
    let renewed = loop {
        let reply = config(p, ch);
        if reply.dhcp.renewals > 0 || clock::ticks() >= deadline {
            break reply;
        }
        idle(50);
    };

    c.check("the lease is renewed at T1, and the address kept")
        .equals(
            (
                renewed.state,
                renewed.address,
                renewed.dhcp.renewals,
                renewed.remaining > LEASE / 2,
            ),
            (DhcpState::Bound, ADDRESS, 1, true),
        );
}
