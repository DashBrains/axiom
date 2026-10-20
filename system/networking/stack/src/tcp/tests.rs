//! Host tests of the TCP client against a peer played byte by byte.

use super::*;
use crate::prng::Xorshift;

const US: Ipv4Address = [10, 0, 2, 15];
const PEER: Ipv4Address = [10, 0, 2, 2];
const PORT: u16 = 50000;
const PEER_PORT: u16 = 7;
const IRS: u32 = 7000;

fn plain_checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u64;
    for (index, byte) in bytes.iter().enumerate() {
        sum += if index % 2 == 0 {
            u64::from(*byte) << 8
        } else {
            u64::from(*byte)
        };
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !u16::try_from(sum).unwrap()
}

/// A peer segment without options; `fields` are its `(seq, ack, flags,
/// window)`.
fn peer(fields: (u32, u32, u8, u16), payload: &[u8]) -> Vec<u8> {
    peer_with_options(fields, &[], payload)
}

/// A peer segment, built independently of `write`.
fn peer_with_options(fields: (u32, u32, u8, u16), options: &[u8], payload: &[u8]) -> Vec<u8> {
    let (seq, ack, flags, window) = fields;
    let mut out = PEER_PORT.to_be_bytes().to_vec();
    out.extend_from_slice(&PORT.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ack.to_be_bytes());
    out.push(u8::try_from((20 + options.len()) / 4).unwrap() << 4);
    out.push(flags);
    out.extend_from_slice(&window.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(options);
    out.extend_from_slice(payload);
    let mut pseudo = PEER.to_vec();
    pseudo.extend_from_slice(&US);
    pseudo.extend_from_slice(&[0, 6]);
    pseudo.extend_from_slice(&u16::try_from(out.len()).unwrap().to_be_bytes());
    pseudo.extend_from_slice(&out);
    let sum = plain_checksum(&pseudo);
    out[16..18].copy_from_slice(&sum.to_be_bytes());
    out
}

/// Feeds a peer segment to the connection.
fn feed(c: &mut Connection, bytes: &[u8], now: Ticks) {
    let segment = parse(PEER, US, bytes).expect("a valid peer segment");
    assert!(c.matches(PEER, &segment));
    c.receive(&segment, now);
}

/// What the connection sends, parsed (with its checksum checked
/// independently).
#[derive(Debug, PartialEq, Eq)]
struct Out {
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: Vec<u8>,
}

fn drain(c: &mut Connection, now: Ticks) -> Vec<Out> {
    let mut sent = vec![];
    let mut buffer = [0u8; MAX_SEGMENT];
    for _ in 0..64 {
        let Some(length) = c.poll(now, &mut buffer) else {
            break;
        };
        let bytes = &buffer[..length];
        let mut pseudo = US.to_vec();
        pseudo.extend_from_slice(&PEER);
        pseudo.extend_from_slice(&[0, 6]);
        pseudo.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
        pseudo.extend_from_slice(bytes);
        assert_eq!(plain_checksum(&pseudo), 0, "checksum");
        let segment = parse(US, PEER, bytes).unwrap();
        assert_eq!(
            (segment.source_port, segment.destination_port),
            (PORT, PEER_PORT)
        );
        sent.push(Out {
            seq: segment.seq,
            ack: segment.ack,
            flags: segment.flags,
            window: segment.window,
            mss: segment.mss,
            payload: segment.payload.to_vec(),
        });
    }
    sent
}

const MSS_1000: [u8; 4] = [2, 4, 0x03, 0xe8];

/// A connection established at tick 0 with ISS `iss`, the peer's MSS 1000
/// and window `window`.
fn established(iss: u32, window: u16) -> Connection {
    let mut c = Connection::new();
    c.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        iss,
    );
    let syn = drain(&mut c, 0);
    assert_eq!(syn.len(), 1);
    feed(
        &mut c,
        &peer_with_options(
            (IRS, iss.wrapping_add(1), SYN | ACK, window),
            &MSS_1000,
            b"",
        ),
        1,
    );
    assert_eq!(c.state(), State::Established);
    let ack = drain(&mut c, 1);
    assert_eq!(ack.len(), 1);
    c
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| u8::try_from(i % 251).unwrap()).collect()
}

#[test]
fn segments_are_parsed_strictly() {
    let good = peer_with_options((1, 2, ACK, 100), &[1, 1, 2, 4, 0x05, 0xb4, 1, 0], b"data");
    let segment = parse(PEER, US, &good).unwrap();
    assert_eq!(
        (segment.seq, segment.ack, segment.mss, segment.payload),
        (1, 2, Some(1460), &b"data"[..])
    );
    let with = |at: usize, value: u8| {
        let mut bytes = good.clone();
        bytes[at] = value;
        bytes
    };
    let rechecked = |mut bytes: Vec<u8>| {
        bytes[16..18].copy_from_slice(&[0, 0]);
        let mut pseudo = PEER.to_vec();
        pseudo.extend_from_slice(&US);
        pseudo.extend_from_slice(&[0, 6]);
        pseudo.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_be_bytes());
        pseudo.extend_from_slice(&bytes);
        let sum = plain_checksum(&pseudo);
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
        bytes
    };
    for (what, bytes, reason) in [
        ("19 bytes", good[..19].to_vec(), DropReason::Truncated),
        (
            "a bad checksum",
            with(17, good[17] ^ 1),
            DropReason::Checksum,
        ),
        (
            "a data offset of 4",
            rechecked(with(12, 0x40)),
            DropReason::Malformed,
        ),
        (
            "a data offset past the end",
            {
                let mut bytes = peer((1, 2, ACK, 100), b"");
                bytes[12] = 0xf0;
                bytes
            },
            DropReason::Truncated,
        ),
        (
            "SYN and FIN",
            peer((1, 2, SYN | FIN, 100), b""),
            DropReason::Malformed,
        ),
        (
            "an option without a length",
            peer_with_options((1, 2, ACK, 100), &[1, 1, 1, 9], b""),
            DropReason::Malformed,
        ),
        (
            "an option of length 1",
            peer_with_options((1, 2, ACK, 100), &[3, 1, 0, 0], b""),
            DropReason::Malformed,
        ),
        (
            "an option past the header",
            peer_with_options((1, 2, ACK, 100), &[3, 9, 0, 0], b""),
            DropReason::Malformed,
        ),
        (
            "a 3-byte MSS option",
            peer_with_options((1, 2, ACK, 100), &[2, 3, 5, 0], b""),
            DropReason::Malformed,
        ),
    ] {
        assert_eq!(parse(PEER, US, &bytes), Err(reason), "{what}");
    }
    // Unknown options are skipped; the end option stops the walk.
    let skipped = peer_with_options(
        (1, 2, ACK, 100),
        &[8, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        b"",
    );
    assert_eq!(parse(PEER, US, &skipped).map(|s| s.mss), Ok(None));
    let ended = peer_with_options((1, 2, ACK, 100), &[0, 9, 9, 9], b"");
    assert_eq!(parse(PEER, US, &ended).map(|s| s.mss), Ok(None));
}

#[test]
fn the_handshake_takes_the_peers_mss_and_window() {
    let mut c = Connection::new();
    c.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1000,
    );
    assert_eq!(
        drain(&mut c, 0),
        [Out {
            seq: 1000,
            ack: 0,
            flags: SYN,
            window: 4096,
            mss: Some(1460),
            payload: vec![]
        }]
    );
    assert_eq!(c.next_deadline(), Some(FIRST_RTO));
    feed(
        &mut c,
        &peer_with_options((IRS, 1001, SYN | ACK, 2000), &MSS_1000, b""),
        5,
    );
    assert_eq!(
        (c.state(), c.mss(), c.next_deadline()),
        (State::Established, 1000, None)
    );
    assert_eq!(
        drain(&mut c, 5),
        [Out {
            seq: 1001,
            ack: IRS + 1,
            flags: ACK,
            window: 4096,
            mss: None,
            payload: vec![]
        }]
    );
    // Without an MSS option, 536.
    let mut d = Connection::new();
    d.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1000,
    );
    drain(&mut d, 0);
    feed(&mut d, &peer((IRS, 1001, SYN | ACK, 2000), b""), 1);
    assert_eq!(d.mss(), DEFAULT_MSS);
}

#[test]
fn sending_respects_the_mss_and_the_peers_window() {
    let mut c = established(1000, 2000);
    let data = pattern(3500);
    assert_eq!(c.send(&data), 3500);
    let first = drain(&mut c, 2);
    let sizes: Vec<_> = first.iter().map(|out| out.payload.len()).collect();
    assert_eq!(sizes, [1000, 1000], "the window allows 2000");
    assert_eq!(first[0].seq, 1001);
    assert_eq!(first[1].seq, 2001);
    // The peer acknowledges 1000 and keeps a 2000 window: 1000 more.
    feed(&mut c, &peer((IRS + 1, 2001, ACK, 2000), b""), 3);
    let next = drain(&mut c, 3);
    assert_eq!(
        (next.len(), next[0].seq, next[0].payload.len()),
        (1, 3001, 1000)
    );
    // Everything acknowledged, a wide window: the rest, with PSH.
    feed(&mut c, &peer((IRS + 1, 4001, ACK, 8000), b""), 4);
    let last = drain(&mut c, 4);
    assert_eq!(
        (last.len(), last[0].payload.len(), last[0].flags),
        (1, 500, ACK | PSH)
    );
    let mut all: Vec<u8> = first
        .iter()
        .chain(&next)
        .chain(&last)
        .flat_map(|o| o.payload.clone())
        .collect();
    assert_eq!(all.len(), 3500);
    assert_eq!(std::mem::take(&mut all), data);
    feed(&mut c, &peer((IRS + 1, 4501, ACK, 8000), b""), 5);
    assert_eq!(c.next_deadline(), None, "all acknowledged");
    // A full buffer takes what fits.
    assert_eq!(c.send(&pattern(BUFFER + 10)), BUFFER);
    assert_eq!(c.send_space(), 0);
}

#[test]
fn receiving_is_in_order_and_bounded_by_the_buffer() {
    let mut c = established(1000, 4000);
    let ack_of = |c: &mut Connection, now| drain(c, now).pop().map(|out| (out.ack, out.window));
    feed(&mut c, &peer((IRS + 1, 1001, ACK, 4000), b"hello"), 2);
    assert_eq!(ack_of(&mut c, 2), Some((IRS + 6, 4091)));
    // A retransmission overlapping what we have: only the new bytes.
    feed(&mut c, &peer((IRS + 1, 1001, ACK, 4000), b"hello world"), 3);
    assert_eq!(ack_of(&mut c, 3), Some((IRS + 12, 4085)));
    // A gap: dropped, and the expected byte asked for again.
    feed(&mut c, &peer((IRS + 20, 1001, ACK, 4000), b"later"), 4);
    assert_eq!(ack_of(&mut c, 4), Some((IRS + 12, 4085)));
    assert_eq!(c.counters().invalid, 1);
    let mut out = [0u8; 64];
    let n = c.peek(&mut out);
    assert_eq!(&out[..n], b"hello world");
    c.consume(n);
    // Fill the buffer: what does not fit is cut, and the window closes.
    let big = pattern(BUFFER + 100);
    let mut seq = IRS + 12;
    for chunk in big.chunks(1000) {
        feed(&mut c, &peer((seq, 1001, ACK, 4000), chunk), 5);
        seq += u32::try_from(chunk.len()).unwrap();
    }
    assert_eq!(c.readable(), BUFFER);
    let closed = drain(&mut c, 5).pop().unwrap();
    assert_eq!(
        (closed.ack, closed.window),
        (IRS + 12 + u32::try_from(BUFFER).unwrap(), 0)
    );
    // A zero window takes only an exact, empty segment.
    feed(
        &mut c,
        &peer(
            (IRS + 12 + u32::try_from(BUFFER).unwrap(), 1001, ACK, 4000),
            b"x",
        ),
        6,
    );
    assert_eq!(c.readable(), BUFFER);
    // Reading opens the window, and an update is sent.
    let mut sink = vec![0u8; 2000];
    let n = c.peek(&mut sink);
    assert_eq!(&sink[..n], &big[..2000]);
    c.consume(2000);
    let update = drain(&mut c, 7).pop().unwrap();
    assert_eq!((update.flags, update.window), (ACK, 2000));
}

#[test]
fn a_window_update_that_never_left_is_due_again() {
    let mut c = established(1000, 4000);
    let full = pattern(BUFFER);
    let mut seq = IRS + 1;
    for chunk in full.chunks(1000) {
        feed(&mut c, &peer((seq, 1001, ACK, 4000), chunk), 2);
        seq += u32::try_from(chunk.len()).unwrap();
    }
    assert_eq!(drain(&mut c, 2).pop().map(|out| out.window), Some(0));
    c.consume(BUFFER);
    let update = drain(&mut c, 3);
    assert_eq!(update.len(), 1);
    assert_eq!(update[0].window, u16::try_from(BUFFER).unwrap());
    // Say ARP was resolving: the update never left. Nothing is due on
    // its own, but once the caller says so, the same ACK goes out again.
    assert!(drain(&mut c, 4).is_empty());
    c.not_sent();
    let again = drain(&mut c, 5);
    assert_eq!(again.len(), 1);
    assert_eq!(
        (again[0].flags, again[0].ack, again[0].window),
        (ACK, seq, u16::try_from(BUFFER).unwrap())
    );
    // A peer's empty probe below the window is answered the same way.
    feed(&mut c, &peer((seq - 1, 1001, ACK, 4000), b""), 6);
    let answer = drain(&mut c, 6);
    assert_eq!(answer.len(), 1);
    assert_eq!(
        (answer[0].ack, answer[0].window),
        (seq, u16::try_from(BUFFER).unwrap())
    );
}

#[test]
fn lost_segments_are_retransmitted_with_backoff_then_given_up() {
    let mut c = established(1000, 4000);
    c.send(b"payload");
    let sent = drain(&mut c, 10);
    assert_eq!(sent[0].payload, b"payload");
    assert_eq!(c.next_deadline(), Some(10 + FIRST_RTO));
    // The timer fires: the same bytes again, and the timeout doubles.
    let again = drain(&mut c, 10 + FIRST_RTO);
    assert_eq!(
        (again.len(), again[0].seq, &again[0].payload[..]),
        (1, 1001, &b"payload"[..])
    );
    assert_eq!(c.counters().retransmissions, 1);
    assert_eq!(c.next_deadline(), Some(10 + FIRST_RTO + 2 * FIRST_RTO));
    // An acknowledgement stops it and resets the timeout.
    feed(&mut c, &peer((IRS + 1, 1008, ACK, 4000), b""), 400);
    assert_eq!(c.next_deadline(), None);
    c.send(b"more");
    drain(&mut c, 500);
    let mut times = vec![];
    while let Some(at) = c.next_deadline() {
        times.push(at - 500);
        drain(&mut c, at);
    }
    assert_eq!(times, [100, 300, 700, 1500, 2300, 3100]);
    assert_eq!(
        (c.state(), c.error()),
        (State::Closed, Some(Error::TimedOut))
    );
    assert_eq!(c.counters().retransmissions, 1 + MAX_RETRIES);
}

#[test]
fn an_unanswered_syn_times_out_and_a_rst_refuses() {
    let mut c = Connection::new();
    c.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1000,
    );
    let mut syns = 0;
    let mut now = 0;
    loop {
        syns += drain(&mut c, now)
            .iter()
            .filter(|out| out.flags == SYN)
            .count();
        match c.next_deadline() {
            Some(at) => now = at,
            None => break,
        }
    }
    assert_eq!(
        (syns, c.error()),
        (1 + MAX_RETRIES as usize, Some(Error::TimedOut))
    );
    let mut r = Connection::new();
    r.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1000,
    );
    drain(&mut r, 0);
    // A RST without a matching ACK is ignored; with one, refused.
    feed(&mut r, &peer((0, 999, RST | ACK, 0), b""), 1);
    assert_eq!(r.state(), State::SynSent);
    feed(&mut r, &peer((0, 1001, RST | ACK, 0), b""), 1);
    assert_eq!(
        (r.state(), r.error()),
        (State::Closed, Some(Error::Refused))
    );
    // A SYN-ACK acknowledging something else is ignored.
    let mut s = Connection::new();
    s.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1000,
    );
    drain(&mut s, 0);
    feed(&mut s, &peer((IRS, 1002, SYN | ACK, 100), b""), 1);
    feed(&mut s, &peer((IRS, 0, SYN, 100), b""), 1);
    assert_eq!((s.state(), s.counters().invalid), (State::SynSent, 2));
}

#[test]
fn invalid_segments_are_dropped_and_answered() {
    let mut c = established(1000, 4000);
    let before = c.counters().invalid;
    // Data far outside the window.
    feed(&mut c, &peer((IRS + 100_000, 1001, ACK, 4000), b"bogus"), 2);
    let dup = drain(&mut c, 2);
    assert_eq!((dup.len(), dup[0].ack, dup[0].flags), (1, IRS + 1, ACK));
    // A RST outside the window: ignored, no answer.
    feed(&mut c, &peer((IRS + 100_000, 0, RST, 0), b""), 3);
    assert!(drain(&mut c, 3).is_empty());
    // A RST in the window but not at RCV.NXT: a challenge ACK.
    feed(&mut c, &peer((IRS + 50, 0, RST, 0), b""), 4);
    assert_eq!(drain(&mut c, 4).len(), 1);
    // An ACK for data never sent.
    feed(&mut c, &peer((IRS + 1, 5000, ACK, 4000), b""), 5);
    assert_eq!(drain(&mut c, 5).len(), 1);
    // A SYN in a synchronized state: a challenge ACK.
    feed(&mut c, &peer((IRS + 1, 1001, SYN | ACK, 4000), b""), 6);
    assert_eq!(drain(&mut c, 6).len(), 1);
    // A segment without ACK.
    feed(&mut c, &peer((IRS + 1, 0, PSH, 4000), b"x"), 7);
    assert_eq!(c.counters().invalid - before, 6);
    assert_eq!(
        (c.state(), c.readable()),
        (State::Established, 0),
        "nothing taken"
    );
    // The exact RST resets.
    feed(&mut c, &peer((IRS + 1, 0, RST, 0), b""), 8);
    assert_eq!((c.state(), c.error()), (State::Closed, Some(Error::Reset)));
}

#[test]
fn an_active_close_goes_through_fin_wait_and_time_wait() {
    let mut c = established(1000, 4000);
    c.send(b"last");
    c.shutdown();
    assert_eq!(c.send(b"too late"), 0);
    let sent = drain(&mut c, 2);
    assert_eq!(
        sent.iter().map(|o| o.flags).collect::<Vec<_>>(),
        [ACK | PSH, FIN | ACK]
    );
    assert_eq!(sent[1].seq, 1005);
    assert_eq!(c.state(), State::FinWait1);
    feed(&mut c, &peer((IRS + 1, 1006, ACK, 4000), b""), 3);
    assert_eq!(c.state(), State::FinWait2);
    feed(&mut c, &peer((IRS + 1, 1006, FIN | ACK, 4000), b"bye"), 4);
    assert_eq!(c.state(), State::TimeWait);
    assert!(!c.at_end() && c.readable() == 3);
    assert_eq!(drain(&mut c, 4).pop().map(|o| o.ack), Some(IRS + 5));
    assert_eq!(c.next_deadline(), Some(4 + TIME_WAIT));
    drain(&mut c, 4 + TIME_WAIT);
    assert_eq!((c.state(), c.error()), (State::Closed, None));
}

#[test]
fn a_connection_half_closed_by_us_still_acknowledges_the_peers_data() {
    let mut c = established(1000, 4000);
    c.shutdown();
    let fin = drain(&mut c, 2);
    assert_eq!(fin.len(), 1);
    assert_eq!((fin[0].flags, fin[0].seq), (FIN | ACK, 1001));
    feed(&mut c, &peer((IRS + 1, 1002, ACK, 4000), b""), 3);
    assert_eq!(c.state(), State::FinWait2);
    assert_eq!(c.next_deadline(), None, "our FIN is acknowledged");

    // Nothing is outstanding, so nothing is sent, now or later.
    assert!(drain(&mut c, 3).is_empty());
    assert!(drain(&mut c, 3 + 10 * MAX_RTO).is_empty());

    // The peer may keep sending: its data is acknowledged, none of ours
    // is repeated.
    feed(&mut c, &peer((IRS + 1, 1002, ACK, 4000), b"still open"), 4);
    let acks = drain(&mut c, 4);
    assert_eq!(acks.len(), 1);
    assert_eq!((acks[0].flags, acks[0].seq), (ACK, 1002));
    assert_eq!(acks[0].ack, IRS + 11);
    assert!(acks[0].payload.is_empty());
    assert_eq!(c.state(), State::FinWait2);
    assert_eq!(c.counters().retransmissions, 0);
}

#[test]
fn a_passive_close_and_a_simultaneous_one() {
    let mut c = established(1000, 4000);
    feed(&mut c, &peer((IRS + 1, 1001, FIN | ACK, 4000), b"end"), 2);
    assert_eq!(c.state(), State::CloseWait);
    assert!(!c.at_end());
    c.consume(3);
    assert!(c.at_end());
    c.shutdown();
    let fin = drain(&mut c, 3);
    assert_eq!(
        (fin.last().unwrap().flags, c.state()),
        (FIN | ACK, State::LastAck)
    );
    feed(&mut c, &peer((IRS + 5, 1002, ACK, 4000), b""), 4);
    assert_eq!((c.state(), c.error()), (State::Closed, None));

    // Both FINs cross: CLOSING, then TIME-WAIT once ours is acknowledged.
    let mut s = established(1000, 4000);
    s.shutdown();
    drain(&mut s, 2);
    feed(&mut s, &peer((IRS + 1, 1001, FIN | ACK, 4000), b""), 3);
    assert_eq!(s.state(), State::Closing);
    feed(&mut s, &peer((IRS + 2, 1002, ACK, 4000), b""), 4);
    assert_eq!(s.state(), State::TimeWait);
    // A lost FIN is sent again.
    let mut l = established(1000, 4000);
    l.shutdown();
    drain(&mut l, 2);
    let again = drain(&mut l, 2 + FIRST_RTO);
    assert_eq!((again[0].flags, again[0].seq), (FIN | ACK, 1001));
}

#[test]
fn an_acknowledgement_that_arrives_after_a_retransmission_is_taken() {
    let mut c = established(1000, 4000);
    let data = pattern(3000);
    c.send(&data);
    let sent = drain(&mut c, 2);
    assert_eq!(
        sent.iter().map(|out| out.seq).collect::<Vec<_>>(),
        [1001, 2001, 3001]
    );

    // The peer takes the first two segments and shrinks its window; the
    // timer then sends the third again alone.
    feed(&mut c, &peer((IRS + 1, 2001, ACK, 1000), b""), 3);
    let again = drain(&mut c, 3 + FIRST_RTO);
    assert_eq!(
        again.iter().map(|out| out.seq).collect::<Vec<_>>(),
        [2001],
        "only what the window allows"
    );
    assert_eq!(c.counters().retransmissions, 1);

    // The acknowledgement of everything first sent comes late, with a
    // wider window.
    let invalid = c.counters().invalid;
    feed(
        &mut c,
        &peer((IRS + 1, 4001, ACK, 2500), b""),
        4 + FIRST_RTO,
    );
    assert_eq!(c.counters().invalid, invalid, "not refused");
    assert_eq!(c.next_deadline(), None, "all acknowledged");
    assert!(drain(&mut c, 4 + FIRST_RTO).is_empty());
    assert!(drain(&mut c, 4 + 10 * MAX_RTO).is_empty());
    assert_eq!(c.counters().retransmissions, 1);
    assert_eq!(c.counters().bytes_sent, 3000);

    // The window update was applied, and sending continues after the
    // acknowledged data.
    c.send(&pattern(3000));
    let more = drain(&mut c, 5 + FIRST_RTO);
    assert_eq!(
        more.iter()
            .map(|out| (out.seq, out.payload.len()))
            .collect::<Vec<_>>(),
        [(4001, 1000), (5001, 1000), (6001, 500)]
    );
}

#[test]
fn an_acknowledgement_that_arrives_late_covers_a_fin_sent_before_the_retransmission() {
    let mut c = established(1000, 4000);
    c.send(&pattern(2000));
    c.shutdown();
    let sent = drain(&mut c, 2);
    let flags: Vec<_> = sent.iter().map(|out| out.flags).collect();
    assert_eq!(flags, [ACK, ACK | PSH, FIN | ACK]);
    assert_eq!(sent[2].seq, 3001);
    assert_eq!(c.state(), State::FinWait1);

    // The peer takes the first segment and closes its window; the timer
    // then probes with one byte, and the FIN is not sent again yet.
    feed(&mut c, &peer((IRS + 1, 2001, ACK, 0), b""), 3);
    let probe = drain(&mut c, 3 + FIRST_RTO);
    assert_eq!(probe.len(), 1);
    assert_eq!((probe[0].seq, probe[0].payload.len()), (2001, 1));
    assert_eq!(c.state(), State::FinWait1);

    // The acknowledgement of the FIN sent before comes late.
    let invalid = c.counters().invalid;
    feed(
        &mut c,
        &peer((IRS + 1, 3002, ACK, 4000), b""),
        4 + FIRST_RTO,
    );
    assert_eq!(c.counters().invalid, invalid, "not refused");
    assert_eq!(c.state(), State::FinWait2);
    assert_eq!(c.next_deadline(), None);
    assert!(drain(&mut c, 4 + FIRST_RTO).is_empty());
    assert!(drain(&mut c, 4 + 10 * MAX_RTO).is_empty());
    assert_eq!(c.counters().retransmissions, 1);

    // It really was our FIN: the peer's own closes the connection.
    feed(&mut c, &peer((IRS + 1, 3002, FIN | ACK, 4000), b""), 5);
    assert_eq!(c.state(), State::TimeWait);
}

#[test]
fn abort_sends_a_reset() {
    let mut c = established(1000, 4000);
    let mut out = [0u8; MAX_SEGMENT];
    let length = c.abort(&mut out).unwrap();
    let rst = parse(US, PEER, &out[..length]).unwrap();
    assert_eq!((rst.flags, rst.seq), (RST | ACK, 1001));
    assert_eq!((c.state(), c.error()), (State::Closed, None));
    let mut opening = Connection::new();
    opening.open(
        Endpoints {
            local: (US, PORT),
            remote: (PEER, PEER_PORT),
        },
        1,
    );
    assert_eq!(
        opening.abort(&mut out),
        None,
        "nothing to reset before the peer answers"
    );
}

#[test]
fn sequence_numbers_wrap() {
    let mut c = established(u32::MAX - 1, 4000);
    c.send(&pattern(10));
    let sent = drain(&mut c, 2);
    assert_eq!(sent[0].seq, u32::MAX);
    feed(&mut c, &peer((IRS + 1, 9, ACK, 4000), b""), 3);
    assert_eq!(c.next_deadline(), None, "acknowledged across the wrap");
}

#[test]
fn damaged_segments_never_panic() {
    let mut random = Xorshift::new(0x1234_5678_9abc_def1u64);
    let mut c = established(1000, 4000);
    let original = peer_with_options(
        (IRS + 1, 1001, ACK | PSH, 4000),
        &MSS_1000,
        b"some data here",
    );
    for round in 0..20_000u64 {
        let mut bytes = original.clone();
        for _ in 0..(random.next() % 4 + 1) {
            let at = random.below(bytes.len());
            bytes[at] = random.byte();
        }
        if let Ok(segment) = parse(PEER, US, &bytes) {
            c.receive(&segment, round);
        }
        drain(&mut c, round);
        let readable = c.readable();
        c.consume(readable);
    }
}

#[test]
fn a_closed_window_is_probed_then_given_up() {
    let mut c = established(1000, 0);
    c.send(b"waiting");
    assert!(drain(&mut c, 2).is_empty(), "nothing fits a zero window");
    assert_eq!(c.next_deadline(), Some(2 + FIRST_RTO), "the persist timer");
    let probe = drain(&mut c, 2 + FIRST_RTO);
    assert_eq!(
        (probe.len(), probe[0].seq, &probe[0].payload[..]),
        (1, 1001, &b"w"[..])
    );
    // The peer refuses it (still zero): probed again, with backoff.
    feed(
        &mut c,
        &peer((IRS + 1, 1001, ACK, 0), b""),
        2 + FIRST_RTO + 1,
    );
    let mut probes = 1;
    while let Some(at) = c.next_deadline() {
        probes += drain(&mut c, at).len();
    }
    assert_eq!(
        (c.state(), c.error()),
        (State::Closed, Some(Error::TimedOut))
    );
    assert_eq!(probes, 1 + MAX_RETRIES as usize);
    // A window that opens lets the data go, the probe byte included once.
    let mut d = established(1000, 0);
    d.send(b"waiting");
    drain(&mut d, 2);
    drain(&mut d, 2 + FIRST_RTO);
    feed(&mut d, &peer((IRS + 1, 1002, ACK, 1000), b""), 200);
    let rest = drain(&mut d, 200);
    assert_eq!((rest[0].seq, &rest[0].payload[..]), (1002, &b"aiting"[..]));
    assert_eq!(d.counters().bytes_sent, 7);
}
