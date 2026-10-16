//! The peer's UDP services (M21; ADR 0023): a DHCP server with one lease
//! for the guest, and a DNS server for the test zone `axiom.test`, both at
//! `10.0.2.2`; the far host behind the router (M26) runs the same DNS
//! server. Every guest datagram is checked (UDP checksum and length,
//! the DHCP or DNS message); one that fails logs `bad …`, which fails the
//! case.
//!
//! - **DHCP:** offers `10.0.2.15/24` with router `10.0.2.2`, the DNS
//!   server set by `--dns` (default `10.0.2.2`), and the lease set by
//!   `--lease` (default 3600 s). A REQUEST for that
//!   address is ACKed whether selecting, renewing, or rebinding; one for
//!   another address is NAKed. Replies are broadcast when the request asks
//!   for it, and unicast otherwise. Log: `dhcp discover -> offer
//!   10.0.2.15`, `dhcp request 10.0.2.15 (selecting|renewing|rebinding) ->
//!   ack`.
//! - **DNS** answers by name (each logged `dns query NAME -> WHAT`, with
//!   ` (at 192.0.2.80)` when the far host answers):
//!   - `peer.axiom.test`: A `10.0.2.2`, TTL 60;
//!   - `far.axiom.test`: A `192.0.2.80`, TTL 60;
//!   - `alias.axiom.test`: a CNAME to `peer.axiom.test`, then its A record;
//!   - `short.axiom.test`: A `10.0.2.30`, TTL 1;
//!   - `empty.axiom.test`: no records (no address);
//!   - `servfail.axiom.test`: error code 2;
//!   - `truncated.axiom.test`: the truncation flag;
//!   - `cyclic.axiom.test`: an answer whose name is a pointer to itself;
//!   - `oversized.axiom.test`: 40 A records, over 512 bytes;
//!   - `mismatch.axiom.test`: first a response with another ID, then the
//!     right one (A `10.0.2.40`);
//!   - `silent.axiom.test`: no response at all;
//!   - anything else: `NXDOMAIN`.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::ip::{
    FAR_IP, GUEST_IP, PEER_IP, Response, TYPE_IPV4, checksum, ethernet, ip, ipv4, serves,
};

/// The lease the DHCP server grants, in seconds (`--lease`).
pub static LEASE_SECONDS: AtomicU32 = AtomicU32::new(3600);
/// The DNS server the lease names (`--dns`): the peer, `10.0.2.2`.
pub static DNS_SERVER: AtomicU32 = AtomicU32::new(u32::from_be_bytes(PEER_IP));
const BROADCAST_IP: [u8; 4] = [255; 4];
const MAGIC: [u8; 4] = [99, 130, 83, 99];

/// A UDP datagram with its checksum, inside an IPv4 packet.
pub fn udp(source: [u8; 4], destination: [u8; 4], ports: (u16, u16), data: &[u8]) -> Vec<u8> {
    let length = (8 + data.len()) as u16;
    let mut datagram = ports.0.to_be_bytes().to_vec();
    datagram.extend_from_slice(&ports.1.to_be_bytes());
    datagram.extend_from_slice(&length.to_be_bytes());
    datagram.extend_from_slice(&[0, 0]);
    datagram.extend_from_slice(data);
    let mut pseudo = source.to_vec();
    pseudo.extend_from_slice(&destination);
    pseudo.extend_from_slice(&[0, 17]);
    pseudo.extend_from_slice(&length.to_be_bytes());
    pseudo.extend_from_slice(&datagram);
    let sum = match checksum(&pseudo) {
        0 => 0xffff,
        sum => sum,
    };
    datagram[6..8].copy_from_slice(&sum.to_be_bytes());
    ipv4(source, destination, 17, &datagram)
}

/// Handles a UDP packet from the guest (IPv4 header already checked).
pub fn respond_udp(guest_mac: [u8; 6], packet: &[u8]) -> Response {
    let bad = |what: &str| Response::line(format!("bad udp from the guest: {what}"));
    let (source, destination) = (&packet[12..16], &packet[16..20]);
    let datagram = &packet[20..];
    if datagram.len() < 8 {
        return bad("short");
    }
    let length = usize::from(u16::from_be_bytes([datagram[4], datagram[5]]));
    if length != datagram.len() {
        return bad("length");
    }
    let mut pseudo = source.to_vec();
    pseudo.extend_from_slice(destination);
    pseudo.extend_from_slice(&[0, 17]);
    pseudo.extend_from_slice(&datagram[4..6]);
    pseudo.extend_from_slice(datagram);
    if datagram[6..8] == [0, 0] || checksum(&pseudo) != 0 {
        return bad("checksum");
    }
    let ports = (
        u16::from_be_bytes([datagram[0], datagram[1]]),
        u16::from_be_bytes([datagram[2], datagram[3]]),
    );
    let data = &datagram[8..];
    match ports {
        (68, 67) => respond_dhcp(guest_mac, source, destination, data),
        (port, 53) if source == GUEST_IP && serves(destination) && port >= 49152 => {
            let server = destination.try_into().unwrap_or(PEER_IP);
            respond_dns(guest_mac, server, port, data)
        }
        _ => bad(&format!(
            "ports {}->{} from {}",
            ports.0,
            ports.1,
            ip(source)
        )),
    }
}

/// The fields of a guest's DHCP message the server looks at.
struct ClientMessage {
    kind: u8,
    xid: [u8; 4],
    broadcast: bool,
    ciaddr: [u8; 4],
    chaddr: [u8; 6],
    requested: Option<[u8; 4]>,
    server: Option<[u8; 4]>,
}

fn parse_dhcp(data: &[u8]) -> Result<ClientMessage, String> {
    if data.len() < 240 || data[..3] != [1, 1, 6] || data[236..240] != MAGIC {
        return Err("header".into());
    }
    let mut message = ClientMessage {
        kind: 0,
        xid: data[4..8].try_into().unwrap_or_default(),
        broadcast: data[10] & 0x80 != 0,
        ciaddr: data[12..16].try_into().unwrap_or_default(),
        chaddr: data[28..34].try_into().unwrap_or_default(),
        requested: None,
        server: None,
    };
    let mut at = 240;
    loop {
        match data.get(at) {
            Some(255) => break,
            Some(0) => at += 1,
            Some(&code) => {
                let length = usize::from(*data.get(at + 1).ok_or("option length")?);
                let value = data.get(at + 2..at + 2 + length).ok_or("option value")?;
                match (code, value) {
                    (53, &[kind]) => message.kind = kind,
                    (50, &[a, b, c, d]) => message.requested = Some([a, b, c, d]),
                    (54, &[a, b, c, d]) => message.server = Some([a, b, c, d]),
                    (53 | 50 | 54, _) => return Err(format!("option {code}")),
                    _ => {}
                }
                at += 2 + length;
            }
            None => return Err("no end option".into()),
        }
    }
    Ok(message)
}

fn respond_dhcp(guest_mac: [u8; 6], source: &[u8], destination: &[u8], data: &[u8]) -> Response {
    let bad = |what: String| Response::line(format!("bad dhcp from the guest: {what}"));
    let message = match parse_dhcp(data) {
        Ok(message) => message,
        Err(what) => return bad(what),
    };
    if message.chaddr != guest_mac {
        return bad("hardware address".into());
    }
    let unconfigured = source == [0, 0, 0, 0];
    let (kind, line) = match (
        message.kind,
        message.requested,
        message.server,
        message.ciaddr,
    ) {
        (1, None, None, [0, 0, 0, 0]) if unconfigured => {
            (2, format!("dhcp discover -> offer {}", ip(&GUEST_IP)))
        }
        // Selecting: for our offer.
        (3, Some(requested), Some(server), [0, 0, 0, 0]) if unconfigured && server == PEER_IP => {
            match requested == GUEST_IP {
                true => (
                    5,
                    format!("dhcp request {} (selecting) -> ack", ip(&requested)),
                ),
                false => (
                    6,
                    format!("dhcp request {} (selecting) -> nak", ip(&requested)),
                ),
            }
        }
        // Renewing (unicast to us) or rebinding (broadcast).
        (3, None, None, ciaddr) if source == ciaddr && ciaddr == GUEST_IP => {
            let how = match destination == BROADCAST_IP {
                true => "rebinding",
                false => "renewing",
            };
            (5, format!("dhcp request {} ({how}) -> ack", ip(&ciaddr)))
        }
        _ => return bad(format!("message type {}", message.kind)),
    };
    let lease = LEASE_SECONDS.load(Ordering::Relaxed);
    let mut reply = vec![0u8; 240];
    reply[..3].copy_from_slice(&[2, 1, 6]);
    reply[4..8].copy_from_slice(&message.xid);
    reply[10] = u8::from(message.broadcast) << 7;
    reply[12..16].copy_from_slice(&message.ciaddr);
    if kind != 6 {
        reply[16..20].copy_from_slice(&GUEST_IP);
    }
    reply[20..24].copy_from_slice(&PEER_IP);
    reply[28..34].copy_from_slice(&guest_mac);
    reply[236..240].copy_from_slice(&MAGIC);
    let mut option = |code: u8, value: &[u8]| {
        reply.push(code);
        reply.push(value.len() as u8);
        reply.extend_from_slice(value);
    };
    option(53, &[kind]);
    option(54, &PEER_IP);
    if kind != 6 {
        option(51, &lease.to_be_bytes());
        option(1, &[255, 255, 255, 0]);
        option(3, &PEER_IP);
        option(6, &DNS_SERVER.load(Ordering::Relaxed).to_be_bytes());
    }
    reply.push(255);
    let (mac, to) = match message.broadcast || kind == 6 {
        true => ([0xff; 6], BROADCAST_IP),
        false => (guest_mac, GUEST_IP),
    };
    Response {
        replies: vec![ethernet(
            mac,
            TYPE_IPV4,
            &udp(PEER_IP, to, (67, 68), &reply),
        )],
        lines: vec![line],
        ..Response::default()
    }
}

/// A query's ID and lowercase name, if it is one the server takes: one
/// question, type A, class IN, no compression, nothing else.
fn parse_query(data: &[u8]) -> Result<(u16, String), String> {
    if data.len() < 12 || data[2] & 0x80 != 0 || data[4..12] != [0, 1, 0, 0, 0, 0, 0, 0] {
        return Err("header".into());
    }
    let mut at = 12;
    let mut labels = vec![];
    loop {
        let length = usize::from(*data.get(at).ok_or("name")?);
        if length == 0 {
            at += 1;
            break;
        }
        let label = data.get(at + 1..at + 1 + length).ok_or("label")?;
        labels.push(String::from_utf8_lossy(label).to_lowercase());
        at += 1 + length;
    }
    if data.get(at..) != Some(&[0, 1, 0, 1][..]) {
        return Err("question type".into());
    }
    Ok((u16::from_be_bytes([data[0], data[1]]), labels.join(".")))
}

fn wire(name: &str) -> Vec<u8> {
    let mut out = vec![];
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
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

/// A response with the truncation flag `truncated`, error code `rcode`,
/// and the answer records.
fn dns_response(id: u16, name: &str, truncated: bool, rcode: u8, answers: &[Vec<u8>]) -> Vec<u8> {
    let mut out = id.to_be_bytes().to_vec();
    out.extend_from_slice(&[0x81 | u8::from(truncated) << 1, 0x80 | rcode]);
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend(wire(name));
    out.extend_from_slice(&[0, 1, 0, 1]);
    for answer in answers {
        out.extend_from_slice(answer);
    }
    out
}

/// The question's name, compressed.
const TO_QUESTION: [u8; 2] = [0xc0, 12];

/// Answers a query to `server` (the peer or the far host).
fn respond_dns(guest_mac: [u8; 6], server: [u8; 4], port: u16, data: &[u8]) -> Response {
    let (id, name) = match parse_query(data) {
        Ok(query) => query,
        Err(what) => return Response::line(format!("bad dns from the guest: {what}")),
    };
    let a = |address: [u8; 4], ttl: u32| record(&TO_QUESTION, 1, ttl, &address);
    let (responses, what): (Vec<Vec<u8>>, String) = match name.as_str() {
        "peer.axiom.test" => (
            vec![dns_response(id, &name, false, 0, &[a(PEER_IP, 60)])],
            "10.0.2.2".into(),
        ),
        "far.axiom.test" => (
            vec![dns_response(id, &name, false, 0, &[a(FAR_IP, 60)])],
            "192.0.2.80".into(),
        ),
        "alias.axiom.test" => {
            let target = wire("peer.axiom.test");
            let cname = record(&TO_QUESTION, 5, 300, &target);
            // The A record's owner points at the CNAME's data.
            let data_at = 12 + wire(&name).len() + 4 + 12;
            let owner = [0xc0, data_at as u8];
            let address = record(&owner, 1, 60, &PEER_IP);
            (
                vec![dns_response(id, &name, false, 0, &[cname, address])],
                "alias of peer.axiom.test, 10.0.2.2".into(),
            )
        }
        "short.axiom.test" => (
            vec![dns_response(id, &name, false, 0, &[a([10, 0, 2, 30], 1)])],
            "10.0.2.30, ttl 1".into(),
        ),
        "empty.axiom.test" => (
            vec![dns_response(id, &name, false, 0, &[])],
            "no records".into(),
        ),
        "servfail.axiom.test" => (
            vec![dns_response(id, &name, false, 2, &[])],
            "servfail".into(),
        ),
        "truncated.axiom.test" => (
            vec![dns_response(id, &name, true, 0, &[])],
            "truncated".into(),
        ),
        "cyclic.axiom.test" => {
            let at = (12 + wire(&name).len() + 4) as u8;
            let looping = record(&[0xc0, at], 1, 60, &PEER_IP);
            (
                vec![dns_response(id, &name, false, 0, &[looping])],
                "cyclic".into(),
            )
        }
        "oversized.axiom.test" => {
            let answers: Vec<_> = (0..40).map(|i| a([10, 0, 3, i], 60)).collect();
            let response = dns_response(id, &name, false, 0, &answers);
            let length = response.len();
            (vec![response], format!("oversized, {length} bytes"))
        }
        "mismatch.axiom.test" => (
            vec![
                dns_response(id.wrapping_add(1), &name, false, 0, &[a([6, 6, 6, 6], 60)]),
                dns_response(id, &name, false, 0, &[a([10, 0, 2, 40], 60)]),
            ],
            "another id, then 10.0.2.40".into(),
        ),
        "silent.axiom.test" => (vec![], "no response".into()),
        _ => (
            vec![dns_response(id, &name, false, 3, &[])],
            "nxdomain".into(),
        ),
    };
    Response {
        replies: responses
            .iter()
            .map(|response| {
                ethernet(
                    guest_mac,
                    TYPE_IPV4,
                    &udp(server, GUEST_IP, (53, port), response),
                )
            })
            .collect(),
        lines: vec![match server == PEER_IP {
            true => format!("dns query {name} -> {what}"),
            false => format!("dns query {name} -> {what} (at {})", ip(&server)),
        }],
        ..Response::default()
    }
}

#[cfg(test)]
mod tests {
    use net_stack::dhcp::{self, Change, Destination};
    use net_stack::dns::{self, Answer, Failure, Name};

    use super::*;
    use crate::ip;

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    /// The guest's datagram as a frame, as its stack would send it.
    fn from_guest(
        source: [u8; 4],
        destination: [u8; 4],
        ports: (u16, u16),
        data: &[u8],
    ) -> Vec<u8> {
        let mut packet = udp(source, destination, ports, data);
        // "Don't fragment", as the guest sends everything.
        packet[6] = 0x40;
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        let destination_mac = match destination {
            [255, 255, 255, 255] => [0xff; 6],
            _ => crate::PEER_MAC,
        };
        let mut frame = destination_mac.to_vec();
        frame.extend_from_slice(&GUEST_MAC);
        frame.extend_from_slice(&TYPE_IPV4.to_be_bytes());
        frame.extend_from_slice(&packet);
        frame
    }

    /// The UDP data of a reply frame, after checking its checksum.
    fn data_of(frame: &[u8]) -> &[u8] {
        let packet = &frame[14..];
        let datagram = &packet[20..];
        let mut pseudo = packet[12..20].to_vec();
        pseudo.extend_from_slice(&[0, 17]);
        pseudo.extend_from_slice(&datagram[4..6]);
        pseudo.extend_from_slice(datagram);
        assert_eq!(checksum(&pseudo), 0, "the peer's UDP checksum");
        &datagram[8..]
    }

    #[test]
    fn the_guest_client_gets_and_renews_its_lease() {
        let mut client = dhcp::Client::new(GUEST_MAC, 3);
        let mut out = [0u8; dhcp::MAX_MESSAGE];
        let mut now = 0;
        let mut step = client.poll(now, &mut out);
        let mut lines = vec![];
        let lease = loop {
            if let Some(Change::Configured(lease)) = step.change {
                break lease;
            }
            let send = step.send.expect("a message");
            let (source, destination) = match send.to {
                Destination::Broadcast if client.lease().is_none() => ([0; 4], [255; 4]),
                Destination::Broadcast => (GUEST_IP, [255; 4]),
                Destination::Server(server) => (GUEST_IP, server),
            };
            let response = ip::respond(&from_guest(
                source,
                destination,
                (68, 67),
                &out[..send.length],
            ));
            lines.extend(response.lines);
            let reply = &response.replies[0];
            now += 1;
            step = client.receive(data_of(reply), now, &mut out);
        };
        assert_eq!(
            (
                lease.address,
                lease.prefix,
                lease.server,
                lease.router,
                lease.dns,
                lease.seconds
            ),
            (GUEST_IP, 24, PEER_IP, Some(PEER_IP), Some(PEER_IP), 3600)
        );
        assert_eq!(
            lines,
            [
                "dhcp discover -> offer 10.0.2.15",
                "dhcp request 10.0.2.15 (selecting) -> ack"
            ]
        );
        // Renewing at T1: unicast, ACKed.
        let step = client.poll(now + 1800 * 100, &mut out);
        let send = step.send.expect("a renewal");
        assert_eq!(send.to, Destination::Server(PEER_IP));
        let response = ip::respond(&from_guest(
            GUEST_IP,
            PEER_IP,
            (68, 67),
            &out[..send.length],
        ));
        assert_eq!(response.lines, ["dhcp request 10.0.2.15 (renewing) -> ack"]);
        let step = client.receive(data_of(&response.replies[0]), now + 1800 * 100, &mut out);
        assert!(matches!(step.change, Some(Change::Configured(_))));
        assert_eq!(client.counters().renewals, 1);
    }

    #[test]
    fn bad_dhcp_from_the_guest_is_reported() {
        let mut message = vec![0u8; 240];
        message[..3].copy_from_slice(&[1, 1, 6]);
        message[28..34].copy_from_slice(&GUEST_MAC);
        message[236..240].copy_from_slice(&MAGIC);
        message.extend_from_slice(&[53, 1, 9, 255]);
        let response = ip::respond(&from_guest([0; 4], [255; 4], (68, 67), &message));
        assert!(response.replies.is_empty());
        assert!(
            response.lines[0].starts_with("bad dhcp"),
            "{:?}",
            response.lines
        );
        let mut no_end = message.clone();
        no_end.pop();
        no_end[242] = 1;
        assert!(
            ip::respond(&from_guest([0; 4], [255; 4], (68, 67), &no_end)).lines[0]
                .starts_with("bad dhcp")
        );
        // A bad UDP checksum is caught before anything else.
        let mut frame = from_guest([0; 4], [255; 4], (68, 67), &message);
        let last = frame.len() - 1;
        frame[last] ^= 1;
        assert_eq!(
            ip::respond(&frame).lines,
            ["bad udp from the guest: checksum"]
        );
    }

    /// Looks `name` up against the server; every response it sends, parsed.
    fn lookup(name: &str) -> (Vec<Result<Answer, Failure>>, Vec<String>) {
        lookup_at(PEER_IP, name)
    }

    /// Looks `name` up against the server at `server`.
    fn lookup_at(server: [u8; 4], name: &str) -> (Vec<Result<Answer, Failure>>, Vec<String>) {
        let parsed = Name::parse(name.as_bytes()).unwrap();
        let mut query = [0u8; dns::MAX_MESSAGE];
        let length = dns::write_query(&mut query, 0x5151, &parsed);
        let response = ip::respond(&from_guest(GUEST_IP, server, (50000, 53), &query[..length]));
        for reply in &response.replies {
            assert_eq!(&reply[26..30], &server, "answered from the server asked");
        }
        let results = response
            .replies
            .iter()
            .map(|reply| dns::parse_response(data_of(reply), 0x5151, &parsed))
            .collect();
        (results, response.lines)
    }

    #[test]
    fn the_far_host_answers_dns_too() {
        let far = Ok(Answer {
            address: FAR_IP,
            ttl: 60,
        });
        assert_eq!(lookup("far.axiom.test").0, [far]);
        let (results, lines) = lookup_at(FAR_IP, "far.axiom.test");
        assert_eq!(results, [far]);
        assert_eq!(
            lines,
            ["dns query far.axiom.test -> 192.0.2.80 (at 192.0.2.80)"]
        );
        // Off the network and not the far host: the router drops it.
        let response = ip::respond(&from_guest(GUEST_IP, [198, 51, 100, 1], (50000, 53), b"x"));
        assert_eq!(response.lines, ["router: nothing at 198.51.100.1, dropped"]);
        assert!(response.replies.is_empty());
    }

    #[test]
    fn the_test_zone_answers_by_name() {
        let address = |a, ttl| Ok(Answer { address: a, ttl });
        for (name, want) in [
            ("peer.axiom.test", vec![address(PEER_IP, 60)]),
            ("PEER.Axiom.Test", vec![address(PEER_IP, 60)]),
            ("alias.axiom.test", vec![address(PEER_IP, 60)]),
            ("short.axiom.test", vec![address([10, 0, 2, 30], 1)]),
            ("empty.axiom.test", vec![Err(Failure::NoAddress)]),
            ("servfail.axiom.test", vec![Err(Failure::ServerFailure)]),
            ("truncated.axiom.test", vec![Err(Failure::Truncated)]),
            ("cyclic.axiom.test", vec![Err(Failure::Malformed)]),
            ("oversized.axiom.test", vec![Err(Failure::Oversized)]),
            (
                "mismatch.axiom.test",
                vec![Err(Failure::Mismatched), address([10, 0, 2, 40], 60)],
            ),
            ("nope.axiom.test", vec![Err(Failure::NotFound)]),
            ("silent.axiom.test", vec![]),
            ("example.com", vec![Err(Failure::NotFound)]),
        ] {
            let (results, lines) = lookup(name);
            assert_eq!(results, want, "{name}");
            assert!(
                lines[0].starts_with(&format!("dns query {} -> ", name.to_lowercase())),
                "{lines:?}"
            );
        }
        // A query from a privileged port, or that is not one, is reported.
        let response = ip::respond(&from_guest(GUEST_IP, PEER_IP, (53, 53), b"x"));
        assert!(response.lines[0].starts_with("bad udp"));
        let response = ip::respond(&from_guest(GUEST_IP, PEER_IP, (50000, 53), &[0; 12]));
        assert!(response.lines[0].starts_with("bad dns"));
    }
}
