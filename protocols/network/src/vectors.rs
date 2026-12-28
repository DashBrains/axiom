//! The byte inventory is independent of the codecs. The same vectors drive
//! golden value assertions and all single-bit changes.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn hex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2));
    (0..text.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(text.get(start..start + 2).unwrap(), 16).unwrap())
        .collect()
}

fn vectors() -> impl Iterator<Item = (&'static str, Vec<u8>)> {
    include_str!("../vectors.txt").lines().map(|line| {
        let (name, bytes) = line.split_once('|').unwrap();
        (name, hex(bytes))
    })
}

fn request(bytes: &[u8], handles: usize) -> Option<Vec<u8>> {
    let (header, body) = RequestHeader::read(bytes).ok()?;
    let request = Request::decode_body(header, body, handles).ok()?;
    let mut out = [0; MAX_MESSAGE];
    let mut writer = Writer::new(&mut out);
    header.write(&mut writer).unwrap();
    request.write_body(&mut writer).unwrap();
    let size = writer.written();

    Some(out[..size].to_vec())
}

fn reply<R: Reply>(bytes: &[u8]) -> Option<Vec<u8>> {
    let header = serial_header(R::OPERATION).unwrap();
    match R::decode_for(header, bytes, 0) {
        Ok(value) => {
            let mut out = [0; MAX_MESSAGE];
            let length = value.encode_for(header, &mut out).unwrap();
            Some(out[..length].to_vec())
        }
        Err(ReplyError::Refused(Outcome(code))) => Some(header.reply_bytes(code).to_vec()),
        Err(ReplyError::Malformed(_)) => None,
    }
}

fn round_trip(name: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let hello = Hello::new(VERSION);
    match name {
        "request.hello" => Some(Hello::decode(bytes, 1).ok()?.encode().to_vec()),
        "request.open" => request(bytes, 1),
        name if name.starts_with("request.") => request(bytes, 0),
        name if name.starts_with("hello.") => Some(
            HelloReply::decode(hello, bytes, 0)
                .ok()?
                .encode(hello)
                .to_vec(),
        ),
        "reply.status" => reply::<StatusReply>(bytes),
        "reply.ping" => reply::<PingReply>(bytes),
        "reply.config" => reply::<ConfigReply>(bytes),
        "reply.resolve" | "outcome.bad_response" => reply::<ResolveReply>(bytes),
        "reply.open" => reply::<OpenReply>(bytes),
        "reply.connections" => reply::<ConnectionsReply>(bytes),
        "reply.seed" | "outcome.ok" => reply::<SeedReply>(bytes),
        name if name.starts_with("outcome.") => reply::<OpenReply>(bytes),
        name => {
            let message = match name.split_once('.').unwrap().0 {
                "client_stream" => stream::Message::from_client(bytes, 0, stream::InputState::Open),
                "service_stream" => {
                    stream::Message::from_service(bytes, 0, stream::InputState::Open)
                }
                _ => panic!("unknown vector {name}"),
            }
            .ok()?;
            let mut out = [0; MAX_MESSAGE];
            let length = message.encode(&mut out).unwrap();
            Some(out[..length].to_vec())
        }
    }
}

#[test]
fn assigned_numbers_and_golden_vectors_agree() {
    assert_nested_codes();
    let mut inventory = BTreeMap::new();
    let mut observed: BTreeMap<&str, BTreeSet<u8>> = BTreeMap::new();
    for line in include_str!("../numbers.txt").lines() {
        let (name, code) = line.split_once('|').unwrap();
        assert!(
            inventory
                .insert(name, code.parse::<u8>().unwrap())
                .is_none()
        );
    }

    for (name, bytes) in vectors() {
        let (namespace, _) = name.split_once('.').unwrap();
        let code = inventory.remove(name).unwrap();
        let actual = match namespace {
            "request" | "reply" => bytes[2],
            "outcome" | "hello" => bytes[3],
            "client_stream" | "service_stream" => bytes[0],
            _ => panic!("unknown namespace {namespace}"),
        };
        assert_eq!(actual, code, "{name}");
        assert!(
            observed.entry(namespace).or_default().insert(code),
            "{name}"
        );

        assert_eq!(round_trip(name, &bytes), Some(bytes.clone()), "{name}");
        check_golden_value(name, &bytes);
    }
    assert!(inventory.is_empty(), "missing vectors for {inventory:?}");
    let operations = [wire::HELLO]
        .into_iter()
        .chain(Request::TAGS.iter().copied());
    assert_eq!(observed["request"], operations.collect());
    let replies = [
        StatusReply::OPERATION,
        PingReply::OPERATION,
        ConfigReply::OPERATION,
        ResolveReply::OPERATION,
        OpenReply::OPERATION,
        ConnectionsReply::OPERATION,
        SeedReply::OPERATION,
    ];
    assert_eq!(
        observed["reply"],
        replies.map(|tag| tag | 0x80).into_iter().collect()
    );
    assert_eq!(observed["outcome"], Status::CODES.iter().copied().collect());
    assert_eq!(
        observed["hello"],
        HelloStatus::CODES.iter().copied().collect()
    );
    assert_eq!(
        observed["client_stream"],
        [stream::DATA, stream::SHUTDOWN].into_iter().collect()
    );
    assert_eq!(
        observed["service_stream"],
        [stream::DATA, stream::CLOSE].into_iter().collect()
    );
    assert_eq!(
        observed["client_stream"]
            .union(&observed["service_stream"])
            .copied()
            .collect::<BTreeSet<_>>(),
        stream::Message::TAGS.iter().copied().collect()
    );
}

fn assert_nested_codes() {
    macro_rules! pin {
        ($ty:ident: $($variant:ident = $code:literal),+ $(,)?) => {
            assert_eq!($ty::CODES, &[$($code),+]);
            $(assert_eq!($ty::from_code($code), Some($ty::$variant));)+
        };
    }
    pin!(ArpState: Reachable = 1, Incomplete = 2, Failed = 3);
    assert_eq!(
        DropReason::ALL.map(|reason| (reason.index(), reason.name())),
        [
            (0, "not-for-us"),
            (1, "unsupported"),
            (2, "truncated"),
            (3, "malformed"),
            (4, "checksum"),
            (5, "length"),
            (6, "fragment"),
        ]
    );
    pin!(DhcpState: Init = 0, Selecting = 1, Requesting = 2, Bound = 3, Renewing = 4, Rebinding = 5);
    pin!(TcpState:
        Closed = 0, SynSent = 1, Established = 2, FinWait1 = 3, FinWait2 = 4,
        Closing = 5, TimeWait = 6, CloseWait = 7, LastAck = 8,
    );
    pin!(Problem: None = 0, Truncated = 1, Oversized = 2, Malformed = 3);
    pin!(SeedSource: Entropy = 1, Predictable = 2);
}

fn check_golden_value(name: &str, bytes: &[u8]) {
    let hello = Hello::new(VERSION);
    match name {
        "request.hello" => assert_eq!(Hello::decode(bytes, 1), Ok(hello)),
        "hello.ok" | "hello.busy" | "hello.unsupported" => {
            let status = match name {
                "hello.ok" => HelloStatus::Accepted,
                "hello.busy" => HelloStatus::Busy,
                _ => HelloStatus::Unsupported,
            };
            assert_eq!(
                HelloReply::decode(hello, bytes, 0),
                Ok(HelloReply {
                    status: status.into(),
                    version: VERSION
                })
            );
        }
        "reply.status" => assert_eq!(
            StatusReply::decode(bytes, 0),
            Ok(StatusReply {
                mac: [2; 6],
                address: [10, 0, 2, 15],
                prefix: 24,
                device_ok: true,
                counters: Counters {
                    received: 1,
                    sent: 2,
                    send_failed: 3,
                    arp_requests: 4,
                    arp_replies: 5,
                    echo_answered: 6,
                    echo_replies: 7,
                    dropped: [8, 9, 10, 11, 12, 13, 14],
                },
                arp: [
                    Some(ArpEntry {
                        address: [10, 0, 2, 2],
                        mac: [2, 0, 0, 0, 0, 1],
                        state: ArpState::Reachable
                    }),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ],
            })
        ),
        "reply.ping" => assert_eq!(
            PingReply::decode(bytes, 0),
            Ok(PingReply {
                status: Status::Ok,
                seq: 7,
                ttl: 64,
                rtt: 3,
                length: 1,
                matched: true,
            })
        ),
        "reply.config" => assert_eq!(
            ConfigReply::decode(bytes, 0),
            Ok(ConfigReply {
                state: DhcpState::Bound,
                address: [10, 0, 2, 15],
                prefix: 24,
                router: [10, 0, 2, 2],
                dns: [10, 0, 2, 3],
                server: [10, 0, 2, 4],
                lease: 3600,
                remaining: 3599,
                dhcp: DhcpCounters {
                    discovers: 0x21,
                    offers: 0x22,
                    requests: 0x23,
                    acks: 0x24,
                    naks: 0x25,
                    ignored: 0x26,
                    renewals: 0x27,
                },
                dns_counters: DnsCounters {
                    queries: 0x31,
                    answers: 0x32,
                    cache_hits: 0x33,
                    mismatched: 0x34,
                    truncated: 0x35,
                    oversized: 0x36,
                    malformed: 0x37,
                    not_found: 0x38,
                    server_failure: 0x39,
                    no_address: 0x3a,
                },
            })
        ),
        "reply.resolve" => assert_eq!(
            ResolveReply::decode(bytes, 0),
            Ok(ResolveReply {
                status: Status::Ok,
                address: [10, 0, 2, 2],
                ttl: 60,
                cached: true,
                problem: Problem::None,
            })
        ),
        "reply.open" => assert_eq!(
            OpenReply::decode(bytes, 0),
            Ok(OpenReply {
                status: Status::Ok,
                local_port: 49200,
                mss: 1460,
            })
        ),
        "reply.connections" => assert_eq!(
            ConnectionsReply::decode(bytes, 0),
            Ok(ConnectionsReply {
                counters: TcpCounters {
                    opened: 0x41,
                    established: 0x42,
                    refused: 0x43,
                    reset: 0x44,
                    timed_out: 0x45,
                    aborted: 0x46,
                    retransmissions: 0x47,
                    segments_in: 0x48,
                    segments_out: 0x49,
                    invalid: 0x4a,
                },
                connections: [
                    Some(ConnectionEntry {
                        state: TcpState::Established,
                        local_port: 49200,
                        remote: [10, 0, 2, 2],
                        remote_port: 7,
                        sent: 0x4b,
                        received: 0x4c,
                    }),
                    None,
                ],
            })
        ),
        "reply.seed" | "outcome.ok" => assert_eq!(
            SeedReply::decode(bytes, 0),
            Ok(SeedReply {
                source: SeedSource::Entropy
            })
        ),
        "outcome.bad_response" => assert_eq!(
            ResolveReply::decode(bytes, 0),
            Ok(ResolveReply::failed(
                Status::BadResponse,
                Problem::Malformed
            ))
        ),
        "client_stream.data" | "service_stream.data" => assert_eq!(
            stream::Message::decode(bytes, 0),
            Ok(stream::Message::Data { bytes: &[0xaa] })
        ),
        "client_stream.shutdown" => assert_eq!(
            stream::Message::decode(bytes, 0),
            Ok(stream::Message::Shutdown)
        ),
        "service_stream.close" => assert_eq!(
            stream::Message::decode(bytes, 0),
            Ok(stream::Message::Close { status: Status::Ok })
        ),
        name if name.starts_with("outcome.") => {
            let status = Status::from_code(bytes[3]).unwrap();
            assert_eq!(OpenReply::decode(bytes, 0), Ok(OpenReply::failed(status)));
        }
        name => {
            let wanted = match name {
                "request.status" => Request::Status,
                "request.ping" => Request::Ping {
                    to: [10, 0, 2, 2],
                    seq: 7,
                    timeout: 300,
                    data: b"x",
                },
                "request.config" => Request::Config,
                "request.resolve" => Request::Resolve {
                    timeout: 200,
                    name: b"example.com",
                },
                "request.open" => Request::Open {
                    to: [10, 0, 2, 2],
                    port: 7,
                    timeout: 500,
                },
                "request.connections" => Request::Connections,
                "request.seed" => Request::Seed,
                _ => panic!("unknown vector {name}"),
            };
            let (header, body) = RequestHeader::read(bytes).unwrap();
            assert_eq!(
                Request::decode_body(header, body, wanted.handle_count()),
                Ok(wanted)
            );
        }
    }
}

#[test]
fn every_single_bit_change_is_rejected_or_canonical() {
    for (name, bytes) in vectors() {
        for position in 0..bytes.len() {
            for bit in 0..8 {
                let mut changed = bytes.clone();
                changed[position] ^= 1 << bit;
                if let Some(encoded) = round_trip(name, &changed) {
                    assert_eq!(changed, encoded, "{name}, byte {position}, bit {bit}");
                }
            }
        }
    }
}

#[test]
fn streams_enforce_sender_terminal_order_and_limits() {
    use stream::Message;
    let bytes = [0x55; stream::MAX_DATA + 1];
    let mut out = [0; MAX_MESSAGE];
    assert_eq!(
        Message::Data { bytes: &bytes }.encode(&mut out),
        Err(Error::TooLong)
    );
    let payload = &bytes[..stream::MAX_DATA];
    assert_eq!(
        Message::Data { bytes: payload }.encode(&mut out),
        Ok(MAX_MESSAGE)
    );
    assert_eq!(
        Message::from_client(&out, 0, stream::InputState::Open),
        Ok(Message::Data { bytes: payload })
    );
    assert_eq!(
        Message::from_service(&out, 0, stream::InputState::Open),
        Ok(Message::Data { bytes: payload })
    );
    assert_eq!(
        Message::from_service(&out, 0, stream::InputState::Finished),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        Message::from_client(&out, 0, stream::InputState::Finished),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        Message::decode(&[stream::DATA], 0),
        Err(Error::InvalidValue)
    );
    assert_eq!(Message::decode(&out, 1), Err(Error::WrongHandles));
    assert_eq!(
        Message::from_service(&stream::shutdown(), 0, stream::InputState::Open),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        Message::from_client(&stream::shutdown(), 0, stream::InputState::Finished),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        Message::from_client(&stream::close(Status::Ok), 0, stream::InputState::Open),
        Err(Error::WrongDirection)
    );
    assert_eq!(
        Message::from_service(&stream::close(Status::Ok), 0, stream::InputState::Finished),
        Err(Error::WrongDirection)
    );
}

#[test]
fn unknown_outcomes_preserve_the_byte_and_reject_a_body() {
    for (code, uncertain) in [(42, false), (255, true)] {
        let header = serial_header(RESOLVE).unwrap();
        let encoded = header.reply_bytes(code);
        let outcome = Outcome(code);
        assert_eq!(
            ResolveReply::decode(&encoded, 0),
            Err(ReplyError::Refused(outcome))
        );
        assert_eq!(outcome.may_have_changed(), uncertain);
        let mut body = encoded.to_vec();
        body.push(0);
        assert_eq!(
            ResolveReply::decode(&body, 0),
            Err(ReplyError::Malformed(Error::Trailing))
        );
    }
}
