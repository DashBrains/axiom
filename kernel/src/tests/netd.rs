//! `test-netd`: the network service, started as a boot service holding the
//! kernel's `NetDevice` handle, and driven from ring 3 through syscall
//! proxies speaking its protocol, against `netpeer`. The address comes from
//! `netpeer`'s DHCP server, and the case waits for it first.
//!
//! - **ARP and ICMP:** a ping to the peer resolves its address once
//!   (cached afterwards); a silent host is unreachable after three ARP
//!   requests; addresses that are not hosts have no route (those off the
//!   network go through the router: the `route` case); an echo the peer
//!   ignores times out.
//! - **Malformed frames:** on command, the peer sends 14 frames, each
//!   with one defect (bad checksums, fragments, oversized lengths, bad
//!   headers, other addresses and protocols). Each is dropped and counted
//!   by reason, and none is answered.
//! - **The peer's requests:** its ARP request and echo request are
//!   answered.
//! - **The protocol:** malformed requests are refused and the client is
//!   still served; clients are served at once; the 5th connection is
//!   refused; a client that goes away or does not read is dropped; one that
//!   always has a request ready holds up nothing; a request behind one in
//!   progress waits; an event of a wait that is out of date is ignored;
//!   frames come before the clients of the same wait; a
//!   connect that sends something other than a readable channel is refused
//!   and stops nothing.
//! - **The device:** an injected failure is reported (`DeviceFailed`)
//!   without the service spinning, and it recovers once the kernel
//!   re-initializes the device.
//! - **The end of the service:** a request it had not read has an unknown
//!   outcome, a later one finds no peer, and every count returns to its
//!   baseline.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

use abi::channel::{PEER_HAS_NO_READER, QUEUE_MESSAGES};
use abi::{AxiomError, Handle, Rights};
use alloc::vec::Vec;
use net_protocol::{
    ArpEntry, ArpState, DropReason, Hello, HelloStatus, MAX_MESSAGE, OpenReply, PING, PingReply,
    Reply, Request, STATUS, Status, StatusReply, VERSION,
};

use crate::devices::net;
use crate::objects;
use crate::process::services::{self, Service};
use crate::scheduler;
use crate::tests::checks::Checks;
use crate::tests::counts;
use crate::tests::held_service::HeldService;
use crate::tests::msg::{copying, create_pair, moving, query};
use crate::tests::netclient::{
    ADDRESS, Destination, Echo, MAC, PATIENCE, PEER, PEER_MAC, RW, TIMEOUT, ask, connected, encode,
    idle, open, ping, read_data, receive_hello, reply, send_data, send_hello, status,
    stream_channel, wait_configured,
};
use crate::tests::proxy::Proxy;
use crate::tests::service_ipc::{await_asleep, await_handle_count, queued};

/// Handles of the service with one client: its connect endpoint, the device, its
/// wait set, and the client's channel.
const IDLE_HANDLES: usize = 4;

/// The service's entry endpoint, the client channel connected through it,
/// and a directory (a handle that is not a channel).
#[derive(Clone, Copy)]
struct Session {
    entry: Handle,
    ch: Handle,
    directory: Handle,
}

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

pub(super) fn run() {
    let baseline = counts();
    let mut c = Checks::new("netd");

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
        let (entry, directory) = (handles[0], handles[1]);
        let ch = connected(&mut p, entry).expect("connect");

        arp_and_icmp(&mut c, &mut p, ch);
        malformed(&mut c, &mut p, ch);
        let session = Session {
            entry,
            ch,
            directory,
        };
        protocol(&mut c, &mut p, session);
        not_channels(&mut c, &mut p, session);
        admission(&mut c, &mut p, session);
        clients(&mut c, &mut p, session);
        busy_client(&mut c, &mut p, session);
        in_progress(&mut c, &mut p, session);
        out_of_date(&mut c, &mut p, session);
        frames_first(&mut c, &mut p, session);
        largest_reply(&mut c, &mut p, session);
        device(&mut c, &mut p, ch);

        c.check("the peer is told to quit").equals(
            ping(
                &mut p,
                ch,
                Echo {
                    to: PEER,
                    seq: 99,
                    data: b"axiom:quit",
                },
            )
            .status,
            Status::Ok,
        );

        let request = encode(&Request::Status);
        c.check("service death leaves a committed network request's outcome unknown")
            .equals(
                super::service_ipc::stop::call(&mut p, Service::Network, (ch, &request)),
                Err(AxiomError::OutcomeUnknown),
            );
        p.start_service_call(ch, (&request, &[], PATIENCE));
        c.check("a later network request finds no peer")
            .equals(p.finish_service_call(), Err(AxiomError::PeerClosed));
    }

    c.check("every count is back at its baseline")
        .equals(counts(), baseline);
    c.finish();
}

fn arp_and_icmp(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    wait_configured(p, ch);

    let first = status(p, ch);
    c.check("status: the device's MAC, 10.0.2.15/24 from DHCP (two broadcasts), nothing resolved")
        .equals(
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
    c.check("a ping to the peer is answered").equals(
        answered(ping(
            p,
            ch,
            Echo {
                to: PEER,
                seq: 1,
                data: b"0123456789abcdefghijklmnopqrstuv",
            },
        )),
        (Status::Ok, 1, 64, 32, true),
    );
    let after = status(p, ch);
    c.check("ARP resolved the peer with one request").equals(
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
    c.check("a second ping uses the cache").equals(
        (
            answered(ping(
                p,
                ch,
                Echo {
                    to: PEER,
                    seq: 2,
                    data: b"x",
                },
            )),
            status(p, ch).counters.arp_requests,
        ),
        ((Status::Ok, 2, 64, 1, true), 1),
    );

    let silent = [10, 0, 2, 3];
    let reply = ping(
        p,
        ch,
        Echo {
            to: silent,
            seq: 3,
            data: b"x",
        },
    );
    let after = status(p, ch);
    c.check("a silent host is unreachable after 3 ARP requests")
        .equals(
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
    c.check("addresses that are not hosts, and our own, have no route")
        .equals(
            [
                ping(
                    p,
                    ch,
                    Echo {
                        to: [0, 0, 0, 0],
                        seq: 4,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: [127, 0, 0, 1],
                        seq: 5,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: ADDRESS,
                        seq: 6,
                        data: b"",
                    },
                )
                .status,
                ping(
                    p,
                    ch,
                    Echo {
                        to: [10, 0, 2, 255],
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

    c.check("an echo the peer does not answer times out")
        .equals(
            ping(
                p,
                ch,
                Echo {
                    to: PEER,
                    seq: 8,
                    data: b"axiom:silent",
                },
            )
            .status,
            Status::TimedOut,
        );
}

fn malformed(c: &mut Checks, p: &mut Proxy, ch: Handle) {
    let before = status(p, ch).counters;

    c.check("the ping that brings the malformed frames is answered")
        .equals(
            ping(
                p,
                ch,
                Echo {
                    to: PEER,
                    seq: 10,
                    data: b"axiom:malformed",
                },
            )
            .status,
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

    c.check("each of the 14 malformed frames is dropped, by reason")
        .equals(dropped, expected);
    c.check("and none was answered").equals(
        (
            after.echo_answered - before.echo_answered,
            after.arp_replies - before.arp_replies,
            after.received - before.received,
        ),
        (0, 0, 15),
    );
    c.check("the peer's ARP request and echo request are answered")
        .equals(
            ping(
                p,
                ch,
                Echo {
                    to: PEER,
                    seq: 11,
                    data: b"axiom:ping-me",
                },
            )
            .status,
            Status::Ok,
        );

    let answered = status(p, ch).counters;
    c.check("and counted").equals(
        (
            answered.arp_replies - after.arp_replies,
            answered.echo_answered - after.echo_answered,
        ),
        (1, 1),
    );
}

fn protocol(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session { entry, ch, .. } = session;
    let mut long = encode(&Request::Ping {
        to: PEER,
        seq: 1,
        timeout: 10,
        data: &[],
    });
    long.resize(long.len() + net_protocol::MAX_PING_DATA + 1, 0);

    c.check(
        "correlated requests distinguish bad fields, unknown operations, and HELLO on a client",
    )
    .equals(
        [
            ask(p, ch, &[2, 0, PING, 10, 0]),
            ask(p, ch, &long),
            ask(p, ch, &[2, 0, 42]),
            ask(p, ch, &Hello::new(VERSION).encode()),
        ],
        [
            Ok([2, 0, 131, Status::BadRequest as u8].to_vec()),
            Ok([2, 0, 131, Status::BadRequest as u8].to_vec()),
            Ok([2, 0, 170, Status::Unsupported as u8].to_vec()),
            Ok([1, 0, 128, Status::BadRequest as u8].to_vec()),
        ],
    );

    for (label, bytes) in [
        ("short correlations close the client", &[][..]),
        ("zero ids close the client", &[0, 0, STATUS][..]),
        (
            "replies sent to the service close the client",
            &[2, 0, 130, 0][..],
        ),
    ] {
        let channel = connected(p, entry).expect("connect");
        c.check(label)
            .equals(ask(p, channel, bytes), Err(AxiomError::PeerClosed));
        p.close(channel).expect("close");
    }

    for version in [
        net_protocol::Version {
            protocol: 2,
            ..VERSION
        },
        net_protocol::Version {
            major: VERSION.major + 1,
            ..VERSION
        },
        net_protocol::Version {
            minor: VERSION.minor + 1,
            ..VERSION
        },
    ] {
        let channel = send_hello(p, entry, version).expect("send hello");
        let hello = receive_hello(p, channel, Hello::new(version));
        c.check("an incompatible HELLO returns the service version and closes")
            .equals(
                (hello, reply(p, channel)),
                (
                    Ok(net_protocol::HelloReply {
                        status: HelloStatus::Unsupported.into(),
                        version: VERSION,
                    }),
                    Err(AxiomError::PeerClosed),
                ),
            );
        p.close(channel).expect("close");
    }

    let (a, b) = p.service_channel().expect("channel");
    p.send_native(ch, &encode(&Request::Status), &[moving(b, RW)])
        .expect("send");
    c.check("a request carrying a handle is refused, and the handle closed")
        .equals(
            (reply(p, ch), reply(p, a).map(|_| ())),
            (
                Ok([2, 0, 130, Status::BadRequest as u8].to_vec()),
                Err(AxiomError::PeerClosed),
            ),
        );

    p.close(a).expect("close");
    c.check("the client is still served")
        .equals(status(p, ch).device_ok, true);
}

/// Connects that send something other than a readable channel, while the
/// service has free client slots.
fn not_channels(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session {
        entry,
        ch,
        directory,
    } = session;

    p.send_native(
        entry,
        &Hello::new(VERSION).encode(),
        &[copying(directory, Rights::READ)],
    )
    .expect("send a directory as the endpoint");
    c.check("a directory sent to connect stops nothing")
        .equals(ask(p, ch, &encode(&Request::Status)).is_ok(), true);

    let (mine, theirs) = p.service_channel().expect("channel");
    p.send_native(
        entry,
        &Hello::new(VERSION).encode(),
        &[moving(theirs, Rights::WRITE)],
    )
    .expect("send an endpoint without READ");
    c.check("an endpoint without READ is refused (closed)")
        .equals(reply(p, mine).map(|_| ()), Err(AxiomError::PeerClosed));
    p.close(mine).expect("close");

    c.check("and stops nothing")
        .equals(ask(p, ch, &encode(&Request::Status)).is_ok(), true);

    // Each answer the service sends to one end arrives at the other, which
    // is also a client. It must close both instead of answering itself. A
    // service that does not still answers this client, but it never gets to
    // the network device, so the next ping times out.
    let (one, other) = p.service_channel().expect("channel");
    for end in [one, other] {
        p.send_native(entry, &Hello::new(VERSION).encode(), &[moving(end, RW)])
            .expect("connect one end");
    }
    c.check("both ends of one channel as two clients stop nothing")
        .equals(ask(p, ch, &encode(&Request::Status)).is_ok(), true);
}

fn admission(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session {
        entry,
        ch,
        directory,
    } = session;
    let hello = Hello::new(VERSION);
    c.check("boot starts netd with the only connect reader")
        .equals(super::service_ipc::connect_reader_refs(Service::Network), 1);
    let (near, far) = p.service_channel().expect("new connection");
    let spare = p.duplicate(far, Rights::WRITE).expect("keep a writer");
    c.check("a network client cannot copy the service end's reader")
        .equals(
            p.duplicate(far, Rights::READ),
            Err(AxiomError::AccessDenied),
        );
    p.send_native(entry, &hello.encode(), &[moving(far, RW)])
        .expect("move reader");
    p.send_native(near, &encode(&Request::Status), &[])
        .expect("queue a request behind HELLO");
    c.check("neither the moved handle nor the retained writer can take the request")
        .equals(
            (p.receive_native(far, 64, 0), p.receive_native(spare, 64, 0)),
            (
                Err(AxiomError::InvalidHandle),
                Err(AxiomError::AccessDenied),
            ),
        );
    assert!(receive_hello(p, near, hello).expect("HELLO").accepted());
    c.check("the service got the request, and the original client is served too")
        .equals(
            (
                reply(p, near).map(|bytes| StatusReply::decode(&bytes, 0).is_ok()),
                status(p, ch).device_ok,
            ),
            (Ok(true), true),
        );
    p.close(near).expect("close near");
    p.close(spare).expect("close the spare writer");

    let unsupported = Ok(HelloStatus::Unsupported.into());
    for (limit, expected) in [
        (StatusReply::MAX_SIZE - 1, unsupported),
        (net_protocol::HelloReply::SIZE, unsupported),
        (
            net_protocol::HelloReply::SIZE - 1,
            Err(AxiomError::PeerClosed),
        ),
    ] {
        let limit = u32::try_from(limit).expect("a message size");
        let (near, far) = create_pair(p, limit, 1).expect("small channel");
        p.send_native(entry, &hello.encode(), &[moving(far, RW)])
            .expect("move reader");
        c.check("netd refuses or closes a channel too small for replies")
            .equals(
                (
                    receive_hello(p, near, hello).map(|reply| reply.status),
                    reply(p, near),
                ),
                (expected, Err(AxiomError::PeerClosed)),
            );
        c.check("another network client is served after the refusal")
            .equals(status(p, ch).device_ok, true);
        p.close(near).expect("close small channel");
    }

    let wrong = connected(p, entry).expect("connect wrong-direction client");
    p.start_service_call(wrong, (&[2, 0, 130, 0], &[], PATIENCE));
    c.check("a reply in the request direction leaves an unknown outcome")
        .equals(
            (p.finish_service_call(), status(p, ch).device_ok),
            (Err(AxiomError::OutcomeUnknown), true),
        );
    p.close(wrong).expect("close wrong-direction client");

    let running = services::process(Service::Network).expect("netd process");
    await_handle_count(running, IDLE_HANDLES);
    for _ in 0..12 {
        let next = connected(p, entry).expect("open transient client");
        assert!(status(p, next).device_ok);
        p.close(next).expect("close transient client");
    }
    await_handle_count(running, IDLE_HANDLES);
    c.check("netd returns to its original handle count")
        .equals(super::service_ipc::handle_count(running), IDLE_HANDLES);

    let offender = connected(p, entry).expect("connect offender");
    let mut fillers = Vec::new();
    for _ in super::service_ipc::handle_count(running)..handle_table::SLAB_SLOTS {
        fillers.push(
            crate::process::delegate_into(
                running,
                objects::boot_handles().expect("boot").root,
                Rights::READ,
            )
            .expect("fill netd table"),
        );
    }
    assert_eq!(
        super::service_ipc::handle_count(running),
        handle_table::SLAB_SLOTS
    );
    crate::process::refuse_handle_growth(running, true);
    let copies = [0; 3].map(|_| {
        p.duplicate(
            directory,
            Rights::READ | Rights::DUPLICATE | Rights::TRANSFER,
        )
        .expect("duplicate directory")
    });
    p.send_native(
        offender,
        &encode(&Request::Status),
        &copies.map(|handle| copying(handle, Rights::READ)),
    )
    .expect("queue a request too large for the handle table");
    c.check("netd disconnects a client whose handles do not fit")
        .equals(
            (reply(p, offender), status(p, ch).device_ok),
            (Err(AxiomError::PeerClosed), true),
        );
    crate::process::refuse_handle_growth(running, false);
    for handle in fillers {
        crate::process::close_in(running, handle).expect("restore handle space");
    }
    for handle in copies {
        p.close(handle).expect("close temporary directory");
    }
    p.close(offender).expect("close offender");
}

fn clients(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session { entry, ch, .. } = session;

    // A second process's client is answered while the first waits for ARP.
    let (mut p2, handles) = Proxy::for_version(
        abi::version::CURRENT,
        &[(
            services::connect(Service::Network).expect("entry"),
            Rights::WRITE,
        )],
    );
    let ch2 = connected(&mut p2, handles[0]).expect("connect");
    let slow = Request::Ping {
        to: [10, 0, 2, 4],
        seq: 20,
        timeout: TIMEOUT,
        data: b"",
    };
    p.send_native(ch, &encode(&slow), &[]).expect("send");

    c.check("two clients are served at once").equals(
        (
            ping(
                &mut p2,
                ch2,
                Echo {
                    to: PEER,
                    seq: 21,
                    data: b"x",
                },
            )
            .status,
            p.wait_any(&[ch], 0),
        ),
        (Status::Ok, Err(AxiomError::TimedOut)),
    );

    c.check("and the first gets its answer later").equals(
        reply(p, ch)
            .ok()
            .and_then(|bytes| PingReply::decode(&bytes, 0).ok())
            .map(|r| r.status),
        Some(Status::Unreachable),
    );

    // Four clients at once (ch, ch2, and two more; the wait set also holds
    // two TCP connections); the 5th is refused.
    let mut more: Vec<Handle> = (0..2)
        .map(|_| connected(p, entry).expect("connect"))
        .collect();
    for &channel in &more {
        assert!(status(p, channel).device_ok);
    }
    let seventh = send_hello(p, entry, VERSION).expect("connect");
    let negotiated = receive_hello(p, seventh, Hello::new(VERSION));
    c.check("a 5th connection is refused").equals(
        (
            negotiated.map(|hello| hello.status),
            reply(p, seventh).map(|_| ()),
        ),
        (Ok(HelloStatus::Busy.into()), Err(AxiomError::PeerClosed)),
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
    p.send_native(leaving, &encode(&request), &[])
        .expect("send");
    p.close(leaving).expect("close");
    idle(200);
    c.check("a client that left with a ping in progress is dropped")
        .equals(
            connected(p, entry).map(|channel| {
                let served = status(p, channel).device_ok;
                more.push(channel);
                served
            }),
            Ok(true),
        );

    // A client that does not read its replies is disconnected.
    let deaf = more.pop().expect("a client");
    for id in 2..6 {
        let mut bytes = [0; MAX_MESSAGE];
        let length = Request::Status
            .encode_for(core::num::NonZeroU16::new(id).expect("nonzero"), &mut bytes)
            .expect("encode status");
        p.send_native(deaf, &bytes[..length], &[]).expect("send");
    }

    super::service_ipc::await_full_queue(p, deaf);
    p.start_service_call(deaf, (&encode(&Request::Status), &[], PATIENCE));
    c.check("a network call gets its reply with a full ordinary queue")
        .equals(
            p.finish_service_call()
                .map(|bytes| StatusReply::decode(&bytes, 0).is_ok()),
            Ok(true),
        );
    // A further ordinary reply has no room.
    let mut bytes = [0; MAX_MESSAGE];
    let length = Request::Status
        .encode_for(core::num::NonZeroU16::new(6).expect("nonzero"), &mut bytes)
        .expect("encode status");
    p.send_native(deaf, &bytes[..length], &[]).expect("send");
    // Its queue is read only once the service has closed its end, because
    // reading makes room for the reply.
    let deadline = scheduler::clock::ticks() + PATIENCE;
    while query(p, deaf).expect("channel info").flags & PEER_HAS_NO_READER == 0 {
        assert!(
            scheduler::clock::ticks() < deadline,
            "the client that does not read was never disconnected"
        );
        idle(1);
    }
    let mut replies = 0;
    let end = loop {
        match p.receive_native(deaf, MAX_MESSAGE, 0) {
            Ok(_) => replies += 1,
            Err(error) => break error,
        }
    };
    c.check("a client that does not read is disconnected after 4 replies")
        .equals((replies, end), (4, AxiomError::PeerClosed));

    p.close(deaf).expect("close");
    for channel in more {
        p.close(channel).expect("close");
    }
    p2.close(ch2).expect("close");
    drop(p2);
    c.check("the first client is still served").equals(
        ping(
            p,
            ch,
            Echo {
                to: PEER,
                seq: 23,
                data: b"x",
            },
        )
        .status,
        Status::Ok,
    );
}

/// `ch`, the first client, always has a request ready. The other clients, two
/// connections, a frame, and a timeout get their turns. One of the clients connects
/// meanwhile. Then every entry of the wait set is in use.
fn busy_client(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session { entry, ch, .. } = session;
    let present = [(); 2].map(|()| connected(p, entry).expect("connect"));
    let connections = present.map(|channel| {
        let (opened, conn) = open(p, channel, Destination::new(PEER, ECHO, TIMEOUT));
        assert_eq!(opened.status, Status::Ok);
        conn
    });
    let request = encode(&Request::Status);
    let echo = |data, timeout| {
        encode(&Request::Ping {
            to: PEER,
            seq: 40,
            timeout,
            data,
        })
    };

    let service = HeldService::new(Service::Network);
    // It looks at the network device at each tick.
    service.step();
    let is_fair = |answers: Option<usize>| answers.is_some_and(|answers| answers <= MOST_ANSWERS);
    p.send_native(ch, &request, &[]).expect("send");
    let pinger = send_hello(p, entry, VERSION).expect("HELLO");
    let answers = service.answers_until((p, ch, &request), |p| queued(p, pinger).here == 1);
    let accepted = receive_hello(p, pinger, Hello::new(VERSION)).map(|reply| reply.accepted());
    c.check("a new client is accepted beside one that always asks")
        .equals((is_fair(answers), accepted), (true, Ok(true)));

    let others = [pinger, present[0], present[1]];
    for channel in others {
        p.send_native(channel, &request, &[]).expect("send");
    }
    for conn in connections {
        send_data(p, conn, b"in turn");
    }
    let answers = service.answers_until((p, ch, &request), |p| {
        others.iter().all(|&channel| queued(p, channel).here == 1)
            && connections.iter().all(|&conn| queued(p, conn).there == 0)
    });
    c.check("three clients and two connections get their turns beside one that always asks")
        .equals(is_fair(answers), true);
    drop(service);
    for channel in others {
        reply(p, channel).expect("the status");
    }
    c.check("the connections carry their data").equals(
        connections.map(|conn| read_data(p, conn, 7).0),
        [(); 2].map(|()| b"in turn".to_vec()),
    );
    read_replies(p, ch);
    quiet_peer(p, pinger);

    // The service sends the ping and stops. It goes on once the frame with the
    // answer is there, however long the host takes.
    let service = HeldService::new(Service::Network);
    service.step();
    p.send_native(pinger, &echo(b"x", TIMEOUT), &[])
        .expect("send");
    service
        .answers_until((p, ch, &request), |p| queued(p, pinger).there == 0)
        .expect("the service takes the ping");
    // One round is in the send, before the frame goes out, and one is behind it.
    service.step();
    service.step();
    await_frames(1);
    let answers = service.answers_until((p, ch, &request), |p| queued(p, pinger).here == 1);
    c.check("and so does a frame").equals(
        (
            is_fair(answers),
            reply(p, pinger).map(|bytes| PingReply::decode(&bytes, 0).map(|reply| reply.status)),
        ),
        (true, Ok(Ok(Status::Ok))),
    );

    // The timeout has passed before the service goes on.
    p.send_native(pinger, &echo(b"axiom:silent", 5), &[])
        .expect("send");
    service
        .answers_until((p, ch, &request), |p| queued(p, pinger).there == 0)
        .expect("the service takes the ping");
    // It reads the clock for the deadline after it has taken the request.
    service.step();
    idle(10);
    let answers = service.answers_until((p, ch, &request), |p| queued(p, pinger).here == 1);
    c.check("and a request whose time is over").equals(
        (
            is_fair(answers),
            reply(p, pinger).map(|bytes| PingReply::decode(&bytes, 0).map(|reply| reply.status)),
        ),
        (true, Ok(Ok(Status::TimedOut))),
    );
    drop(service);

    for channel in connections.into_iter().chain(others) {
        p.close(channel).expect("close");
    }
    read_replies(p, ch);
    await_handle_count(
        services::process(Service::Network).expect("netd"),
        IDLE_HANDLES,
    );
}

/// Reads what is left for a client that was busy.
fn read_replies(p: &mut Proxy, ch: Handle) {
    await_asleep(Service::Network);
    while queued(p, ch).here > 0 {
        reply(p, ch).expect("a status");
    }
}

/// Once this ping is answered, the peer has handled all frames before it, and has
/// nothing more to send. So the next frame is the answer to the next one.
fn quiet_peer(p: &mut Proxy, channel: Handle) {
    let echo = Echo {
        to: PEER,
        seq: 42,
        data: b"quiet",
    };
    assert_eq!(ping(p, channel, echo).status, Status::Ok);
    await_asleep(Service::Network);
    assert_eq!(net::pending(), 0, "no frame is left");
}

/// Waits for `count` frames from the host, which the held service does not take.
fn await_frames(count: usize) {
    let deadline = scheduler::clock::ticks() + PATIENCE;
    while net::pending() < count {
        assert!(
            scheduler::clock::ticks() < deadline,
            "the peer does not answer"
        );
        idle(1);
    }
}

/// A client with a request in progress is not read, and one that has gone
/// meanwhile does not keep the service awake.
fn in_progress(c: &mut Checks, p: &mut Proxy, session: Session) {
    let [eager, leaving] = [(); 2].map(|()| connected(p, session.entry).expect("connect"));
    let slow = |host| {
        encode(&Request::Ping {
            to: [10, 0, 2, host],
            seq: 41,
            timeout: TIMEOUT,
            data: b"",
        })
    };

    p.send_native(eager, &slow(6), &[]).expect("send");
    p.send_native(eager, &encode(&Request::Status), &[])
        .expect("send without waiting");
    p.send_native(leaving, &slow(7), &[]).expect("send");
    while queued(p, leaving).there > 0 {
        idle(1);
    }
    p.close(leaving).expect("close");
    await_asleep(Service::Network);
    let waiting = queued(p, eager);
    c.check("a request behind one in progress stays in its queue, and the service sleeps")
        .equals((waiting.here, waiting.there), (0, 1));

    let first = reply(p, eager).map(|bytes| PingReply::decode(&bytes, 0).map(|r| r.status));
    let second = reply(p, eager).map(|bytes| StatusReply::decode(&bytes, 0).is_ok());
    c.check("both requests are answered, in their order")
        .equals((first, second), (Ok(Ok(Status::Unreachable)), Ok(true)));

    p.close(eager).expect("close");
    await_handle_count(
        services::process(Service::Network).expect("netd"),
        IDLE_HANDLES,
    );
}

/// One wait returns three events. The first ends a client with its connection, the
/// second opens a connection in the same place, and the third is for the data of
/// the old one.
fn out_of_date(c: &mut Checks, p: &mut Proxy, session: Session) {
    let [old, new] = [(); 2].map(|()| connected(p, session.entry).expect("connect"));
    let (opened, ended) = open(p, old, Destination::new(PEER, ECHO, TIMEOUT));
    assert_eq!(opened.status, Status::Ok);
    let request = encode(&Request::Open {
        to: PEER,
        port: ECHO,
        timeout: TIMEOUT,
    });
    let (conn, theirs) = stream_channel(p);

    let service = HeldService::new(Service::Network);
    // It looks at the network device at each tick.
    service.step();
    p.send_native(old, &[], &[])
        .expect("a message without an id");
    p.send_native(new, &request, &[moving(theirs, RW)])
        .expect("open");
    send_data(p, conn, b"new");
    send_data(p, ended, b"old");
    drop(service);

    let opened = reply(p, new).map(|bytes| OpenReply::decode(&bytes, 0).map(|r| r.status));
    c.check(
        "a connection that closes in the same wait as its data takes nothing from the next one",
    )
    .equals(
        (
            opened,
            read_data(p, conn, 3).0,
            reply(p, ended).map(|_| ()),
            reply(p, old).map(|_| ()),
        ),
        (
            Ok(Ok(Status::Ok)),
            b"new".to_vec(),
            Err(AxiomError::PeerClosed),
            Err(AxiomError::PeerClosed),
        ),
    );
    for channel in [conn, ended, old, new] {
        p.close(channel).expect("close");
    }
    await_handle_count(
        services::process(Service::Network).expect("netd"),
        IDLE_HANDLES,
    );
}

/// One wait returns a client and a frame that is there already. The service takes
/// the frame first, so the client finds what it has changed.
fn frames_first(c: &mut Checks, p: &mut Proxy, session: Session) {
    let [control, other] = [(); 2].map(|()| connected(p, session.entry).expect("connect"));
    let target = |port| Destination::new(PEER, port, TIMEOUT);

    // The RST frees one of the two places for connections.
    let (kept, first) = open(p, control, target(ECHO));
    let (opened, ended) = open(p, control, target(RESET));
    assert_eq!((kept.status, opened.status), (Status::Ok, Status::Ok));
    let (conn, theirs) = stream_channel(p);
    let request = encode(&Request::Open {
        to: PEER,
        port: ECHO,
        timeout: TIMEOUT,
    });
    let service = held_before_reset(p, ended, other);
    p.send_native(other, &request, &[moving(theirs, RW)])
        .expect("open");
    drop(service);
    reply(p, other).expect("a status");
    c.check("an OPEN gets the place that a frame of the same wait frees")
        .equals(
            reply(p, other).map(|bytes| OpenReply::decode(&bytes, 0).map(|r| r.status)),
            Ok(Ok(Status::Ok)),
        );
    for channel in [first, ended, conn] {
        p.close(channel).expect("close");
    }

    // The CLOSE after the RST has no room, so the connection stays, and is paused.
    let (conn, theirs) = stream_channel(p);
    let filler = p.duplicate(theirs, Rights::WRITE).expect("duplicate");
    let request = encode(&Request::Open {
        to: PEER,
        port: RESET,
        timeout: TIMEOUT,
    });
    p.send_native(control, &request, &[moving(theirs, RW)])
        .expect("open");
    let opened = reply(p, control).map(|bytes| OpenReply::decode(&bytes, 0).map(|r| r.status));
    assert_eq!(opened, Ok(Ok(Status::Ok)));
    for _ in 0..QUEUE_MESSAGES {
        send_data(p, filler, b"f");
    }
    let service = held_before_reset(p, conn, other);
    send_data(p, conn, b"late");
    drop(service);
    reply(p, other).expect("a status");
    await_asleep(Service::Network);

    let left = queued(p, conn).there;
    c.check("a frame that pauses a connection leaves the data of the same wait in its channel")
        .equals(
            (left, read_data(p, conn, usize::MAX)),
            (1, (b"f".repeat(QUEUE_MESSAGES), Some(Status::Reset))),
        );
    for channel in [conn, filler, control, other] {
        p.close(channel).expect("close");
    }
    await_handle_count(
        services::process(Service::Network).expect("netd"),
        IDLE_HANDLES,
    );
}

/// Sends data on `conn`, which the peer answers with a RST, and holds the service
/// when that frame is there and before the next wait. `other` gets the reply to a
/// status request once the service goes on.
fn held_before_reset(p: &mut Proxy, conn: Handle, other: Handle) -> HeldService {
    quiet_peer(p, other);
    let service = HeldService::new(Service::Network);
    // It looks at the network device at each tick.
    service.step();
    send_data(p, conn, b"x");
    p.send_native(other, &encode(&Request::Status), &[])
        .expect("send");
    // The service sends the data before it takes the request behind it.
    service.step_until(|| queued(p, other).there == 0);
    await_frames(1);

    service
}

/// A channel with room for exactly the largest reply is accepted, and
/// carries that reply: a status with a full ARP table.
fn largest_reply(c: &mut Checks, p: &mut Proxy, session: Session) {
    let Session { entry, ch, .. } = session;
    let limit = u32::try_from(StatusReply::MAX_SIZE).expect("a message size");
    let (near, far) = create_pair(p, limit, 1).expect("exact channel");
    let hello = Hello::new(VERSION);
    p.send_native(entry, &hello.encode(), &[moving(far, RW)])
        .expect("HELLO");
    let accepted = receive_hello(p, near, hello);

    // Old entries leave the table with time, so the loop looks at the length
    // of the reply itself.
    let mut host = 20;
    let largest = loop {
        let length = ask(p, near, &encode(&Request::Status)).map(|bytes| bytes.len());
        if host == 60 || length.is_err() || length == Ok(StatusReply::MAX_SIZE) {
            break length;
        }
        let request = Request::Ping {
            to: [10, 0, 2, host],
            seq: 24,
            timeout: 1,
            data: b"",
        };
        ask(p, ch, &encode(&request)).expect("a ping that times out");
        host += 1;
    };
    c.check("a channel of exactly the largest reply is accepted, and carries it")
        .equals(
            (accepted.map(|reply| reply.accepted()), largest),
            (Ok(true), Ok(StatusReply::MAX_SIZE)),
        );
    p.close(near).expect("close");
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
    c.check("a device failure is reported to pings, and in the status")
        .equals(
            (
                ping(
                    p,
                    ch,
                    Echo {
                        to: PEER,
                        seq: 30,
                        data: b"x",
                    },
                )
                .status,
                status(p, ch).device_ok,
            ),
            (Status::DeviceFailed, false),
        );

    // A service that comes back for the failed device without a pause never sleeps.
    await_asleep(Service::Network);
    let failed = quiet(20);
    c.check("a failed device does not keep the service busy")
        .equals((polling >= 10, failed <= 2), (true, true));

    net::reinitialize().expect("reinitialize");
    idle(PROBE_WAIT);
    c.check("once the kernel re-initializes the device, the service recovers")
        .equals(
            (
                ping(
                    p,
                    ch,
                    Echo {
                        to: PEER,
                        seq: 31,
                        data: b"x",
                    },
                )
                .status,
                status(p, ch).device_ok,
            ),
            (Status::Ok, true),
        );
}

/// The port on which `netpeer` returns what it gets.
const ECHO: u16 = 7;
/// The port on which it answers data with a RST.
const RESET: u16 = 2001;
/// The most answers for one client before everything else that is ready has had
/// its turn: one from the turn in which it became ready, and one from the next.
const MOST_ANSWERS: usize = 2;

/// Ticks for the service to probe a failed device again (its probe
/// interval, and some).
const PROBE_WAIT: u64 = 120;
