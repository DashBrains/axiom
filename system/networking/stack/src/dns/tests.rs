//! Host tests of the DNS client against responses built byte by byte.

use super::*;

const SERVER: Ipv4Address = [10, 0, 2, 2];

fn name(text: &str) -> Name {
    Name::parse(text.as_bytes()).unwrap()
}

/// A name in wire form (no compression).
fn wire(text: &str) -> Vec<u8> {
    let mut out = vec![];
    for label in text.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out
}

/// A response header and question for `question` (wire form).
fn header(id: u16, flags: u16, question: &[u8], answers: u16) -> Vec<u8> {
    let mut out = id.to_be_bytes().to_vec();
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&answers.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(question);
    out.extend_from_slice(&[0, 1, 0, 1]);
    out
}

fn record(owner: &[u8], kind: u16, ttl: u32, data: &[u8]) -> Vec<u8> {
    let mut out = owner.to_vec();
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// A pointer to the question's name (offset 12).
const TO_QUESTION: [u8; 2] = [0xc0, 12];

fn answer(id: u16, text: &str, address: Ipv4Address, ttl: u32) -> Vec<u8> {
    let mut out = header(id, 0x8180, &wire(text), 1);
    out.extend(record(&TO_QUESTION, 1, ttl, &address));
    out
}

#[test]
fn queries_are_exact() {
    let mut out = [0u8; MAX_MESSAGE];
    let length = write_query(&mut out, 0x1234, &name("Peer.Axiom.test"));
    let mut expected = vec![0x12, 0x34, 0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    expected.extend(wire("peer.axiom.test"));
    expected.extend_from_slice(&[0, 1, 0, 1]);
    assert_eq!(&out[..length], &expected[..]);
}

#[test]
fn names_to_look_up_are_checked() {
    for good in ["test", "a.b", "peer.axiom.test", "x-1.y2", &"a".repeat(63)] {
        assert!(Name::parse(good.as_bytes()).is_some(), "{good}");
    }
    let long = ["a"; 127].join(".");
    assert_eq!(long.len(), 253);
    assert!(Name::parse(long.as_bytes()).is_some());
    for bad in [
        "".to_string(),
        ".".to_string(),
        "a..b".to_string(),
        "a.".to_string(),
        "-a.b".to_string(),
        "a-.b".to_string(),
        "a_b".to_string(),
        "a b".to_string(),
        "a".repeat(64),
        format!("{long}.a"),
    ] {
        assert!(Name::parse(bad.as_bytes()).is_none(), "{bad}");
    }
}

#[test]
fn answers_are_found_through_compression_case_and_cnames() {
    let peer = name("peer.axiom.test");
    assert_eq!(
        parse_response(&answer(7, "PEER.axiom.TEST", SERVER, 60), 7, &peer),
        Ok(Answer {
            address: SERVER,
            ttl: 60
        })
    );
    // alias -> peer, the A record's owner compressed to the CNAME's data.
    let alias = name("alias.axiom.test");
    let mut response = header(8, 0x8180, &wire("alias.axiom.test"), 3);
    let cname_data_at = response.len() + 12;
    let mut target = b"\x04peer".to_vec();
    target.extend_from_slice(&[0xc0, 18]); // "axiom.test" in the question
    response.extend(record(&TO_QUESTION, 5, 300, &target));
    // An unrelated record is skipped.
    response.extend(record(&TO_QUESTION, 16, 300, b"\x03txt"));
    response.extend(record(&[0xc0, cname_data_at as u8], 1, 30, &[10, 0, 2, 2]));
    assert_eq!(
        parse_response(&response, 8, &alias),
        Ok(Answer {
            address: SERVER,
            ttl: 30
        })
    );
    // A TTL with the top bit set is 0; a long one is capped.
    assert_eq!(
        parse_response(&answer(7, "peer.axiom.test", SERVER, 0x8000_0000), 7, &peer).map(|a| a.ttl),
        Ok(0)
    );
    assert_eq!(
        parse_response(&answer(7, "peer.axiom.test", SERVER, 10_000_000), 7, &peer).map(|a| a.ttl),
        Ok(MAX_TTL)
    );
}

#[test]
fn bad_responses_are_refused_by_reason() {
    let peer = name("peer.axiom.test");
    let good = answer(7, "peer.axiom.test", SERVER, 60);
    let with = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] = value;
        bytes
    };
    let question_end = 12 + wire("peer.axiom.test").len() + 4;
    let mut self_pointer = header(7, 0x8180, &wire("peer.axiom.test"), 1);
    let at = self_pointer.len() as u8;
    self_pointer.extend(record(&[0xc0, at], 1, 60, &SERVER));
    let mut forward_loop = header(7, 0x8180, &wire("peer.axiom.test"), 1);
    let at = forward_loop.len() as u8;
    // A pointer to a pointer just after it, which points back: a loop.
    forward_loop.extend(record(&[0xc0, at + 2, 0xc0, at], 1, 60, &SERVER));
    let mut cnames = header(7, 0x8180, &wire("peer.axiom.test"), 9);
    // peer -> x -> peer -> x ...: more than 8 aliases.
    let x_at = cnames.len() + 12;
    cnames.extend(record(&TO_QUESTION, 5, 60, &wire("x")));
    for i in 0..8 {
        let owner = if i % 2 == 0 {
            vec![0xc0, x_at as u8]
        } else {
            TO_QUESTION.to_vec()
        };
        let data = if i % 2 == 0 {
            TO_QUESTION.to_vec()
        } else {
            vec![0xc0, x_at as u8]
        };
        cnames.extend(record(&owner, 5, 60, &data));
    }
    let mut too_long_name = header(7, 0x8180, &wire("peer.axiom.test"), 1);
    too_long_name.extend(record(&wire(&["abcdefghi"; 26].join(".")), 1, 60, &SERVER));
    let cases: Vec<(&str, Vec<u8>, Failure)> = vec![
        (
            "over 512 bytes",
            {
                let mut b = good.clone();
                b.resize(513, 0);
                b
            },
            Failure::Oversized,
        ),
        (
            "shorter than a header",
            good[..11].to_vec(),
            Failure::Malformed,
        ),
        (
            "another ID",
            answer(8, "peer.axiom.test", SERVER, 60),
            Failure::Mismatched,
        ),
        (
            "another name",
            answer(7, "other.axiom.test", SERVER, 60),
            Failure::Mismatched,
        ),
        (
            "another type",
            with(question_end - 3, 28),
            Failure::Mismatched,
        ),
        ("not a response", with(2, 0x01), Failure::Malformed),
        ("another opcode", with(2, 0x81 | 0x10), Failure::Malformed),
        ("two questions", with(5, 2), Failure::Malformed),
        ("truncated", with(2, 0x83), Failure::Truncated),
        ("NXDOMAIN", with(3, 0x83), Failure::NotFound),
        ("SERVFAIL", with(3, 0x82), Failure::ServerFailure),
        ("REFUSED", with(3, 0x85), Failure::ServerFailure),
        (
            "no answer",
            {
                let mut b = header(7, 0x8180, &wire("peer.axiom.test"), 0);
                b.truncate(b.len());
                b
            },
            Failure::NoAddress,
        ),
        (
            "only another name's address",
            {
                let mut b = header(7, 0x8180, &wire("peer.axiom.test"), 1);
                b.extend(record(&wire("x"), 1, 60, &SERVER));
                b
            },
            Failure::NoAddress,
        ),
        (
            "a 5-byte address",
            {
                let mut b = header(7, 0x8180, &wire("peer.axiom.test"), 1);
                b.extend(record(&TO_QUESTION, 1, 60, &[1, 2, 3, 4, 5]));
                b
            },
            Failure::Malformed,
        ),
        (
            "data past the end",
            {
                let mut b = good.clone();
                b.truncate(b.len() - 1);
                b
            },
            Failure::Malformed,
        ),
        ("more answers than present", with(7, 2), Failure::Malformed),
        ("33 answers", with(7, 33), Failure::Malformed),
        ("a pointer to itself", self_pointer, Failure::Malformed),
        ("pointers in a loop", forward_loop, Failure::Malformed),
        (
            "a pointer past the end",
            {
                let mut b = header(7, 0x8180, &wire("peer.axiom.test"), 1);
                b.extend(record(&[0xc0, 0xff], 1, 60, &SERVER));
                b
            },
            Failure::Malformed,
        ),
        (
            "a label past the end",
            {
                let mut b = header(7, 0x8180, &[4, b'p'], 0);
                b.truncate(14);
                b
            },
            Failure::Malformed,
        ),
        ("an extended label type", with(12, 0x44), Failure::Malformed),
        ("a name over 253 bytes", too_long_name, Failure::Malformed),
        (
            "a label with a space",
            answer(7, "pe r.axiom.test", SERVER, 60),
            Failure::Malformed,
        ),
        ("more than 8 aliases", cnames, Failure::Malformed),
    ];
    for (what, bytes, failure) in cases {
        assert_eq!(parse_response(&bytes, 7, &peer), Err(failure), "{what}");
    }
}

#[test]
fn the_cache_keeps_answers_for_their_ttl() {
    let mut cache = Cache::new();
    let peer = name("peer.axiom.test");
    cache.insert(
        &peer,
        Answer {
            address: SERVER,
            ttl: 2,
        },
        0,
    );
    assert_eq!(
        cache.lookup(&peer, 50),
        Some(Answer {
            address: SERVER,
            ttl: 1
        })
    );
    assert_eq!(cache.lookup(&peer, 200), None, "expired");
    cache.insert(
        &peer,
        Answer {
            address: SERVER,
            ttl: 0,
        },
        0,
    );
    assert_eq!(cache.lookup(&peer, 0), None, "a TTL of 0 is not cached");
    // Full: the least recently used goes.
    for i in 0..CACHE_ENTRIES as u8 {
        cache.insert(
            &name(&format!("h{i}.test")),
            Answer {
                address: [10, 0, 2, i],
                ttl: 60,
            },
            u64::from(i),
        );
    }
    assert!(cache.lookup(&name("h0.test"), 20).is_some());
    cache.insert(
        &peer,
        Answer {
            address: SERVER,
            ttl: 60,
        },
        21,
    );
    assert!(cache.lookup(&name("h1.test"), 22).is_none());
    assert!(cache.lookup(&name("h0.test"), 22).is_some());
    assert!(cache.lookup(&peer, 22).is_some());
}

fn resolver() -> Resolver {
    let mut resolver = Resolver::new(42);
    resolver.set_server(Some(SERVER));
    resolver
}

/// Sends `slot`'s due query; returns its ID and port.
fn send(resolver: &mut Resolver, slot: usize, now: Ticks) -> (u16, u16) {
    let mut out = [0u8; MAX_MESSAGE];
    let outgoing = resolver.due(slot, now, &mut out).expect("due");
    assert_eq!(outgoing.server, SERVER);
    resolver.sent(slot, now);
    (u16::from_be_bytes([out[0], out[1]]), outgoing.port)
}

#[test]
fn lookups_are_answered_then_cached() {
    let mut r = resolver();
    let peer = name("peer.axiom.test");
    assert_eq!(r.start(0, &peer, 300, 0), Ok(None));
    let (id, port) = send(&mut r, 0, 0);
    assert!(port >= 49152);
    assert_eq!(r.port(0), Some(port));
    let mut out = [0u8; MAX_MESSAGE];
    assert_eq!(r.due(0, 50, &mut out), None, "not yet due again");
    assert_eq!(
        r.receive(
            SERVER,
            53,
            port,
            &answer(id, "peer.axiom.test", SERVER, 60),
            10
        ),
        Some((
            0,
            Outcome::Answered {
                answer: Answer {
                    address: SERVER,
                    ttl: 60
                },
                cached: false
            }
        ))
    );
    assert_eq!(r.port(0), None);
    assert_eq!(
        r.start(1, &peer, 300, 110),
        Ok(Some(Outcome::Answered {
            answer: Answer {
                address: SERVER,
                ttl: 59
            },
            cached: true
        }))
    );
    let counters = r.counters();
    assert_eq!(
        (counters.queries, counters.answers, counters.cache_hits),
        (1, 1, 1)
    );
}

#[test]
fn mismatched_responses_are_ignored_and_the_real_one_taken() {
    let mut r = resolver();
    let peer = name("peer.axiom.test");
    r.start(0, &peer, 300, 0).unwrap();
    let (id, port) = send(&mut r, 0, 0);
    let real = answer(id, "peer.axiom.test", SERVER, 60);
    assert_eq!(
        r.receive(
            SERVER,
            53,
            port,
            &answer(id ^ 1, "peer.axiom.test", SERVER, 60),
            1
        ),
        None
    );
    assert_eq!(
        r.receive(
            SERVER,
            53,
            port,
            &answer(id, "evil.test", [6, 6, 6, 6], 60),
            1
        ),
        None
    );
    assert_eq!(
        r.receive([10, 0, 2, 9], 53, port, &real, 1),
        None,
        "another sender"
    );
    assert_eq!(
        r.receive(SERVER, 5353, port, &real, 1),
        None,
        "another port"
    );
    assert_eq!(r.counters().mismatched, 4);
    assert!(matches!(
        r.receive(SERVER, 53, port, &real, 2),
        Some((0, Outcome::Answered { .. }))
    ));
}

#[test]
fn unanswered_queries_are_resent_then_time_out() {
    let mut r = resolver();
    r.start(2, &name("peer.axiom.test"), 400, 0).unwrap();
    let mut sends = vec![];
    let mut now = 0;
    loop {
        if let Some((slot, _)) = r.expired(now) {
            assert_eq!(slot, 2);
            break;
        }
        let mut out = [0u8; MAX_MESSAGE];
        if r.due(2, now, &mut out).is_some() {
            r.sent(2, now);
            sends.push(now);
        }
        now = r.next_deadline().unwrap();
    }
    assert_eq!(sends, [0, RETRY, 2 * RETRY]);
    assert_eq!(now, 400);
    assert_eq!(r.next_deadline(), None);
    assert_eq!(r.counters().queries, SENDS);
}

#[test]
fn failures_end_the_query_and_are_counted() {
    let mut r = resolver();
    let peer = name("peer.axiom.test");
    r.start(0, &peer, 300, 0).unwrap();
    let (id, port) = send(&mut r, 0, 0);
    let mut truncated = answer(id, "peer.axiom.test", SERVER, 60);
    truncated[2] |= 0x02;
    assert_eq!(
        r.receive(SERVER, 53, port, &truncated, 1),
        Some((0, Outcome::Failed(Failure::Truncated)))
    );
    assert_eq!(r.counters().truncated, 1);
    // Without a server: no query.
    let mut none = Resolver::new(1);
    assert_eq!(none.start(0, &peer, 300, 0), Err(Failure::ServerFailure));
    // Ports differ between queries; cancel frees one.
    let mut r = resolver();
    for slot in 0..QUERIES {
        r.start(slot, &name(&format!("h{slot}.test")), 300, 0)
            .unwrap();
    }
    let mut ports: Vec<_> = (0..QUERIES).map(|slot| r.port(slot).unwrap()).collect();
    ports.sort();
    ports.dedup();
    assert_eq!(ports.len(), QUERIES);
    assert!(r.cancel(3).is_some() && r.port(3).is_none());
    // A new server forgets the cache.
    r.cache.insert(
        &peer,
        Answer {
            address: SERVER,
            ttl: 60,
        },
        0,
    );
    r.set_server(Some([10, 0, 2, 3]));
    assert_eq!(r.cache.lookup(&peer, 1), None);
}

#[test]
fn damaged_responses_never_panic() {
    let peer = name("peer.axiom.test");
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let original = answer(7, "peer.axiom.test", SERVER, 60);
    for _ in 0..50_000 {
        let mut bytes = original.clone();
        for _ in 0..(next() % 4 + 1) {
            let at = (next() as usize) % bytes.len();
            bytes[at] = next() as u8;
        }
        if next() % 4 == 0 {
            bytes.truncate((next() as usize) % bytes.len());
        }
        let _ = parse_response(&bytes, 7, &peer);
    }
}

#[test]
fn nothing_is_sent_at_the_deadline() {
    let mut r = resolver();
    r.start(0, &name("peer.axiom.test"), 200, 0).unwrap();
    let mut out = [0u8; MAX_MESSAGE];
    assert!(r.due(0, 0, &mut out).is_some());
    r.sent(0, 0);
    assert!(r.due(0, 100, &mut out).is_some());
    r.sent(0, 100);
    assert_eq!(
        r.due(0, 200, &mut out),
        None,
        "a third send would be at the deadline"
    );
    assert_eq!(r.expired(200).map(|(slot, _)| slot), Some(0));
}
