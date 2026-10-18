//! Host tests of the DHCP client against replies built byte by byte.

use super::*;

const MAC: Mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const SERVER: Ipv4Address = [10, 0, 2, 2];
const ADDRESS: Ipv4Address = [10, 0, 2, 15];
const OTHER_ADDRESS: Ipv4Address = [10, 0, 2, 16];

/// The fields of a client message the tests look at.
#[derive(Debug, PartialEq, Eq)]
struct Sent {
    kind: u8,
    xid: u32,
    broadcast_flag: bool,
    ciaddr: Ipv4Address,
    requested: Option<Ipv4Address>,
    server: Option<Ipv4Address>,
}

fn read_sent(bytes: &[u8]) -> Sent {
    assert_eq!(&bytes[..3], &[1, 1, 6]);
    assert_eq!(&bytes[28..34], &MAC);
    assert_eq!(&bytes[236..240], &MAGIC);

    let mut sent = Sent {
        kind: 0,
        xid: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
        broadcast_flag: bytes[10] & 0x80 != 0,
        ciaddr: bytes[12..16].try_into().unwrap(),
        requested: None,
        server: None,
    };
    let mut at = 240;
    loop {
        let code = bytes[at];
        if code == 255 {
            break;
        }

        let length = usize::from(bytes[at + 1]);
        let value = &bytes[at + 2..at + 2 + length];
        match code {
            53 => sent.kind = value[0],
            50 => sent.requested = Some(value.try_into().unwrap()),
            54 => sent.server = Some(value.try_into().unwrap()),
            _ => {}
        }
        at += 2 + length;
    }

    sent
}

/// A server reply, with options given as (code, value).
fn reply(xid: u32, yiaddr: Ipv4Address, options: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = vec![0u8; 240];
    out[0] = 2;
    out[1] = 1;
    out[2] = 6;
    out[4..8].copy_from_slice(&xid.to_be_bytes());
    out[16..20].copy_from_slice(&yiaddr);
    out[28..34].copy_from_slice(&MAC);
    out[236..240].copy_from_slice(&MAGIC);

    for (code, value) in options {
        out.push(*code);
        out.push(value.len() as u8);
        out.extend_from_slice(value);
    }
    out.push(255);

    out
}

fn offer_options(kind: u8, lease: u32) -> Vec<(u8, Vec<u8>)> {
    vec![
        (53, vec![kind]),
        (1, vec![255, 255, 255, 0]),
        (3, SERVER.to_vec()),
        (6, SERVER.to_vec()),
        (51, lease.to_be_bytes().to_vec()),
        (54, SERVER.to_vec()),
    ]
}

/// A reply of `kind` (2 offer, 5 ACK) granting `yiaddr` for `lease` seconds.
fn reply_granting(xid: u32, kind: u8, yiaddr: Ipv4Address, lease: u32) -> Vec<u8> {
    let options = offer_options(kind, lease);
    let borrowed: Vec<(u8, &[u8])> = options.iter().map(|(c, v)| (*c, v.as_slice())).collect();
    reply(xid, yiaddr, &borrowed)
}

fn server_reply(xid: u32, kind: u8, lease: u32) -> Vec<u8> {
    reply_granting(xid, kind, ADDRESS, lease)
}

/// A NAK, which carries no address.
fn nak(xid: u32) -> Vec<u8> {
    reply(xid, [0; 4], &[(53, &[6])])
}

fn lease(seconds: u32) -> Lease {
    Lease {
        address: ADDRESS,
        prefix: 24,
        server: SERVER,
        router: Some(SERVER),
        dns: Some(SERVER),
        seconds,
        t1: seconds / 2,
        t2: (u64::from(seconds) * 7 / 8) as u32,
    }
}

/// Runs a client to Bound at tick 0.
fn bound(seconds: u32) -> Client {
    let mut client = Client::new(MAC, 7);
    let mut out = [0u8; MAX_MESSAGE];

    let step = client.poll(0, &mut out);
    let discover = read_sent(&out[..step.send.unwrap().length]);
    let step = client.receive(&server_reply(discover.xid, 2, seconds), 0, &mut out);
    let request = read_sent(&out[..step.send.unwrap().length]);
    let step = client.receive(&server_reply(request.xid, 5, seconds), 0, &mut out);
    assert_eq!(step.change, Some(Change::Configured(lease(seconds))));

    client
}

#[test]
fn a_lease_is_acquired_by_discover_offer_request_ack() {
    let mut client = Client::new(MAC, 7);
    let mut out = [0u8; MAX_MESSAGE];

    let step = client.poll(0, &mut out);
    assert_eq!(step.send.map(|s| s.to), Some(Destination::Broadcast));
    let discover = read_sent(&out[..step.send.unwrap().length]);
    assert_eq!(
        (
            discover.kind,
            discover.broadcast_flag,
            discover.ciaddr,
            discover.requested
        ),
        (1, true, [0; 4], None)
    );
    assert_eq!(client.state(), DhcpState::Selecting);

    let step = client.receive(&server_reply(discover.xid, 2, 3600), 1, &mut out);
    let request = read_sent(&out[..step.send.unwrap().length]);
    assert_eq!(
        request,
        Sent {
            kind: 3,
            xid: discover.xid,
            broadcast_flag: true,
            ciaddr: [0; 4],
            requested: Some(ADDRESS),
            server: Some(SERVER)
        }
    );

    let step = client.receive(&server_reply(request.xid, 5, 3600), 2, &mut out);
    assert_eq!(
        step,
        Step {
            send: None,
            change: Some(Change::Configured(lease(3600)))
        }
    );
    assert_eq!(client.state(), DhcpState::Bound);
    assert_eq!(client.remaining(2), 3600);
    assert_eq!(client.remaining(2 + 100 * 600), 3000);

    let counters = client.counters();
    assert_eq!(
        (
            counters.discovers,
            counters.offers,
            counters.requests,
            counters.acks
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(client.next_deadline(), 2 + 1800 * 100, "renew at T1");
}

#[test]
fn retransmissions_back_off_and_are_bounded() {
    let mut client = Client::new(MAC, 7);
    let mut out = [0u8; MAX_MESSAGE];
    let mut sends = vec![];
    let mut now = 0;

    while client.counters().discovers < 5 {
        if let Some(send) = client.poll(now, &mut out).send {
            sends.push((now, read_sent(&out[..send.length]).xid));
        }
        now = client.next_deadline().max(now + 1);
    }

    // 4 attempts, 100, 200, 400 apart, then a pause and a new exchange.
    let times: Vec<_> = sends.iter().map(|send| send.0).collect();
    assert_eq!(times, [0, 100, 300, 700, 700 + 800 + RESTART]);
    assert_eq!(client.state(), DhcpState::Selecting);

    // One transaction ID per exchange.
    assert!(sends[..4].iter().all(|send| send.1 == sends[0].1));
    assert_ne!(sends[4].1, sends[0].1);
}

#[test]
fn replies_that_are_not_ours_are_ignored() {
    let mut client = Client::new(MAC, 7);
    let mut out = [0u8; MAX_MESSAGE];
    let step = client.poll(0, &mut out);
    let xid = read_sent(&out[..step.send.unwrap().length]).xid;

    let good = server_reply(xid, 2, 60);
    let mut other_mac = good.clone();
    other_mac[33] ^= 1;
    let mut request_op = good.clone();
    request_op[0] = 1;
    let mut cookie = good.clone();
    cookie[239] = 0;
    let no_end = good[..good.len() - 1].to_vec();

    let opts = |list: &[(u8, &[u8])]| reply(xid, ADDRESS, list);
    let lease = 60u32.to_be_bytes();
    let base: Vec<(u8, &[u8])> = vec![
        (53, &[2]),
        (1, &[255, 255, 255, 0]),
        (51, &lease),
        (54, &SERVER),
    ];

    let without = |code: u8| {
        let list: Vec<(u8, &[u8])> = base.iter().copied().filter(|(c, _)| *c != code).collect();
        opts(&list)
    };

    let with = |extra: (u8, &[u8])| {
        let mut list = base.clone();
        list.push(extra);
        opts(&list)
    };

    let cases: Vec<(&str, Vec<u8>, Ignored)> = vec![
        (
            "another transaction",
            server_reply(xid ^ 1, 2, 60),
            Ignored::OtherTransaction,
        ),
        ("another client", other_mac, Ignored::OtherTransaction),
        ("a request", request_op, Ignored::NotReply),
        ("a bad cookie", cookie, Ignored::Malformed),
        ("no end option", no_end, Ignored::Malformed),
        (
            "shorter than the header",
            good[..200].to_vec(),
            Ignored::Malformed,
        ),
        ("no message type", without(53), Ignored::Malformed),
        ("no mask", without(1), Ignored::Malformed),
        ("no lease time", without(51), Ignored::Malformed),
        ("no server", without(54), Ignored::Malformed),
        (
            // Replacing the mask, not adding one (that would be repeated).
            "a gap in the mask",
            {
                let mut l = base.clone();
                l[1] = (1, &[255, 0, 255, 0]);
                opts(&l)
            },
            Ignored::Malformed,
        ),
        (
            "a /31 mask",
            {
                let mut l = base.clone();
                l[1] = (1, &[255, 255, 255, 254]);
                opts(&l)
            },
            Ignored::Malformed,
        ),
        ("a repeated option", with((53, &[2])), Ignored::Malformed),
        (
            "an option past the end",
            {
                let mut b = good.clone();
                let n = b.len();
                b[n - 1] = 3;
                b.push(40);
                b
            },
            Ignored::Malformed,
        ),
        (
            "a broadcast router",
            with((3, &[255, 255, 255, 255])),
            Ignored::Malformed,
        ),
        (
            "a zero lease",
            {
                let mut l = base.clone();
                l[2] = (51, &[0, 0, 0, 0]);
                opts(&l)
            },
            Ignored::Malformed,
        ),
        (
            "an unknown type",
            {
                let mut l = base.clone();
                l[0] = (53, &[9]);
                opts(&l)
            },
            Ignored::Malformed,
        ),
        (
            "a zero address",
            reply(xid, [0; 4], &base),
            Ignored::Malformed,
        ),
    ];
    for (name, bytes, why) in cases {
        assert_eq!(parse_reply(&bytes, xid, MAC), Err(why), "{name}");

        let before = client.counters().ignored;
        assert_eq!(
            client.receive(&bytes, 1, &mut out),
            Step::default(),
            "{name}"
        );
        assert_eq!(client.counters().ignored, before + 1, "{name}");
        assert_eq!(client.state(), DhcpState::Selecting, "{name}");
    }

    // Pads and unknown options are fine; so are T1 and T2 when ordered.
    let fine = with((0, &[]));
    assert!(matches!(parse_reply(&fine, xid, MAC), Ok(Reply::Offer(_))));
    let t = |a: u32, b: u32| {
        let (a, b) = (a.to_be_bytes(), b.to_be_bytes());
        let mut list = base.clone();
        list.push((58, &a));
        list.push((59, &b));
        list.push((200, &[1, 2, 3]));
        match parse_reply(&opts(&list), xid, MAC) {
            Ok(Reply::Offer(lease)) => (lease.t1, lease.t2),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(t(10, 20), (10, 20));
    assert_eq!(t(40, 20), (30, 52), "out of order: the defaults");

    // An ACK in Selecting, or a reply in Init, is ignored too.
    assert_eq!(
        client.receive(&server_reply(xid, 5, 60), 1, &mut out),
        Step::default()
    );
    assert_eq!(client.state(), DhcpState::Selecting);
}

#[test]
fn a_nak_while_requesting_starts_over() {
    let mut client = Client::new(MAC, 7);
    let mut out = [0u8; MAX_MESSAGE];
    let step = client.poll(0, &mut out);
    let xid = read_sent(&out[..step.send.unwrap().length]).xid;
    client.receive(&server_reply(xid, 2, 60), 1, &mut out);

    assert_eq!(client.receive(&nak(xid), 2, &mut out), Step::default());
    assert_eq!(
        (client.state(), client.counters().naks),
        (DhcpState::Init, 1)
    );
    assert!(
        client.poll(2, &mut out).send.is_some(),
        "a new DISCOVER at once"
    );

    // An ACK for another address than offered is ignored.
    let mut c = Client::new(MAC, 9);
    let step = c.poll(0, &mut out);
    let xid = read_sent(&out[..step.send.unwrap().length]).xid;
    c.receive(&server_reply(xid, 2, 60), 1, &mut out);
    assert_eq!(
        c.receive(&reply_granting(xid, 5, OTHER_ADDRESS, 60), 2, &mut out),
        Step::default()
    );
    assert_eq!(c.state(), DhcpState::Requesting);
}

#[test]
fn leases_are_renewed_then_rebound_then_given_up() {
    let mut client = bound(100);
    let mut out = [0u8; MAX_MESSAGE];

    // T1 at 50 s: a unicast REQUEST with our address.
    assert_eq!(client.poll(4999, &mut out), Step::default());
    let step = client.poll(5000, &mut out);
    assert_eq!(step.send.map(|s| s.to), Some(Destination::Server(SERVER)));
    let renew = read_sent(&out[..step.send.unwrap().length]);
    assert_eq!(
        (
            renew.kind,
            renew.ciaddr,
            renew.broadcast_flag,
            renew.requested
        ),
        (3, ADDRESS, false, None)
    );
    assert_eq!(client.state(), DhcpState::Renewing);

    // The ACK extends the lease from now.
    let step = client.receive(&server_reply(renew.xid, 5, 100), 5010, &mut out);
    assert_eq!(step.change, Some(Change::Configured(lease(100))));
    assert_eq!(
        (client.state(), client.counters().renewals),
        (DhcpState::Bound, 1)
    );
    assert_eq!(client.remaining(5010), 100);

    // No answer: resends while renewing, rebinds (broadcast) at T2, and
    // gives the address up at the end.
    let start = 5010;
    let mut sends = vec![];
    let mut now = start;
    let mut change = None;

    while change.is_none() {
        now = client.next_deadline();
        let step = client.poll(now, &mut out);
        if let Some(send) = step.send {
            sends.push((now - start, send.to, client.state()));
        }
        change = step.change;
    }

    assert_eq!(change, Some(Change::Deconfigured));
    assert_eq!(now - start, 10_000, "the lease's end");
    assert_eq!(client.state(), DhcpState::Init);
    assert_eq!(client.lease(), None);

    assert_eq!(
        sends[0],
        (5000, Destination::Server(SERVER), DhcpState::Renewing)
    );
    let rebind = sends
        .iter()
        .position(|s| s.1 == Destination::Broadcast)
        .unwrap();
    assert_eq!(sends[rebind].0, 8700, "T2 at 87 s (7/8 of 100)");
    assert!(sends[..rebind].iter().all(|s| s.2 == DhcpState::Renewing));
    assert!(sends[rebind..].iter().all(|s| s.2 == DhcpState::Rebinding));

    // Half the time left each time, and at least MIN_RENEW_RETRY apart
    // within a state.
    assert_eq!(sends[1].0, 5000 + (8700 - 5000) / 2);
    for pair in sends.windows(2).filter(|pair| pair[0].2 == pair[1].2) {
        assert!(pair[1].0 - pair[0].0 >= MIN_RENEW_RETRY, "{pair:?}");
    }
}

#[test]
fn a_renewal_is_acknowledged_only_for_the_address_held() {
    // Renewing, then rebinding: the same rule in both.
    for (state, poll_at) in [(DhcpState::Renewing, 5000), (DhcpState::Rebinding, 8700)] {
        let mut client = bound(100);
        let mut out = [0u8; MAX_MESSAGE];

        let mut step = client.poll(5000, &mut out);
        if state == DhcpState::Rebinding {
            step = client.poll(poll_at, &mut out);
        }
        let xid = read_sent(&out[..step.send.unwrap().length]).xid;
        assert_eq!(client.state(), state);
        let before = client.counters();

        // Another address is not what we asked to extend: nothing changes.
        let other = reply_granting(xid, 5, OTHER_ADDRESS, 100);
        assert_eq!(
            client.receive(&other, poll_at + 10, &mut out),
            Step::default(),
            "{state:?}"
        );
        assert_eq!(client.state(), state);
        assert_eq!(client.lease(), Some(lease(100)));
        let after = client.counters();
        assert_eq!(after.ignored, before.ignored + 1, "{state:?}");
        assert_eq!(
            (after.acks, after.renewals),
            (before.acks, before.renewals),
            "{state:?}"
        );

        // The held address still renews.
        let held = server_reply(xid, 5, 100);
        let step = client.receive(&held, poll_at + 20, &mut out);
        assert_eq!(step.change, Some(Change::Configured(lease(100))));
        assert_eq!(client.state(), DhcpState::Bound);
        assert_eq!(client.counters().renewals, before.renewals + 1);
    }
}

#[test]
fn a_nak_while_renewing_gives_the_address_up() {
    let mut client = bound(100);
    let mut out = [0u8; MAX_MESSAGE];
    let step = client.poll(5000, &mut out);
    let xid = read_sent(&out[..step.send.unwrap().length]).xid;
    let step = client.receive(&nak(xid), 5001, &mut out);
    assert_eq!(step.change, Some(Change::Deconfigured));
    assert_eq!(client.state(), DhcpState::Init);
}
