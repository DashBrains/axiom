use super::*;

#[test]
fn requests_round_trip() {
    let mut out = [0u8; MAX_MESSAGE];
    let length = Request::Status.encode(&mut out);
    assert_eq!(Request::decode(&out[..length]), Ok(Request::Status));

    let data = [7u8; MAX_PING_DATA];
    let ping = Request::Ping {
        to: [10, 0, 2, 2],
        seq: 0x1234,
        timeout: 300,
        data: &data,
    };
    let length = ping.encode(&mut out);
    assert_eq!(length, 12 + MAX_PING_DATA);
    assert_eq!(Request::decode(&out[..length]), Ok(ping));
    assert_eq!(&out[..12], &[1, 3, 10, 0, 2, 2, 0x34, 0x12, 44, 1, 0, 0]);
}

#[test]
fn encoding_cuts_off_data_and_names_that_do_not_fit() {
    let mut out = [0u8; MAX_MESSAGE];

    let data = [7u8; MAX_PING_DATA + 10];
    let ping = Request::Ping {
        to: [10, 0, 2, 2],
        seq: 1,
        timeout: 10,
        data: &data,
    };
    let length = ping.encode(&mut out);
    assert_eq!(length, PING_HEADER + MAX_PING_DATA);

    let name = [b'a'; MAX_NAME + 10];
    let resolve = Request::Resolve {
        timeout: 10,
        name: &name,
    };
    let length = resolve.encode(&mut out);
    assert_eq!(length, RESOLVE_HEADER + MAX_NAME);
    assert_eq!(length, MAX_MESSAGE);
    assert_eq!(
        Request::decode(&out[..length]),
        Ok(Request::Resolve {
            timeout: 10,
            name: &name[..MAX_NAME],
        })
    );
}

#[test]
fn malformed_requests_are_refused() {
    let ping = |timeout: u32, data: usize| {
        let mut out = vec![1, PING, 10, 0, 2, 2, 1, 0];
        out.extend_from_slice(&timeout.to_le_bytes());
        out.resize(out.len() + data, 0);
        out
    };
    assert!(Request::decode(&ping(1, 0)).is_ok());
    assert!(Request::decode(&ping(MAX_PING_TIMEOUT, MAX_PING_DATA)).is_ok());

    for bad in [
        vec![],
        vec![1],
        vec![1, STATUS, 0],
        vec![1, CONNECT],
        vec![1, 99],
        vec![1, PING, 10, 0, 2, 2, 1, 0, 1, 0, 0],
        ping(0, 0),
        ping(MAX_PING_TIMEOUT + 1, 0),
        ping(1, MAX_PING_DATA + 1),
    ] {
        assert_eq!(Request::decode(&bad), Err(Status::BadRequest), "{bad:?}");
    }

    assert_eq!(Request::decode(&[2, STATUS]), Err(Status::Unsupported));
    assert_eq!(op_of(&[2, STATUS]), STATUS);
    assert_eq!(refusal(PING, Status::BadRequest), [1, PING, 6]);
    assert_eq!(
        reply_status(&refusal(PING, Status::BadRequest)),
        Some(Status::BadRequest)
    );
    assert_eq!(reply_status(&[2, PING, 0]), None);
}

#[test]
fn ping_replies_round_trip() {
    let reply = PingReply {
        status: Status::Ok,
        seq: 7,
        ttl: 64,
        rtt: 3,
        length: 32,
        matched: true,
    };
    assert_eq!(PingReply::decode(&reply.encode()), Some(reply));

    let failed = PingReply::failed(Status::Unreachable, 9);
    assert_eq!(PingReply::decode(&failed.encode()), Some(failed));

    let mut bad = reply.encode();
    bad[12] = 2;
    assert_eq!(PingReply::decode(&bad), None);

    bad = reply.encode();
    bad[2] = 200;
    assert_eq!(PingReply::decode(&bad), None);

    assert_eq!(PingReply::decode(&reply.encode()[..12]), None);
}

#[test]
fn status_replies_round_trip() {
    let mut counters = Counters {
        received: 1,
        sent: 2,
        send_failed: 3,
        arp_requests: 4,
        arp_replies: 5,
        echo_answered: 6,
        echo_replies: 7,
        dropped: [0; 7],
    };
    for (slot, value) in counters.dropped.iter_mut().zip(100..) {
        *slot = value;
    }

    let mut arp = [None; MAX_ARP];
    arp[0] = Some(ArpEntry {
        address: [10, 0, 2, 2],
        mac: [2, 0, 0, 0, 0, 1],
        state: ArpState::Reachable,
    });
    arp[1] = Some(ArpEntry {
        address: [10, 0, 2, 3],
        mac: [0; 6],
        state: ArpState::Failed,
    });

    let reply = StatusReply {
        mac: [0x52, 0x54, 0, 0x12, 0x34, 0x56],
        address: [10, 0, 2, 15],
        prefix: 24,
        device_ok: true,
        counters,
        arp,
    };

    let mut out = [0u8; MAX_MESSAGE];
    let length = reply.encode(&mut out);
    assert_eq!(StatusReply::decode(&out[..length]), Some(reply));
    assert_eq!(StatusReply::decode(&out[..length - 1]), None);

    let mut full = reply;
    full.arp = [arp[0]; MAX_ARP];
    let length = full.encode(&mut out);
    assert!(length <= MAX_MESSAGE);
    assert_eq!(StatusReply::decode(&out[..length]), Some(full));

    out[length - 1] = 9;
    assert_eq!(StatusReply::decode(&out[..length]), None);
}

#[test]
fn addresses_parse_strictly() {
    assert_eq!(parse_ipv4("10.0.2.2"), Some([10, 0, 2, 2]));
    assert_eq!(parse_ipv4("255.255.255.255"), Some([255; 4]));
    assert_eq!(parse_ipv4("0.0.0.0"), Some([0; 4]));

    for bad in [
        "",
        "10.0.2",
        "10.0.2.2.1",
        "10.0.2.256",
        "10.0.02.2",
        "10..2.2",
        "+1.0.0.0",
        "a.b.c.d",
        "10.0.2.2 ",
        "1000.0.0.1",
    ] {
        assert_eq!(parse_ipv4(bad), None, "{bad:?}");
    }

    assert_eq!(format!("{}", Ipv4([10, 0, 2, 15])), "10.0.2.15");
    assert_eq!(
        format!("{}", Mac([0x52, 0x54, 0, 0x12, 0x34, 0x56])),
        "52:54:00:12:34:56"
    );
}

#[test]
fn config_and_resolve_requests_round_trip_and_are_checked() {
    let mut out = [0u8; MAX_MESSAGE];
    let length = Request::Config.encode(&mut out);
    assert_eq!(Request::decode(&out[..length]), Ok(Request::Config));

    let name = [b'a'; MAX_NAME];
    let resolve = Request::Resolve {
        timeout: 200,
        name: &name,
    };
    let length = resolve.encode(&mut out);
    assert_eq!(length, 6 + MAX_NAME);
    assert_eq!(Request::decode(&out[..length]), Ok(resolve));

    let request = |timeout: u32, name: &[u8]| {
        let mut out = vec![1, RESOLVE];
        out.extend_from_slice(&timeout.to_le_bytes());
        out.extend_from_slice(name);
        out
    };
    for bad in [
        request(200, b""),
        request(0, b"x"),
        request(MAX_PING_TIMEOUT + 1, b"x"),
        request(200, &[b'a'; MAX_NAME + 1]),
        vec![1, CONFIG, 0],
        vec![1, RESOLVE, 1, 0, 0],
    ] {
        assert_eq!(Request::decode(&bad), Err(Status::BadRequest), "{bad:?}");
    }
}

#[test]
fn resolve_and_config_replies_round_trip() {
    let reply = ResolveReply {
        status: Status::Ok,
        address: [10, 0, 2, 2],
        ttl: 60,
        cached: true,
        problem: Problem::None,
    };
    assert_eq!(ResolveReply::decode(&reply.encode()), Some(reply));

    let bad = ResolveReply::failed(Status::BadResponse, Problem::Malformed);
    assert_eq!(ResolveReply::decode(&bad.encode()), Some(bad));

    let mut broken = reply.encode();
    broken[12] = 9;
    assert_eq!(ResolveReply::decode(&broken), None);

    for code in 8..=14 {
        assert_eq!(Status::from_code(code).map(|s| s as u8), Some(code));
    }

    let dns_counters = DnsCounters {
        queries: 5,
        no_address: 9,
        ..DnsCounters::default()
    };
    let config = ConfigReply {
        state: DhcpState::Bound,
        address: [10, 0, 2, 15],
        prefix: 24,
        router: [10, 0, 2, 2],
        dns: [10, 0, 2, 2],
        server: [10, 0, 2, 2],
        lease: 3600,
        remaining: 3599,
        dhcp: DhcpCounters {
            discovers: 1,
            offers: 2,
            requests: 3,
            acks: 4,
            naks: 5,
            ignored: 6,
            renewals: 7,
        },
        dns_counters,
    };
    let encoded = config.encode();
    assert!(encoded.len() <= MAX_MESSAGE);
    assert_eq!(ConfigReply::decode(&encoded), Some(config));

    let mut broken = encoded;
    broken[3] = 6;
    assert_eq!(ConfigReply::decode(&broken), None);

    assert!(DhcpState::Renewing.configured() && !DhcpState::Requesting.configured());
}

#[test]
fn open_and_connections_round_trip_and_are_checked() {
    let mut out = [0u8; MAX_MESSAGE];
    let open = Request::Open {
        to: [10, 0, 2, 2],
        port: 7,
        timeout: 500,
    };
    let length = open.encode(&mut out);
    assert_eq!(&out[..length], &[1, OPEN, 10, 0, 2, 2, 7, 0, 0xf4, 1, 0, 0]);
    assert_eq!(Request::decode(&out[..length]), Ok(open));

    let length = Request::Connections.encode(&mut out);
    assert_eq!(Request::decode(&out[..length]), Ok(Request::Connections));

    for bad in [
        vec![1, OPEN, 10, 0, 2, 2, 7, 0, 1, 0, 0],
        vec![1, OPEN, 10, 0, 2, 2, 7, 0, 1, 0, 0, 0, 0],
        vec![1, OPEN, 10, 0, 2, 2, 0, 0, 1, 0, 0, 0],
        vec![1, OPEN, 10, 0, 2, 2, 7, 0, 0, 0, 0, 0],
        vec![1, CONNECTIONS, 0],
    ] {
        assert_eq!(Request::decode(&bad), Err(Status::BadRequest), "{bad:?}");
    }

    let reply = OpenReply {
        status: Status::Ok,
        local_port: 49200,
        mss: 1460,
    };
    assert_eq!(OpenReply::decode(&reply.encode()), Some(reply));
    assert_eq!(
        OpenReply::decode(&OpenReply::failed(Status::Refused).encode()).map(|r| r.status),
        Some(Status::Refused)
    );

    let length = Request::Seed.encode(&mut out);
    assert_eq!(&out[..length], &[1, SEED]);
    assert_eq!(Request::decode(&out[..length]), Ok(Request::Seed));
    assert_eq!(Request::decode(&[1, SEED, 0]), Err(Status::BadRequest));

    for source in [SeedSource::Entropy, SeedSource::Predictable] {
        let reply = SeedReply { source };
        assert_eq!(SeedReply::decode(&reply.encode()), Some(reply));
    }
    assert_eq!(
        SeedReply {
            source: SeedSource::Entropy
        }
        .encode(),
        [1, SEED, 0, 1]
    );

    for bad in [
        &[1, SEED, 0, 0][..],
        &[1, SEED, 0, 3],
        &[1, SEED, 0],
        &[1, SEED, 0, 1, 0],
        &[1, SEED, 6, 1],
        &[2, SEED, 0, 1],
        &[1, STATUS, 0, 1],
    ] {
        assert_eq!(SeedReply::decode(bad), None, "{bad:?}");
    }

    assert_eq!(Status::from_code(14), Some(Status::Reset));
    assert_eq!(Status::from_code(15), None);
    assert_eq!(stream::close(Status::Reset), [stream::CLOSE, 14]);
    assert_eq!(stream::MAX_DATA, 255);
}

#[test]
fn connections_replies_round_trip_and_are_checked() {
    let mut out = [0u8; MAX_MESSAGE];

    let entry = ConnectionEntry {
        state: TcpState::Established,
        local_port: 49200,
        remote: [10, 0, 2, 2],
        remote_port: 7,
        sent: 3000,
        received: 2999,
    };
    let connections = ConnectionsReply {
        counters: TcpCounters {
            opened: 1,
            retransmissions: 2,
            invalid: 3,
            ..TcpCounters::default()
        },
        connections: [
            Some(entry),
            Some(ConnectionEntry {
                state: TcpState::TimeWait,
                ..entry
            }),
        ],
    };
    let length = connections.encode(&mut out);
    assert_eq!(ConnectionsReply::decode(&out[..length]), Some(connections));

    let empty = ConnectionsReply {
        counters: TcpCounters::default(),
        connections: [None; MAX_CONNECTIONS],
    };
    let length = empty.encode(&mut out);
    assert_eq!(ConnectionsReply::decode(&out[..length]), Some(empty));

    out[length - 1] = 3;
    assert_eq!(ConnectionsReply::decode(&out[..length]), None);
}

#[test]
fn replies_with_missing_or_extra_bytes_are_refused() {
    let mut out = [0u8; MAX_MESSAGE];

    let length = StatusReply {
        mac: [2; 6],
        address: [10, 0, 2, 15],
        prefix: 24,
        device_ok: true,
        counters: Counters::default(),
        arp: [None; MAX_ARP],
    }
    .encode(&mut out);
    let status = out[..length].to_vec();

    let length = ConnectionsReply {
        counters: TcpCounters::default(),
        connections: [None; MAX_CONNECTIONS],
    }
    .encode(&mut out);
    let connections = out[..length].to_vec();

    let config = ConfigReply {
        state: DhcpState::Bound,
        address: [10, 0, 2, 15],
        prefix: 24,
        router: [10, 0, 2, 2],
        dns: [10, 0, 2, 3],
        server: [10, 0, 2, 2],
        lease: 1,
        remaining: 1,
        dhcp: DhcpCounters::default(),
        dns_counters: DnsCounters::default(),
    }
    .encode();

    type Decodes = fn(&[u8]) -> bool;

    let cases: [(&str, Vec<u8>, Decodes); 7] = [
        (
            "ping",
            PingReply::failed(Status::TimedOut, 1).encode().to_vec(),
            |bytes| PingReply::decode(bytes).is_some(),
        ),
        (
            "resolve",
            ResolveReply::failed(Status::NotFound, Problem::None)
                .encode()
                .to_vec(),
            |bytes| ResolveReply::decode(bytes).is_some(),
        ),
        (
            "open",
            OpenReply::failed(Status::Refused).encode().to_vec(),
            |bytes| OpenReply::decode(bytes).is_some(),
        ),
        (
            "seed",
            SeedReply {
                source: SeedSource::Entropy,
            }
            .encode()
            .to_vec(),
            |bytes| SeedReply::decode(bytes).is_some(),
        ),
        ("status", status, |bytes| {
            StatusReply::decode(bytes).is_some()
        }),
        ("connections", connections, |bytes| {
            ConnectionsReply::decode(bytes).is_some()
        }),
        ("config", config.to_vec(), |bytes| {
            ConfigReply::decode(bytes).is_some()
        }),
    ];

    for (name, message, decodes) in cases {
        assert!(decodes(&message), "{name}");
        assert!(!decodes(&message[..message.len() - 1]), "{name} short");

        let mut long = message.clone();
        long.push(0);
        assert!(!decodes(&long), "{name} long");
    }
}

#[test]
fn statuses_describe_themselves() {
    fn is_error<E: core::error::Error>(_: &E) {}

    let mut seen = Vec::new();
    for code in 0..=14 {
        let status = Status::from_code(code).unwrap();
        is_error(&status);

        let text = status.to_string();
        assert!(!text.is_empty(), "{status:?}");
        assert_eq!(text, text.to_lowercase(), "{status:?}");
        assert!(!seen.contains(&text), "{text} repeats");
        seen.push(text);
    }

    assert_eq!(Status::Refused.to_string(), "connection refused");
}
