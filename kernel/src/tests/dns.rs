//! `test-dns`: DHCP and DNS in the network service (M21, ADR 0025), driven
//! from ring 3 through a syscall proxy speaking its protocol, against
//! `netpeer`'s DHCP server (a 20 s lease for this case) and DNS server for
//! `axiom.test` (ADR 0023).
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
//!   another client's.
//! - **Counters:** every DHCP and DNS counter has its exact value.
//! - **Leaks:** stopping the service closes its clients' channels, and
//!   every count returns to its baseline.

use abi::{AxiomError, Handle, Rights};
use net_protocol::{DhcpCounters, DhcpState, DnsCounters, Problem, Request, ResolveReply, Status};

use crate::process::services::{self, Service};
use crate::scheduler::clock;
use crate::tests::counts;
use crate::tests::netclient::{
    ADDRESS, Checks, PATIENCE, PEER, config, connected, encode, idle, ping, reply, resolve,
    wait_configured,
};
use crate::tests::proxy::Proxy;

/// The lease the harness gives `netpeer` for this case (`--lease 20`).
const LEASE: u32 = 20;

pub fn run() {
    let baseline = counts();
    let mut c = Checks {
        case: "dns",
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
        dhcp(&mut c, &mut p, ch);
        lookups(&mut c, &mut p, ch);
        refusals(&mut c, &mut p, ch);
        clients(&mut c, &mut p, entry, ch);
        counters(&mut c, &mut p, ch);
        renewal(&mut c, &mut p, ch);
        services::stop(Service::Network).expect("stop");
        c.expect(
            "stopping the service closes its clients' channels",
            reply(&mut p, ch).map(|_| ()),
            Err(AxiomError::PeerClosed),
        );
    }
    c.expect("every count is back at its baseline", counts(), baseline);
    crate::console::println!("test dns: {} checks passed", c.passed);
}

fn dhcp(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let reply = wait_configured(p, ch);
    c.expect(
        "DHCP gives the address, prefix, router, DNS and DHCP servers, and lease",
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
    c.expect(
        "in one exchange",
        reply.dhcp,
        DhcpCounters {
            discovers: 1,
            offers: 1,
            requests: 1,
            acks: 1,
            ..DhcpCounters::default()
        },
    );
    c.expect(
        "and the address works: the peer answers a ping",
        ping(p, ch, PEER, 1, b"x").status,
        Status::Ok,
    );
}

/// What a lookup is checked on.
fn found(reply: ResolveReply) -> (Status, [u8; 4], bool) {
    (reply.status, reply.address, reply.cached)
}

fn lookups(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let first = resolve(p, ch, "peer.axiom.test");
    c.expect(
        "a name resolves, with its TTL",
        (found(first), first.ttl),
        ((Status::Ok, PEER, false), 60),
    );
    c.expect(
        "a second lookup, in another case, comes from the cache",
        found(resolve(p, ch, "Peer.AXIOM.test")),
        (Status::Ok, PEER, true),
    );
    c.expect(
        "a CNAME is followed to its address",
        found(resolve(p, ch, "alias.axiom.test")),
        (Status::Ok, PEER, false),
    );
    c.expect(
        "a response with another ID is ignored, and the right one taken",
        found(resolve(p, ch, "mismatch.axiom.test")),
        (Status::Ok, [10, 0, 2, 40], false),
    );
    let short = resolve(p, ch, "short.axiom.test");
    c.expect(
        "a 1-second answer",
        (found(short), short.ttl),
        ((Status::Ok, [10, 0, 2, 30], false), 1),
    );
    c.expect(
        "is cached for its TTL",
        found(resolve(p, ch, "short.axiom.test")),
        (Status::Ok, [10, 0, 2, 30], true),
    );
    idle(150);
    c.expect(
        "and asked for again once it expires",
        found(resolve(p, ch, "short.axiom.test")),
        (Status::Ok, [10, 0, 2, 30], false),
    );
}

fn refusals(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let failure = |reply: ResolveReply| (reply.status, reply.problem);
    c.expect(
        "a name that does not exist, one without an address, and a failing server",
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
    c.expect(
        "truncated, oversized, and compression-loop responses are refused",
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
    c.expect(
        "a server that never answers times out (after three sends)",
        (silent.status, clock::ticks() - start >= 300),
        (Status::TimedOut, true),
    );
    c.expect(
        "invalid names are refused without a query",
        [
            resolve(p, ch, "a..b").status,
            resolve(p, ch, "under_score.test").status,
            resolve(p, ch, "-dash.test").status,
            resolve(p, ch, "").status,
        ],
        [Status::BadRequest; 4],
    );
}

fn clients(c: &mut Checks, p: &mut Proxy, entry: Handle, ch: Handle) {
    let (mut p2, handles) = Proxy::new(&[(
        services::connect(Service::Network).expect("entry"),
        Rights::WRITE,
    )]);
    let ch2 = connected(&mut p2, handles[0]).expect("connect");
    let slow = Request::Resolve {
        timeout: 200,
        name: b"silent.axiom.test",
    };
    p.send(ch, &encode(&slow), &[]).expect("send");
    c.expect(
        "a lookup waiting on a silent server does not hold up another client's",
        (
            found(resolve(&mut p2, ch2, "alias.axiom.test")),
            p.wait_any(&[ch], 0),
        ),
        ((Status::Ok, PEER, true), Err(AxiomError::TimedOut)),
    );
    c.expect(
        "and it times out on its own",
        reply(p, ch)
            .ok()
            .and_then(|bytes| ResolveReply::decode(&bytes))
            .map(|reply| reply.status),
        Some(Status::TimedOut),
    );
    p2.close(ch2).expect("close");
    drop(p2);
    let _ = entry;
}

fn counters(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    c.expect(
        "every DNS counter is exact",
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
    c.expect(
        "the lease is renewed at T1, and the address kept",
        (
            renewed.state,
            renewed.address,
            renewed.dhcp.renewals,
            renewed.remaining > LEASE / 2,
        ),
        (DhcpState::Bound, ADDRESS, 1, true),
    );
}
