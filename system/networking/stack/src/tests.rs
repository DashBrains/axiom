//! Host tests of the stack, against frames built byte by byte.

use super::*;
use crate::prng::Xorshift;

const MAC: Mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
const PEER_MAC: Mac = [0x02, 0, 0, 0, 0, 0x01];
const ADDRESS: Ipv4Address = [10, 0, 2, 15];
const PEER: Ipv4Address = [10, 0, 2, 2];

/// DHCP's configuration: a /24 with the peer as its router.
fn interface(address: Ipv4Address) -> Interface {
    Interface {
        address,
        prefix: 24,
        router: Some(PEER),
    }
}

fn stack() -> Stack {
    Stack::new(Config {
        mac: MAC,
        address: ADDRESS,
        prefix: 24,
        router: None,
    })
}

/// Captures what the stack sends; can refuse.
#[derive(Default)]
struct Capture {
    frames: Vec<Vec<u8>>,
    refuse: bool,
}

impl Link for Capture {
    fn send(&mut self, frame: &[u8]) -> bool {
        if self.refuse {
            return false;
        }
        self.frames.push(frame.to_vec());
        true
    }
}

fn ethernet(macs: (Mac, Mac), ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let (destination, source) = macs;
    let mut out = destination.to_vec();
    out.extend_from_slice(&source);
    out.extend_from_slice(&ethertype.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn arp_packet(op: u16, sender: (Mac, Ipv4Address), target: (Mac, Ipv4Address)) -> Vec<u8> {
    let mut out = vec![0, 1, 8, 0, 6, 4];
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&sender.0);
    out.extend_from_slice(&sender.1);
    out.extend_from_slice(&target.0);
    out.extend_from_slice(&target.1);
    out
}

/// An IPv4 header (no options) for `payload`, its checksum computed by a
/// separate, plain implementation.
fn ip_packet(addresses: (Ipv4Address, Ipv4Address), protocol: u8, payload: &[u8]) -> Vec<u8> {
    let (source, destination) = addresses;
    let total = u16::try_from(20 + payload.len()).unwrap();
    let mut out = vec![0x45, 0];
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&[0x12, 0x34, 0x40, 0, 64, protocol, 0, 0]);
    out.extend_from_slice(&source);
    out.extend_from_slice(&destination);
    let sum = plain_checksum(&out);
    out[10..12].copy_from_slice(&sum.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn icmp_echo(kind: u8, ident_and_seq: (u16, u16), data: &[u8]) -> Vec<u8> {
    let (ident, seq) = ident_and_seq;
    let mut out = vec![kind, 0, 0, 0];
    out.extend_from_slice(&ident.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(data);
    let sum = plain_checksum(&out);
    out[2..4].copy_from_slice(&sum.to_be_bytes());
    out
}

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

fn echo_request_from_peer(seq: u16, data: &[u8]) -> Vec<u8> {
    let icmp = icmp_echo(8, (0x7e57, seq), data);
    ethernet(
        (MAC, PEER_MAC),
        0x0800,
        &ip_packet((PEER, ADDRESS), 1, &icmp),
    )
}

fn arp_reply_from_peer() -> Vec<u8> {
    ethernet(
        (MAC, PEER_MAC),
        0x0806,
        &arp_packet(2, (PEER_MAC, PEER), (MAC, ADDRESS)),
    )
}

/// Checks a sent echo frame byte by byte; returns its ICMP part.
fn sent_echo(frame: &[u8], to_mac: Mac, to: Ipv4Address) -> Vec<u8> {
    assert_eq!(&frame[..6], &to_mac);
    assert_eq!(&frame[6..12], &MAC);
    assert_eq!(&frame[12..14], &[8, 0]);
    let ip = &frame[14..34];
    assert_eq!(ip[0], 0x45);
    assert_eq!(
        usize::from(u16::from_be_bytes([ip[2], ip[3]])),
        frame.len() - 14
    );
    assert_eq!(&ip[6..8], &[0x40, 0], "don't fragment, offset 0");
    assert_eq!((ip[8], ip[9]), (TTL, 1));
    assert_eq!(&ip[12..16], &ADDRESS);
    assert_eq!(&ip[16..20], &to);
    assert_eq!(plain_checksum(ip), 0, "IPv4 header checksum");
    let icmp = frame[34..].to_vec();
    assert_eq!(plain_checksum(&icmp), 0, "ICMP checksum");
    icmp
}

#[test]
fn checksums_match_known_vectors() {
    // RFC 1071, section 3.
    assert_eq!(
        ipv4::checksum(&[0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7]),
        !0xddf2
    );
    // A real header whose checksum field holds b861: it sums to 0.
    let header = [
        0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0xb8, 0x61, 0xc0, 0xa8, 0x00,
        0x01, 0xc0, 0xa8, 0x00, 0xc7,
    ];
    assert_eq!(ipv4::checksum(&header), 0);
    // Odd lengths pad with a zero byte.
    assert_eq!(ipv4::checksum(&[0x12]), plain_checksum(&[0x12]));
    assert_eq!(ipv4::checksum(&[1, 2, 3]), plain_checksum(&[1, 2, 3]));
}

#[test]
fn arp_requests_for_us_are_answered_and_learned() {
    let (mut stack, mut link) = (stack(), Capture::default());
    let request = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0806,
        &arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS)),
    );
    assert_eq!(
        stack.session(0, &mut link).receive(&request),
        Event::Handled
    );
    assert_eq!(
        link.frames,
        [ethernet(
            (PEER_MAC, MAC),
            0x0806,
            &arp_packet(2, (MAC, ADDRESS), (PEER_MAC, PEER))
        )]
    );
    // Learned: a ping goes straight out, with no ARP request.
    assert_eq!(
        stack.session(1, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 1,
            seq: 1,
            data: b"x"
        }),
        Ok(Sent::Now)
    );
    assert_eq!(link.frames.len(), 2);
    let counters = stack.counters();
    assert_eq!(
        (counters.arp_replies, counters.arp_requests, counters.sent),
        (1, 0, 2)
    );
}

#[test]
fn a_ping_resolves_its_address_once_then_goes_out() {
    let (mut stack, mut link) = (stack(), Capture::default());
    assert_eq!(
        stack.session(0, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 7,
            seq: 1,
            data: b"abc"
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(
        link.frames,
        [ethernet(
            (ethernet::BROADCAST, MAC),
            0x0806,
            &arp_packet(1, (MAC, ADDRESS), ([0; 6], PEER))
        )]
    );
    // Coalesced: asking again sends nothing.
    assert_eq!(
        stack.session(10, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 7,
            seq: 1,
            data: b"abc"
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(link.frames.len(), 1);
    assert_eq!(
        stack.session(20, &mut link).receive(&arp_reply_from_peer()),
        Event::Handled
    );
    assert_eq!(
        stack.session(20, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 7,
            seq: 1,
            data: b"abc"
        }),
        Ok(Sent::Now)
    );
    let icmp = sent_echo(&link.frames[1], PEER_MAC, PEER);
    assert_eq!(icmp, icmp_echo(8, (7, 1), b"abc"));
    // The peer's reply comes back as an event.
    let reply = ethernet(
        (MAC, PEER_MAC),
        0x0800,
        &ip_packet((PEER, ADDRESS), 1, &icmp_echo(0, (7, 1), b"abc")),
    );
    assert_eq!(
        stack.session(25, &mut link).receive(&reply),
        Event::EchoReply {
            from: PEER,
            ident: 7,
            seq: 1,
            ttl: 64,
            data: b"abc"
        }
    );
    let entries: Vec<_> = stack.arp().entries(25).collect();
    assert_eq!(
        entries,
        [net_protocol::ArpEntry {
            address: PEER,
            mac: PEER_MAC,
            state: net_protocol::ArpState::Reachable
        }]
    );
    assert_eq!(stack.counters().echo_replies, 1);
}

#[test]
fn unanswered_addresses_are_retried_then_fail_then_retried_later() {
    let (mut stack, mut link) = (stack(), Capture::default());
    let silent = [10, 0, 2, 3];
    assert_eq!(
        stack.session(0, &mut link).ping(&PingRequest {
            to: silent,
            ident: 1,
            seq: 1,
            data: b""
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(stack.next_deadline(), Some(arp::RETRY_TICKS));
    stack.session(arp::RETRY_TICKS - 1, &mut link).poll();
    assert_eq!(link.frames.len(), 1, "nothing before the retry is due");
    stack.session(arp::RETRY_TICKS, &mut link).poll();
    stack.session(2 * arp::RETRY_TICKS, &mut link).poll();
    assert_eq!(link.frames.len(), usize::from(arp::ATTEMPTS));
    assert!(
        link.frames
            .iter()
            .all(|frame| frame[..6] == ethernet::BROADCAST)
    );
    assert_eq!(
        stack
            .session(2 * arp::RETRY_TICKS, &mut link)
            .ping(&PingRequest {
                to: silent,
                ident: 1,
                seq: 1,
                data: b""
            }),
        Ok(Sent::AwaitingArp)
    );
    let failed_at = 3 * arp::RETRY_TICKS;
    stack.session(failed_at, &mut link).poll();
    assert_eq!(
        link.frames.len(),
        usize::from(arp::ATTEMPTS),
        "no fourth request"
    );
    assert_eq!(stack.next_deadline(), None);
    assert_eq!(
        stack.session(failed_at, &mut link).ping(&PingRequest {
            to: silent,
            ident: 1,
            seq: 1,
            data: b""
        }),
        Err(SendError::Unreachable)
    );
    assert_eq!(
        stack
            .arp()
            .entries(failed_at)
            .next()
            .map(|entry| entry.state),
        Some(net_protocol::ArpState::Failed)
    );
    // Remembered for a while, then asked for afresh.
    let later = failed_at + arp::FAILED_TICKS;
    assert_eq!(
        stack.session(later, &mut link).ping(&PingRequest {
            to: silent,
            ident: 1,
            seq: 1,
            data: b""
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(link.frames.len(), usize::from(arp::ATTEMPTS) + 1);
    assert_eq!(stack.counters().arp_requests, u32::from(arp::ATTEMPTS) + 1);
}

#[test]
fn the_cache_is_bounded_and_evicts_the_least_recently_used() {
    let (mut stack, mut link) = (stack(), Capture::default());
    // Eight addresses being resolved: a ninth is refused.
    for host in 0..u8::try_from(arp::ENTRIES).unwrap() {
        assert_eq!(
            stack.session(0, &mut link).ping(&PingRequest {
                to: [10, 0, 2, 100 + host],
                ident: 1,
                seq: 1,
                data: b""
            }),
            Ok(Sent::AwaitingArp)
        );
    }
    assert_eq!(
        stack.session(0, &mut link).ping(&PingRequest {
            to: [10, 0, 2, 99],
            ident: 1,
            seq: 1,
            data: b""
        }),
        Err(SendError::Busy)
    );
    // Answers make them reachable; host 100 is then used again.
    for host in 0..u8::try_from(arp::ENTRIES).unwrap() {
        let mac = [2, 0, 0, 0, 1, host];
        let reply = ethernet(
            (MAC, mac),
            0x0806,
            &arp_packet(2, (mac, [10, 0, 2, 100 + host]), (MAC, ADDRESS)),
        );
        assert_eq!(
            stack
                .session(1 + u64::from(host), &mut link)
                .receive(&reply),
            Event::Handled
        );
    }
    assert_eq!(
        stack.session(20, &mut link).ping(&PingRequest {
            to: [10, 0, 2, 100],
            ident: 1,
            seq: 1,
            data: b""
        }),
        Ok(Sent::Now)
    );
    // A new address evicts host 101, the least recently used.
    assert_eq!(
        stack.session(21, &mut link).ping(&PingRequest {
            to: [10, 0, 2, 99],
            ident: 1,
            seq: 1,
            data: b""
        }),
        Ok(Sent::AwaitingArp)
    );
    let addresses: Vec<_> = stack
        .arp()
        .entries(21)
        .map(|entry| entry.address[3])
        .collect();
    assert_eq!(addresses.len(), arp::ENTRIES);
    assert!(addresses.contains(&100) && addresses.contains(&99) && !addresses.contains(&101));
    // Answers expire.
    let expired = 20 + arp::REACHABLE_TICKS;
    assert_eq!(
        stack.session(expired, &mut link).ping(&PingRequest {
            to: [10, 0, 2, 100],
            ident: 1,
            seq: 1,
            data: b""
        }),
        Ok(Sent::AwaitingArp)
    );
}

#[test]
fn unsolicited_arp_teaches_nothing_new_but_refreshes() {
    let (mut stack, mut link) = (stack(), Capture::default());
    assert_eq!(
        stack.session(0, &mut link).receive(&arp_reply_from_peer()),
        Event::Dropped(DropReason::NotForUs)
    );
    assert_eq!(stack.arp().entries(0).count(), 0);
    // A request between two other hosts teaches nothing either.
    let other = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0806,
        &arp_packet(1, (PEER_MAC, PEER), ([0; 6], [10, 0, 2, 9])),
    );
    assert_eq!(
        stack.session(0, &mut link).receive(&other),
        Event::Dropped(DropReason::NotForUs)
    );
    assert_eq!(stack.arp().entries(0).count(), 0);
    assert!(link.frames.is_empty());
    // Once known, a newer answer replaces the address.
    stack
        .session(0, &mut link)
        .ping(&PingRequest {
            to: PEER,
            ident: 1,
            seq: 1,
            data: b"",
        })
        .unwrap();
    stack.session(1, &mut link).receive(&arp_reply_from_peer());
    let moved = [0x02, 0, 0, 0, 0, 0x77];
    let refresh = ethernet(
        (ethernet::BROADCAST, moved),
        0x0806,
        &arp_packet(1, (moved, PEER), ([0; 6], [10, 0, 2, 9])),
    );
    stack.session(2, &mut link).receive(&refresh);
    assert_eq!(
        stack.arp().entries(2).next().map(|entry| entry.mac),
        Some(moved)
    );
}

#[test]
fn echo_requests_are_answered_exactly_and_padding_is_ignored() {
    let (mut stack, mut link) = (stack(), Capture::default());
    let mut request = echo_request_from_peer(5, b"hello");
    // Link-layer padding to the 60-byte minimum.
    request.resize(60, 0xee);
    assert_eq!(
        stack.session(0, &mut link).receive(&request),
        Event::Handled
    );
    let icmp = sent_echo(&link.frames[0], PEER_MAC, PEER);
    assert_eq!(icmp, icmp_echo(0, (0x7e57, 5), b"hello"));
    // A full-size request fits a full-size reply.
    let data = vec![0x5a; MAX_ECHO_DATA];
    assert_eq!(
        stack
            .session(1, &mut link)
            .receive(&echo_request_from_peer(6, &data)),
        Event::Handled
    );
    assert_eq!(link.frames[1].len(), MAX_FRAME);
    assert_eq!(
        sent_echo(&link.frames[1], PEER_MAC, PEER),
        icmp_echo(0, (0x7e57, 6), &data)
    );
    assert_eq!(stack.counters().echo_answered, 2);
}

/// Every defect the `netd` case sends, and more: the reason each is
/// dropped, and that nothing is sent in reply.
#[test]
fn malformed_frames_are_dropped_by_reason() {
    let good_icmp = icmp_echo(8, (0xbad0, 1), b"data");
    let good_ip = ip_packet((PEER, ADDRESS), 1, &good_icmp);
    let frame = |ip: &[u8]| ethernet((MAC, PEER_MAC), 0x0800, ip);
    let with = |at: usize, value: u8| {
        let mut ip = good_ip.clone();
        ip[at] = value;
        // Keep the header checksum right, so only the named defect shows.
        ip[10..12].copy_from_slice(&[0, 0]);
        let sum = plain_checksum(&ip[..20]);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());
        frame(&ip)
    };
    let mut bad_ip_checksum = good_ip.clone();
    bad_ip_checksum[11] ^= 1;
    let mut bad_icmp_checksum = good_icmp.clone();
    bad_icmp_checksum[3] ^= 1;
    let mut ihl_beyond = good_ip.clone();
    ihl_beyond.truncate(22);
    ihl_beyond[0] = 0x46;
    let cases: Vec<(&str, Vec<u8>, DropReason)> = vec![
        ("short frame", vec![0; 13], DropReason::Truncated),
        (
            "another MAC",
            ethernet(([2, 0, 0, 0, 0, 0x99], PEER_MAC), 0x0800, &good_ip),
            DropReason::NotForUs,
        ),
        (
            "a multicast MAC",
            ethernet(([1, 0, 0x5e, 0, 0, 1], PEER_MAC), 0x0800, &good_ip),
            DropReason::NotForUs,
        ),
        (
            "IPv6",
            ethernet((MAC, PEER_MAC), 0x86dd, &good_ip),
            DropReason::Unsupported,
        ),
        (
            "IPv4 under 20 bytes",
            frame(&good_ip[..10]),
            DropReason::Truncated,
        ),
        ("version 6", with(0, 0x65), DropReason::Malformed),
        ("header length 16", with(0, 0x44), DropReason::Malformed),
        (
            "header length beyond the frame",
            frame(&ihl_beyond),
            DropReason::Truncated,
        ),
        (
            "header checksum",
            frame(&bad_ip_checksum),
            DropReason::Checksum,
        ),
        (
            "total length under the header",
            with(3, 19),
            DropReason::Malformed,
        ),
        (
            "total length beyond the frame",
            with(3, 200),
            DropReason::Length,
        ),
        ("the reserved flag", with(6, 0x80), DropReason::Malformed),
        ("more fragments", with(6, 0x20), DropReason::Fragment),
        ("a fragment offset", with(7, 0x08), DropReason::Fragment),
        (
            "another destination",
            frame(&ip_packet((PEER, [10, 0, 2, 99]), 1, &good_icmp)),
            DropReason::NotForUs,
        ),
        (
            "a broadcast source",
            frame(&ip_packet(([255; 4], ADDRESS), 1, &good_icmp)),
            DropReason::Malformed,
        ),
        (
            "our own source",
            frame(&ip_packet((ADDRESS, ADDRESS), 1, &good_icmp)),
            DropReason::Malformed,
        ),
        (
            "an unassigned protocol",
            frame(&ip_packet((PEER, ADDRESS), 99, &good_icmp)),
            DropReason::Unsupported,
        ),
        (
            "ICMP checksum",
            frame(&ip_packet((PEER, ADDRESS), 1, &bad_icmp_checksum)),
            DropReason::Checksum,
        ),
        (
            "ICMP under 8 bytes",
            frame(&ip_packet((PEER, ADDRESS), 1, &good_icmp[..4])),
            DropReason::Truncated,
        ),
        (
            "ICMP timestamp",
            frame(&ip_packet((PEER, ADDRESS), 1, &icmp_echo(13, (1, 1), b""))),
            DropReason::Unsupported,
        ),
        (
            "echo with a code",
            frame(&ip_packet((PEER, ADDRESS), 1, &{
                let mut icmp = icmp_echo(8, (1, 1), b"");
                icmp[1] = 1;
                icmp[2..4].copy_from_slice(&[0, 0]);
                let sum = plain_checksum(&icmp);
                icmp[2..4].copy_from_slice(&sum.to_be_bytes());
                icmp
            })),
            DropReason::Malformed,
        ),
        (
            "ARP under 28 bytes",
            ethernet((MAC, PEER_MAC), 0x0806, &[0; 20]),
            DropReason::Truncated,
        ),
        (
            "ARP hardware length 8",
            ethernet((MAC, PEER_MAC), 0x0806, &{
                let mut arp = arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS));
                arp[4] = 8;
                arp
            }),
            DropReason::Malformed,
        ),
        (
            "ARP operation 3",
            ethernet((MAC, PEER_MAC), 0x0806, &{
                let mut arp = arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS));
                arp[7] = 3;
                arp
            }),
            DropReason::Malformed,
        ),
        (
            "ARP from a broadcast MAC",
            ethernet(
                (MAC, PEER_MAC),
                0x0806,
                &arp_packet(1, (ethernet::BROADCAST, PEER), ([0; 6], ADDRESS)),
            ),
            DropReason::Malformed,
        ),
        (
            "ARP from off the network",
            ethernet(
                (MAC, PEER_MAC),
                0x0806,
                &arp_packet(1, (PEER_MAC, [10, 0, 3, 2]), ([0; 6], ADDRESS)),
            ),
            DropReason::Malformed,
        ),
        (
            "ARP from our own address",
            ethernet(
                (MAC, PEER_MAC),
                0x0806,
                &arp_packet(1, (PEER_MAC, ADDRESS), ([0; 6], ADDRESS)),
            ),
            DropReason::Malformed,
        ),
    ];
    for (name, bytes, reason) in cases {
        let (mut stack, mut link) = (stack(), Capture::default());
        assert_eq!(
            stack.session(0, &mut link).receive(&bytes),
            Event::Dropped(reason),
            "{name}"
        );
        assert!(link.frames.is_empty(), "{name}: nothing sent");
        assert_eq!(stack.arp().entries(0).count(), 0, "{name}: nothing learned");
        let counters = stack.counters();
        assert_eq!(counters.dropped[reason.index()], 1, "{name}");
        assert_eq!(counters.dropped.iter().sum::<u32>(), 1, "{name}");
        assert_eq!(
            (counters.received, counters.echo_answered),
            (1, 0),
            "{name}"
        );
    }
    // The undamaged frame is answered, so each case above failed on its
    // one defect.
    let (mut stack, mut link) = (stack(), Capture::default());
    assert_eq!(
        stack.session(0, &mut link).receive(&frame(&good_ip)),
        Event::Handled
    );
    assert_eq!(link.frames.len(), 1);
}

/// Without a router, only other hosts on the local network can be reached.
#[test]
fn only_other_hosts_on_the_network_are_pinged() {
    let (mut stack, mut link) = (stack(), Capture::default());
    for to in [
        ADDRESS,
        [10, 0, 2, 0],
        [10, 0, 2, 255],
        [10, 0, 3, 1],
        [8, 8, 8, 8],
    ] {
        assert_eq!(
            stack.session(0, &mut link).ping(&PingRequest {
                to,
                ident: 1,
                seq: 1,
                data: b""
            }),
            Err(SendError::NoRoute),
            "{to:?}"
        );
    }
    assert!(link.frames.is_empty());
    let wide = Stack::new(Config {
        mac: MAC,
        address: [10, 1, 2, 3],
        prefix: 8,
        router: None,
    });
    assert!(wide.config().on_link([10, 200, 0, 1]));
    assert!(!wide.config().on_link([11, 0, 0, 1]));
}

/// A host behind the router (TEST-NET-1).
const FAR: Ipv4Address = [192, 0, 2, 80];

#[test]
fn the_next_hop_is_the_host_on_link_and_the_router_off_link() {
    let routed = |router| Config {
        mac: MAC,
        address: ADDRESS,
        prefix: 24,
        router,
    };
    let config = routed(Some(PEER));
    assert_eq!(config.next_hop([10, 0, 2, 3]), Some([10, 0, 2, 3]));
    assert_eq!(config.next_hop(PEER), Some(PEER));
    for to in [
        FAR,
        [8, 8, 8, 8],
        [10, 0, 3, 1],
        [1, 1, 1, 1],
        [223, 255, 255, 1],
    ] {
        assert_eq!(config.next_hop(to), Some(PEER), "{to:?}");
    }
    // Never a destination: ours, the network's and broadcast addresses,
    // this network (0/8), loopback, multicast, reserved, broadcast.
    for to in [
        ADDRESS,
        [10, 0, 2, 0],
        [10, 0, 2, 255],
        [0, 0, 0, 0],
        [0, 1, 2, 3],
        [127, 0, 0, 1],
        [224, 0, 0, 1],
        [240, 0, 0, 1],
        [255, 255, 255, 255],
    ] {
        assert_eq!(config.next_hop(to), None, "{to:?}");
    }
    // No router, a router off the local network, or our own address as
    // the router: no route off the network; on-link hosts still reachable.
    for router in [
        None,
        Some([10, 0, 3, 1]),
        Some(ADDRESS),
        Some([10, 0, 2, 255]),
    ] {
        let config = routed(router);
        assert_eq!(config.next_hop(FAR), None, "{router:?}");
        assert_eq!(config.next_hop(PEER), Some(PEER), "{router:?}");
    }
    // Unconfigured, nothing has a route.
    let mut stack = Stack::unconfigured(MAC);
    assert_eq!(stack.next_hop(PEER), None);
    stack.configure(Some(interface(ADDRESS)));
    assert_eq!(stack.next_hop(FAR), Some(PEER));
    stack.configure(None);
    assert_eq!((stack.next_hop(FAR), stack.config().router), (None, None));
}

#[test]
fn off_link_packets_go_to_the_routers_mac() {
    let (mut stack, mut link) = (Stack::unconfigured(MAC), Capture::default());
    stack.configure(Some(interface(ADDRESS)));
    // ARP asks for the router, never for the far host.
    assert_eq!(
        stack.session(0, &mut link).ping(&PingRequest {
            to: FAR,
            ident: 7,
            seq: 1,
            data: b"far"
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(
        link.frames,
        [ethernet(
            (ethernet::BROADCAST, MAC),
            0x0806,
            &arp_packet(1, (MAC, ADDRESS), ([0; 6], PEER))
        )]
    );
    stack.session(1, &mut link).receive(&arp_reply_from_peer());
    assert_eq!(
        stack.session(2, &mut link).ping(&PingRequest {
            to: FAR,
            ident: 7,
            seq: 1,
            data: b"far"
        }),
        Ok(Sent::Now)
    );
    let icmp = sent_echo(link.frames.last().unwrap(), PEER_MAC, FAR);
    assert_eq!(icmp, icmp_echo(8, (7, 1), b"far"));
    // UDP and TCP too: the router's MAC, the far host's address.
    let datagram = udp::Datagram {
        source_port: 50000,
        destination_port: 53,
        data: b"query",
    };
    assert_eq!(
        stack.session(3, &mut link).send_udp(FAR, &datagram),
        Ok(Sent::Now)
    );
    let sent = link.frames.last().unwrap();
    assert_eq!(&sent[..6], &PEER_MAC);
    assert_eq!(udp::parse(ADDRESS, FAR, &sent[34..]), Ok(datagram));
    assert_eq!(
        stack.session(4, &mut link).send_tcp(FAR, b"segment"),
        Ok(Sent::Now)
    );
    let sent = link.frames.last().unwrap();
    assert_eq!((&sent[..6], &sent[30..34]), (&PEER_MAC[..], &FAR[..]));
    // The far host's reply arrives from the router's MAC.
    let reply = ethernet(
        (MAC, PEER_MAC),
        0x0800,
        &ip_packet((FAR, ADDRESS), 1, &icmp_echo(0, (7, 1), b"far")),
    );
    assert!(matches!(
        stack.session(5, &mut link).receive(&reply),
        Event::EchoReply {
            from: FAR,
            seq: 1,
            ..
        }
    ));
    // An on-link host is asked for itself, not sent to the router.
    let frames = link.frames.len();
    assert_eq!(
        stack.session(6, &mut link).ping(&PingRequest {
            to: [10, 0, 2, 3],
            ident: 7,
            seq: 2,
            data: b""
        }),
        Ok(Sent::AwaitingArp)
    );
    assert_eq!(
        link.frames[frames..],
        [ethernet(
            (ethernet::BROADCAST, MAC),
            0x0806,
            &arp_packet(1, (MAC, ADDRESS), ([0; 6], [10, 0, 2, 3]))
        )]
    );
    // ARP knows the router and the on-link host only.
    let known: Vec<_> = stack.arp().entries(6).map(|entry| entry.address).collect();
    assert_eq!(known, [PEER, [10, 0, 2, 3]]);
    // No route sends nothing.
    let frames = link.frames.len();
    for to in [ADDRESS, [10, 0, 2, 255], [127, 0, 0, 1], [224, 0, 0, 1]] {
        assert_eq!(
            stack.session(7, &mut link).ping(&PingRequest {
                to,
                ident: 7,
                seq: 3,
                data: b""
            }),
            Err(SendError::NoRoute),
            "{to:?}"
        );
    }
    assert_eq!(link.frames.len(), frames);
}

#[test]
fn refused_sends_are_counted() {
    let (mut stack, mut link) = (stack(), Capture::default());
    // The peer's request teaches its address (and is answered).
    let request = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0806,
        &arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS)),
    );
    stack.session(0, &mut link).receive(&request);
    link.refuse = true;
    assert_eq!(
        stack
            .session(1, &mut link)
            .receive(&echo_request_from_peer(2, b"x")),
        Event::Handled
    );
    assert_eq!(
        stack.session(2, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 1,
            seq: 1,
            data: b"x"
        }),
        Err(SendError::SendFailed)
    );
    let counters = stack.counters();
    assert_eq!(
        (
            counters.sent,
            counters.send_failed,
            counters.arp_replies,
            counters.echo_answered
        ),
        (1, 2, 1, 0)
    );
}

/// Random damage to valid frames never panics, and whatever is not
/// dropped was a frame the stack may act on.
#[test]
fn damaged_frames_never_panic() {
    let originals = [
        echo_request_from_peer(1, b"payload bytes"),
        arp_reply_from_peer(),
        ethernet(
            (ethernet::BROADCAST, PEER_MAC),
            0x0806,
            &arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS)),
        ),
    ];
    let mut random = Xorshift::new(0x2545_f491_4f6c_dd1du64);
    let (mut stack, mut link) = (stack(), Capture::default());
    for round in 0..20_000u64 {
        let mut frame = originals[(round % 3) as usize].clone();
        for _ in 0..(random.next() % 4 + 1) {
            let at = random.below(frame.len());
            frame[at] = random.byte();
        }
        if random.next().is_multiple_of(5) {
            let length = random.below(frame.len());
            frame.truncate(length);
        }
        let _ = stack.session(round, &mut link).receive(&frame);
    }
    for sent in &link.frames {
        assert!(sent.len() >= 42 && sent.len() <= MAX_FRAME);
        assert_eq!(&sent[6..12], &MAC);
    }
    assert_eq!(stack.counters().received, 20_000);
}

/// A UDP datagram with a correct checksum (computed by `plain_checksum`
/// over the pseudo-header).
fn udp_packet(addresses: (Ipv4Address, Ipv4Address), ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    let (source, destination) = addresses;
    let length = u16::try_from(8 + data.len()).unwrap();
    let mut udp = ports.0.to_be_bytes().to_vec();
    udp.extend_from_slice(&ports.1.to_be_bytes());
    udp.extend_from_slice(&length.to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(data);
    let mut pseudo = source.to_vec();
    pseudo.extend_from_slice(&destination);
    pseudo.extend_from_slice(&[0, 17]);
    pseudo.extend_from_slice(&length.to_be_bytes());
    pseudo.extend_from_slice(&udp);
    let sum = plain_checksum(&pseudo);
    udp[6..8].copy_from_slice(&sum.to_be_bytes());
    ip_packet(addresses, 17, &udp)
}

#[test]
fn an_unconfigured_interface_takes_only_udp_broadcasts() {
    let (mut stack, mut link) = (Stack::unconfigured(MAC), Capture::default());
    assert!(!stack.is_configured());
    assert!(stack.bind(68));
    let offer = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0800,
        &udp_packet((PEER, [255; 4]), (67, 68), b"offer"),
    );
    assert_eq!(
        stack.session(0, &mut link).receive(&offer),
        Event::Datagram {
            from: PEER,
            source_port: 67,
            destination_port: 68,
            broadcast: true,
            data: b"offer"
        }
    );
    let unicast = ethernet(
        (MAC, PEER_MAC),
        0x0800,
        &udp_packet((PEER, ADDRESS), (67, 68), b"x"),
    );
    let other_port = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0800,
        &udp_packet((PEER, [255; 4]), (67, 69), b"x"),
    );
    let arp_request = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0806,
        &arp_packet(1, (PEER_MAC, PEER), ([0; 6], ADDRESS)),
    );
    for frame in [
        unicast,
        other_port,
        arp_request,
        echo_request_from_peer(1, b"x"),
    ] {
        assert_eq!(
            stack.session(0, &mut link).receive(&frame),
            Event::Dropped(DropReason::NotForUs)
        );
    }
    assert!(link.frames.is_empty(), "answers nothing");
    assert_eq!(
        stack.session(0, &mut link).ping(&PingRequest {
            to: PEER,
            ident: 1,
            seq: 1,
            data: b""
        }),
        Err(SendError::NotConfigured)
    );
    // A broadcast goes out from 0.0.0.0, with a correct UDP checksum.
    let datagram = udp::Datagram {
        source_port: 68,
        destination_port: 67,
        data: b"discover",
    };
    assert_eq!(
        stack.session(0, &mut link).send_udp([255; 4], &datagram),
        Ok(Sent::Now)
    );
    let frame = &link.frames[0];
    assert_eq!(&frame[..6], &ethernet::BROADCAST);
    assert_eq!(&frame[26..30], &[0, 0, 0, 0]);
    assert_eq!(&frame[30..34], &[255; 4]);
    assert_eq!(plain_checksum(&frame[14..34]), 0, "IPv4 header checksum");
    let mut pseudo = vec![0, 0, 0, 0, 255, 255, 255, 255, 0, 17];
    pseudo.extend_from_slice(&u16::try_from(frame.len() - 34).unwrap().to_be_bytes());
    pseudo.extend_from_slice(&frame[34..]);
    assert_eq!(
        plain_checksum(&pseudo),
        0,
        "UDP checksum, computed independently"
    );
    let parsed = udp::parse([0; 4], [255; 4], &frame[34..]).unwrap();
    assert_eq!(parsed, datagram);
    assert_eq!(
        stack.session(0, &mut link).send_udp(PEER, &datagram),
        Err(SendError::NotConfigured)
    );
}

#[test]
fn configured_udp_is_checked_and_delivered() {
    let (mut stack, mut link) = (Stack::unconfigured(MAC), Capture::default());
    stack.configure(Some(interface(ADDRESS)));
    assert!(stack.bind(50000));
    assert!(!stack.bind(50000), "bound already");
    assert!(!stack.bind(0));
    let good = udp_packet((PEER, ADDRESS), (53, 50000), b"answer");
    let frame = |ip: &[u8]| ethernet((MAC, PEER_MAC), 0x0800, ip);
    assert!(matches!(
        stack.session(0, &mut link).receive(&frame(&good)),
        Event::Datagram {
            data: b"answer",
            broadcast: false,
            ..
        }
    ));
    let mut zero_sum = good.clone();
    zero_sum[26..28].copy_from_slice(&[0, 0]);
    assert!(
        matches!(
            stack.session(0, &mut link).receive(&frame(&zero_sum)),
            Event::Datagram { .. }
        ),
        "no checksum sent"
    );
    let mut bad_sum = good.clone();
    bad_sum[27] ^= 1;
    let mut long = good.clone();
    long[24..26].copy_from_slice(&200u16.to_be_bytes());
    let mut short = good.clone();
    short[24..26].copy_from_slice(&7u16.to_be_bytes());
    for (what, ip, reason) in [
        ("a bad checksum", bad_sum, DropReason::Checksum),
        ("a length beyond the packet", long, DropReason::Length),
        ("a length under the header", short, DropReason::Malformed),
        (
            "4 bytes of UDP",
            ip_packet((PEER, ADDRESS), 17, &[0, 53, 0xc3]),
            DropReason::Truncated,
        ),
        (
            "an unbound port",
            udp_packet((PEER, ADDRESS), (53, 50001), b"x"),
            DropReason::NotForUs,
        ),
    ] {
        assert_eq!(
            stack.session(0, &mut link).receive(&frame(&ip)),
            Event::Dropped(reason),
            "{what}"
        );
    }
    // A broadcast echo request is not answered.
    let broadcast_echo = ethernet(
        (ethernet::BROADCAST, PEER_MAC),
        0x0800,
        &ip_packet((PEER, [255; 4]), 1, &icmp_echo(8, (1, 1), b"")),
    );
    assert_eq!(
        stack.session(0, &mut link).receive(&broadcast_echo),
        Event::Dropped(DropReason::NotForUs)
    );
    assert!(link.frames.is_empty());
    // Unicast waits for ARP, then goes to the resolved MAC.
    let datagram = udp::Datagram {
        source_port: 50000,
        destination_port: 53,
        data: b"query",
    };
    assert_eq!(
        stack.session(0, &mut link).send_udp(PEER, &datagram),
        Ok(Sent::AwaitingArp)
    );
    stack.session(1, &mut link).receive(&arp_reply_from_peer());
    assert_eq!(
        stack.session(2, &mut link).send_udp(PEER, &datagram),
        Ok(Sent::Now)
    );
    let sent = link.frames.last().unwrap();
    assert_eq!(&sent[..6], &PEER_MAC);
    assert_eq!(udp::parse(ADDRESS, PEER, &sent[34..]), Ok(datagram));
    assert_eq!(
        stack
            .session(2, &mut link)
            .send_udp([10, 0, 2, 255], &datagram),
        Err(SendError::NoRoute)
    );
    // A new address forgets what ARP learned; the same one keeps it.
    stack.configure(Some(interface(ADDRESS)));
    assert_eq!(stack.arp().entries(3).count(), 1);
    stack.configure(Some(interface([10, 0, 2, 16])));
    assert_eq!(stack.arp().entries(3).count(), 0);
    stack.configure(None);
    assert!(!stack.is_configured() && stack.config().address == [0; 4]);
    // Every port slot can be bound, then no more.
    stack.unbind(50000);
    for port in 1..=u16::try_from(UDP_PORTS).unwrap() {
        assert!(stack.bind(port));
    }
    assert!(!stack.bind(999));
}

#[test]
fn tcp_segments_reach_bound_ports_and_go_out_resolved() {
    let (mut stack, mut link) = (stack(), Capture::default());
    let header = tcp::Header {
        addresses: ipv4::Addresses {
            source: PEER,
            destination: ADDRESS,
        },
        source_port: 7,
        destination_port: 50000,
        seq: 1,
        ack: 2,
        flags: tcp::ACK,
        window: 100,
        mss: None,
    };
    let mut segment = [0u8; 64];
    let length = tcp::write(&mut segment, &header, b"hi").unwrap();
    let frame = |bytes: &[u8]| {
        ethernet(
            (MAC, PEER_MAC),
            0x0800,
            &ip_packet((PEER, ADDRESS), 6, bytes),
        )
    };
    assert_eq!(
        stack
            .session(0, &mut link)
            .receive(&frame(&segment[..length])),
        Event::Dropped(DropReason::NotForUs),
        "no connection on the port"
    );
    assert!(stack.bind_tcp(50000));
    assert!(!stack.bind_tcp(50000));
    let delivered = frame(&segment[..length]);
    let event = stack.session(0, &mut link).receive(&delivered);
    let Event::Segment {
        from,
        segment: received,
    } = event
    else {
        panic!("{event:?}");
    };
    assert_eq!(
        (from, received.seq, received.payload),
        (PEER, 1, &b"hi"[..])
    );
    let mut bad = segment[..length].to_vec();
    bad[21] ^= 1;
    assert_eq!(
        stack.session(0, &mut link).receive(&frame(&bad)),
        Event::Dropped(DropReason::Checksum)
    );
    assert!(link.frames.is_empty(), "no RST, nothing sent");
    // Sending waits for ARP, then goes to the resolved MAC.
    assert_eq!(
        stack.session(0, &mut link).send_tcp(PEER, b"segment"),
        Ok(Sent::AwaitingArp)
    );
    stack.session(1, &mut link).receive(&arp_reply_from_peer());
    assert_eq!(
        stack.session(1, &mut link).resolve(PEER),
        Ok(Some(PEER_MAC))
    );
    assert_eq!(
        stack.session(2, &mut link).send_tcp(PEER, b"segment"),
        Ok(Sent::Now)
    );
    let sent = link.frames.last().unwrap();
    assert_eq!(
        (&sent[..6], sent[23], &sent[34..]),
        (&PEER_MAC[..], 6, &b"segment"[..])
    );
    stack.unbind_tcp(50000);
    assert!(stack.bind_tcp(50000));
}

/// A draw that yields `colliding` for the first [`PORT_ATTEMPTS`] calls and
/// a free port after, counting its calls.
fn draws_colliding_with(colliding: u16, calls: &mut usize) -> impl FnMut() -> u64 {
    move || {
        *calls += 1;
        let port = if *calls <= PORT_ATTEMPTS {
            colliding
        } else {
            60000
        };
        u64::from(port - EPHEMERAL_BASE)
    }
}

#[test]
fn an_ephemeral_bind_gives_up_after_its_draws() {
    let mut stack = stack();
    assert!(stack.bind_tcp(50000));
    let mut calls = 0;

    assert_eq!(
        stack.bind_ephemeral_tcp(draws_colliding_with(50000, &mut calls)),
        None
    );
    assert_eq!(calls, PORT_ATTEMPTS);
    assert!(stack.bind_tcp(60000), "nothing else was bound");
}

#[test]
fn an_ephemeral_bind_takes_the_first_free_draw() {
    let mut stack = stack();
    assert!(stack.bind_tcp(50000));
    let mut draws = [50000, 50000, 65535]
        .map(|port| u64::from(port - EPHEMERAL_BASE))
        .into_iter();

    assert_eq!(
        stack.bind_ephemeral_tcp(|| draws.next().unwrap()),
        Some(65535)
    );
    assert!(!stack.bind_tcp(65535), "the drawn port is bound");
}

#[test]
fn ephemeral_ports_are_dynamic_ports() {
    for draw in [0, 1, 16383, 16384, u64::from(u16::MAX), u64::MAX] {
        assert!(ephemeral_port(draw) >= 49152, "{draw}");
    }
    assert_eq!(ephemeral_port(0), 49152);
    assert_eq!(ephemeral_port(16383), 65535);
    assert_eq!(ephemeral_port(16384), 49152);
}

#[test]
fn send_errors_describe_themselves() {
    let messages = [
        SendError::NotConfigured,
        SendError::NoRoute,
        SendError::Unreachable,
        SendError::Busy,
        SendError::SendFailed,
    ]
    .map(|error| error.to_string());

    for (index, message) in messages.iter().enumerate() {
        assert!(!message.is_empty());
        assert!(!messages[..index].contains(message), "{message} repeats");
    }
    assert_eq!(SendError::Unreachable.to_string(), "no answer to ARP");
}
