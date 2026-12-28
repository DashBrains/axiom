use super::*;

fn decode_request(bytes: &[u8], handles: usize) -> Result<Request<'_>, Error> {
    let (header, body) = RequestHeader::read(bytes)?;
    Request::decode_body(header, body, handles)
}

fn reply_bytes<R: Reply>(reply: &R) -> Vec<u8> {
    let mut bytes = [0; MAX_MESSAGE];
    let header = serial_header(R::OPERATION).unwrap();
    let length = reply.encode_for(header, &mut bytes).unwrap();
    bytes[..length].to_vec()
}

#[test]
fn requests_round_trip() {
    let mut out = [0u8; MAX_MESSAGE];
    let length = Request::Status.encode(&mut out).unwrap();
    assert_eq!(decode_request(&out[..length], 0), Ok(Request::Status));

    let data = [7u8; MAX_PING_DATA];
    let ping = Request::Ping {
        to: [10, 0, 2, 2],
        seq: 0x1234,
        timeout: 300,
        data: &data,
    };
    let length = ping.encode(&mut out).unwrap();
    assert_eq!(length, PING_HEADER + MAX_PING_DATA);
    assert_eq!(decode_request(&out[..length], 0), Ok(ping));
    assert_eq!(
        &out[..PING_HEADER],
        &[2, 0, 3, 10, 0, 2, 2, 0x34, 0x12, 44, 1]
    );
}

#[test]
fn encoding_refuses_data_and_names_that_do_not_fit() {
    let mut out = [0; MAX_MESSAGE];
    let data = [7; MAX_PING_DATA + 10];
    let ping = Request::Ping {
        to: [10, 0, 2, 2],
        seq: 1,
        timeout: 10,
        data: &data,
    };
    assert_eq!(ping.encode(&mut out), Err(Error::TooLong));

    let name = [b'a'; MAX_NAME + 10];
    let resolve = Request::Resolve {
        timeout: 10,
        name: &name,
    };
    assert_eq!(resolve.encode(&mut out), Err(Error::TooLong));
    let resolve = Request::Resolve {
        timeout: 10,
        name: &name[..MAX_NAME],
    };
    let length = resolve.encode(&mut out).unwrap();
    assert_eq!(length, RESOLVE_HEADER + MAX_NAME);
    assert_eq!(length, MAX_MESSAGE - 1);
    assert_eq!(decode_request(&out[..length], 0), Ok(resolve));
}

#[test]
fn malformed_requests_are_refused() {
    let ping = |timeout: u16, data: usize| {
        let mut out = vec![2, 0, PING, 10, 0, 2, 2, 1, 0];
        out.extend_from_slice(&timeout.to_le_bytes());
        out.resize(out.len() + data, 0);
        out
    };
    assert!(decode_request(&ping(1, 0), 0).is_ok());
    assert!(decode_request(&ping(MAX_PING_TIMEOUT, MAX_PING_DATA), 0).is_ok());

    for (bad, error) in [
        (vec![], Error::Short),
        (vec![2], Error::Short),
        (vec![2, 0, STATUS, 0], Error::Trailing),
        (vec![2, 0, 1], Error::UnknownTag),
        (vec![2, 0, 99], Error::UnknownTag),
        (vec![2, 0, PING, 10, 0, 2, 2, 1, 0, 1], Error::Short),
        (ping(0, 0), Error::InvalidValue),
        (ping(MAX_PING_TIMEOUT + 1, 0), Error::InvalidValue),
        (ping(1, MAX_PING_DATA + 1), Error::TooLong),
    ] {
        assert_eq!(decode_request(&bad, 0), Err(error), "{bad:?}");
    }

    assert_eq!(decode_request(&[2, 0, 0], 0), Err(Error::InvalidValue));
    assert_eq!(
        decode_request(&[2, 0, 130, 0], 0),
        Err(Error::WrongDirection)
    );
    assert_eq!(decode_request(&[0, 0, STATUS], 0), Err(Error::InvalidValue));
    assert_eq!(decode_request(&[2, 0, STATUS], 1), Err(Error::WrongHandles));
    let header = serial_header(PING).unwrap();
    let refused = header.reply_bytes(Status::BadRequest as u8);
    assert_eq!(refused, [2, 0, 131, 6]);
    assert_eq!(
        PingReply::decode(&refused, 0).unwrap().status,
        Status::BadRequest
    );
    assert_eq!(
        PingReply::decode(&[3, 0, 131, 0], 0),
        Err(ReplyError::Malformed(Error::WrongReply))
    );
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
    let encoded = reply_bytes(&reply);
    assert_eq!(PingReply::decode(&encoded, 0), Ok(reply));

    let failed = PingReply::failed(Status::Unreachable, 0);
    assert_eq!(PingReply::decode(&reply_bytes(&failed), 0), Ok(failed));

    let mut bad = encoded.clone();
    bad[13] = 2;
    assert_eq!(
        PingReply::decode(&bad, 0),
        Err(ReplyError::Malformed(Error::InvalidValue))
    );

    bad = encoded.clone();
    bad[2] = 200;
    assert_eq!(
        PingReply::decode(&bad, 0),
        Err(ReplyError::Malformed(Error::WrongReply))
    );
    assert!(PingReply::decode(&encoded[..13], 0).is_err());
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
    let length = reply
        .encode_for(serial_header(STATUS).unwrap(), &mut out)
        .unwrap();
    assert_eq!(StatusReply::decode(&out[..length], 0), Ok(reply));
    assert!(StatusReply::decode(&out[..length - 1], 0).is_err());

    let mut full = reply;
    full.arp = [arp[0]; MAX_ARP];
    let length = full
        .encode_for(serial_header(STATUS).unwrap(), &mut out)
        .unwrap();
    assert!(length <= MAX_MESSAGE);
    assert_eq!(StatusReply::decode(&out[..length], 0), Ok(full));

    out[length - 1] = 9;
    assert!(StatusReply::decode(&out[..length], 0).is_err());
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
    let length = Request::Config.encode(&mut out).unwrap();
    assert_eq!(decode_request(&out[..length], 0), Ok(Request::Config));

    let name = [b'a'; MAX_NAME];
    let resolve = Request::Resolve {
        timeout: 200,
        name: &name,
    };
    let length = resolve.encode(&mut out).unwrap();
    assert_eq!(length, RESOLVE_HEADER + MAX_NAME);
    assert_eq!(decode_request(&out[..length], 0), Ok(resolve));

    let request = |timeout: u16, name: &[u8]| {
        let mut out = vec![2, 0, RESOLVE];
        out.extend_from_slice(&timeout.to_le_bytes());
        out.extend_from_slice(name);
        out
    };
    for (bad, expected) in [
        (request(200, b""), Error::InvalidValue),
        (request(0, b"x"), Error::InvalidValue),
        (request(MAX_PING_TIMEOUT + 1, b"x"), Error::InvalidValue),
        (request(200, &[b'a'; MAX_NAME + 1]), Error::TooLong),
        (vec![2, 0, CONFIG, 0], Error::Trailing),
        (vec![2, 0, RESOLVE, 1, 0], Error::InvalidValue),
    ] {
        assert_eq!(decode_request(&bad, 0), Err(expected), "{bad:?}");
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
    assert_eq!(ResolveReply::decode(&reply_bytes(&reply), 0), Ok(reply));

    let bad = ResolveReply::failed(Status::BadResponse, Problem::Malformed);
    assert_eq!(ResolveReply::decode(&reply_bytes(&bad), 0), Ok(bad));

    let mut broken = reply_bytes(&reply);
    assert_eq!(broken.len(), 13);
    broken.push(Problem::Malformed as u8);
    assert_eq!(
        ResolveReply::decode(&broken, 0),
        Err(ReplyError::Malformed(Error::Trailing))
    );
    assert_eq!(
        ResolveReply::decode(&[2, 0, 133, 11, 0], 0),
        Err(ReplyError::Malformed(Error::InvalidValue)),
    );
    assert_eq!(
        ResolveReply::decode(&[2, 0, 133, 11, 9], 0),
        Err(ReplyError::Malformed(Error::InvalidValue)),
    );
    let header = serial_header(RESOLVE).unwrap();
    let mut out = [0; MAX_MESSAGE];
    let bad_pair = ResolveReply::failed(Status::BadResponse, Problem::None);
    assert_eq!(
        bad_pair.encode_for(header, &mut out),
        Err(Error::InvalidValue)
    );
    let bad_success = ResolveReply {
        problem: Problem::Oversized,
        ..reply
    };
    assert_eq!(
        bad_success.encode_for(header, &mut out),
        Err(Error::InvalidValue)
    );
    let bad_failure = ResolveReply::failed(Status::TimedOut, Problem::Truncated);
    assert_eq!(
        bad_failure.encode_for(header, &mut out),
        Err(Error::InvalidValue)
    );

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
    let encoded = reply_bytes(&config);
    assert!(encoded.len() <= MAX_MESSAGE);
    assert_eq!(ConfigReply::decode(&encoded, 0), Ok(config));

    let mut broken = encoded;
    broken[4] = 6;
    assert!(ConfigReply::decode(&broken, 0).is_err());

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
    let length = open.encode(&mut out).unwrap();
    assert_eq!(&out[..length], &[2, 0, OPEN, 10, 0, 2, 2, 7, 0, 0xf4, 1]);
    assert_eq!(decode_request(&out[..length], 1), Ok(open));

    let length = Request::Connections.encode(&mut out).unwrap();
    assert_eq!(decode_request(&out[..length], 0), Ok(Request::Connections));

    for (bad, handles, expected) in [
        (vec![2, 0, OPEN, 10, 0, 2, 2, 7, 0, 1], 1, Error::Short),
        (
            vec![2, 0, OPEN, 10, 0, 2, 2, 7, 0, 1, 0, 0],
            1,
            Error::Trailing,
        ),
        (
            vec![2, 0, OPEN, 10, 0, 2, 2, 0, 0, 1, 0],
            1,
            Error::InvalidValue,
        ),
        (
            vec![2, 0, OPEN, 10, 0, 2, 2, 7, 0, 0, 0],
            1,
            Error::InvalidValue,
        ),
        (vec![2, 0, CONNECTIONS, 0], 0, Error::Trailing),
    ] {
        assert_eq!(decode_request(&bad, handles), Err(expected), "{bad:?}");
    }

    let reply = OpenReply {
        status: Status::Ok,
        local_port: 49200,
        mss: 1460,
    };
    assert_eq!(OpenReply::decode(&reply_bytes(&reply), 0), Ok(reply));
    let failed = OpenReply::failed(Status::Refused);
    assert_eq!(
        OpenReply::decode(&reply_bytes(&failed), 0).map(|r| r.status),
        Ok(Status::Refused)
    );

    let length = Request::Seed.encode(&mut out).unwrap();
    assert_eq!(&out[..length], &[2, 0, SEED]);
    assert_eq!(decode_request(&out[..length], 0), Ok(Request::Seed));
    assert_eq!(decode_request(&[2, 0, SEED, 0], 0), Err(Error::Trailing));

    for source in [SeedSource::Entropy, SeedSource::Predictable] {
        let reply = SeedReply { source };
        assert_eq!(SeedReply::decode(&reply_bytes(&reply), 0), Ok(reply));
    }
    assert_eq!(
        reply_bytes(&SeedReply {
            source: SeedSource::Entropy
        }),
        [2, 0, 136, 0, 1]
    );

    for bad in [
        &[2, 0, 136, 0, 0][..],
        &[2, 0, 136, 0, 3],
        &[2, 0, 136, 0],
        &[2, 0, 136, 0, 1, 0],
        &[2, 0, 136, 6, 1],
        &[3, 0, 136, 0, 1],
        &[2, 0, 130, 0, 1],
    ] {
        assert!(SeedReply::decode(bad, 0).is_err(), "{bad:?}");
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
    let length = connections
        .encode_for(serial_header(CONNECTIONS).unwrap(), &mut out)
        .unwrap();
    assert_eq!(ConnectionsReply::decode(&out[..length], 0), Ok(connections));

    let empty = ConnectionsReply {
        counters: TcpCounters::default(),
        connections: [None; MAX_CONNECTIONS],
    };
    let length = empty
        .encode_for(serial_header(CONNECTIONS).unwrap(), &mut out)
        .unwrap();
    assert_eq!(ConnectionsReply::decode(&out[..length], 0), Ok(empty));

    out[length - 1] = 3;
    assert!(ConnectionsReply::decode(&out[..length], 0).is_err());
}

#[test]
fn replies_with_missing_or_extra_bytes_are_refused() {
    let status = reply_bytes(&StatusReply {
        mac: [2; 6],
        address: [10, 0, 2, 15],
        prefix: 24,
        device_ok: true,
        counters: Counters::default(),
        arp: [None; MAX_ARP],
    });
    let connections = reply_bytes(&ConnectionsReply {
        counters: TcpCounters::default(),
        connections: [None; MAX_CONNECTIONS],
    });
    let config = reply_bytes(&ConfigReply {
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
    });

    type Decodes = fn(&[u8]) -> bool;
    let cases: [(&str, Vec<u8>, Decodes); 7] = [
        (
            "ping",
            reply_bytes(&PingReply::failed(Status::TimedOut, 0)),
            |bytes| PingReply::decode(bytes, 0).is_ok(),
        ),
        (
            "resolve",
            reply_bytes(&ResolveReply::failed(Status::NotFound, Problem::None)),
            |bytes| ResolveReply::decode(bytes, 0).is_ok(),
        ),
        (
            "open",
            reply_bytes(&OpenReply::failed(Status::Refused)),
            |bytes| OpenReply::decode(bytes, 0).is_ok(),
        ),
        (
            "seed",
            reply_bytes(&SeedReply {
                source: SeedSource::Entropy,
            }),
            |bytes| SeedReply::decode(bytes, 0).is_ok(),
        ),
        ("status", status, |bytes| {
            StatusReply::decode(bytes, 0).is_ok()
        }),
        ("connections", connections, |bytes| {
            ConnectionsReply::decode(bytes, 0).is_ok()
        }),
        ("config", config, |bytes| {
            ConfigReply::decode(bytes, 0).is_ok()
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
    for &code in Status::CODES {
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

#[test]
fn arp_entries_with_an_unreachable_mac_are_refused() {
    let bytes = [10, 0, 2, 2, 2, 0, 0, 0, 0, 1, 3];
    assert_eq!(
        ArpEntry::read(&mut Reader::new(&bytes)),
        Err(Error::InvalidValue)
    );
    let entry = ArpEntry {
        address: [10, 0, 2, 2],
        mac: [2, 0, 0, 0, 0, 1],
        state: ArpState::Failed,
    };
    let mut out = [0; 11];
    assert_eq!(
        entry.write(&mut Writer::new(&mut out)),
        Err(Error::InvalidValue)
    );
}

#[test]
fn outcome_text_keeps_unknown_codes() {
    assert_eq!(
        Status::Unsupported.to_string(),
        "not supported by the service"
    );
    assert_eq!(
        ReplyError::Refused(Outcome(42)).to_string(),
        "request refused (outcome 42)"
    );
    assert_eq!(
        ReplyError::Refused(Outcome(255)).to_string(),
        "request outcome unknown (outcome 255)"
    );
}
